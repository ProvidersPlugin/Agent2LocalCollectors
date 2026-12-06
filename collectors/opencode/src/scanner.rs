//! OpenCode 本机用量增量扫描器：
//! 1. 新版 SQLite：`opencode.db`（及渠道变体 `opencode-*.db`），通过只读快照 + `rowid` 分页增量扫描，
//!    使用 `fingerprint_mtime_ms` / `fingerprint_size_bytes` 感知 `-wal` 增量写入。
//! 2. 旧版文件存储：`storage/message/<sessionID>/<msgID>.json` + `storage/session/.../*.json`。
//! 两种来源共用相同的 `source_key`（`opencode:{kind}:{session_id}:{msg_id}`），迁移共存时零重复计数。

use std::collections::{HashMap, HashSet};

use agent2api_collector_sdk::{
    file_name, file_stem, fs, join_path, parent_path, sqlite,
    types::{DiscoveredRoot, FileState, FileUpdate, ScanInput, ScanOutput, ScanRecord},
};
use serde_json::{json, Value};

use crate::model::{
    build_scan_record, make_source_key, parse_message_json, parse_session_json,
    MessageParseOutcome, SessionMeta,
};

const SQLITE_MESSAGE_PAGE_ROWS: usize = 400;
const SQLITE_SESSION_PAGE_ROWS: usize = 1000;
const SQLITE_MAX_SESSION_PAGES: usize = 30;
const BATCH_MAX_SQLITE_PAGES: usize = 10;
const BATCH_MAX_RECORDS: usize = 1200;
const BATCH_MAX_JSON_FILES: usize = 150;
const MAX_JSON_FILE_BYTES: u64 = 4 * 1024 * 1024;
const MAX_SESSION_JSON_BYTES: u64 = 256 * 1024;
const MAX_LEGACY_SESSION_FILES: usize = 5000;

pub(crate) fn lookup_file_state<'a>(
    file_states: &'a HashMap<String, FileState>,
    path: &str,
) -> Option<&'a FileState> {
    if let Some(found) = file_states.get(path) {
        return Some(found);
    }
    if let Some(stripped) = path.strip_prefix(r"\\?\") {
        if let Some(found) = file_states.get(stripped) {
            return Some(found);
        }
    } else {
        let prefixed = format!(r"\\?\{path}");
        if let Some(found) = file_states.get(&prefixed) {
            return Some(found);
        }
    }
    None
}

#[derive(Clone, Debug, Default)]
pub(crate) struct DbSchema {
    pub session_table: Option<&'static str>,
    pub message_table: Option<&'static str>,
    pub part_table: Option<&'static str>,
}

/// 仅通过只读 `SELECT` 从 `sqlite_master` 探测 OpenCode 表名（绝不使用 `PRAGMA`）。
pub(crate) fn detect_db_schema(db_path: &str) -> DbSchema {
    let Some(qr) = sqlite::query_ok(
        db_path,
        "SELECT name FROM sqlite_master WHERE type = 'table'",
        &[],
    ) else {
        return DbSchema::default();
    };
    let mut names: HashSet<String> = HashSet::new();
    for row in qr.rows {
        if let Some(n) = row.first().and_then(sqlite::cell_str) {
            names.insert(n);
        }
    }
    let session_table = if names.contains("session") {
        Some("session")
    } else if names.contains("session_v2") {
        Some("session_v2")
    } else {
        None
    };
    let message_table = if names.contains("message") {
        Some("message")
    } else if names.contains("session_message") {
        Some("session_message")
    } else {
        None
    };
    let part_table = if names.contains("part") {
        Some("part")
    } else if names.contains("session_part") {
        Some("session_part")
    } else {
        None
    };
    DbSchema {
        session_table,
        message_table,
        part_table,
    }
}

/// 通过 `SELECT * FROM <table> LIMIT 0` 读取实际列名集合（零数据量、无需 `PRAGMA`）。
pub(crate) fn detect_table_columns(db_path: &str, table: &'static str) -> HashSet<String> {
    let sql = format!("SELECT * FROM {table} LIMIT 0");
    sqlite::query_ok(db_path, &sql, &[])
        .map(|qr| qr.columns.into_iter().collect())
        .unwrap_or_default()
}

fn load_sqlite_sessions(db_path: &str, table: &'static str) -> HashMap<String, SessionMeta> {
    let cols = detect_table_columns(db_path, table);
    if !cols.contains("id") {
        return HashMap::new();
    }
    let has_title = cols.contains("title");
    let has_slug = cols.contains("slug");
    let has_dir = cols.contains("directory");
    let has_data = cols.contains("data");

    let select_expr = format!(
        "SELECT rowid, id, {}, {}, {}, {} FROM {table} WHERE rowid > ?1 ORDER BY rowid ASC LIMIT {SQLITE_SESSION_PAGE_ROWS}",
        if has_title { "title" } else { "''" },
        if has_slug { "slug" } else { "''" },
        if has_dir { "directory" } else { "''" },
        if has_data { "data" } else { "''" },
    );

    let mut map = HashMap::new();
    let mut cursor: i64 = -1;
    for _ in 0..SQLITE_MAX_SESSION_PAGES {
        let Some(qr) = sqlite::query_ok(db_path, &select_expr, &[json!(cursor)]) else {
            break;
        };
        let count = qr.rows.len();
        if count == 0 {
            break;
        }
        let mut page_last = cursor;
        for row in qr.rows {
            let Some(rid) = row.first().and_then(sqlite::cell_i64) else {
                continue;
            };
            page_last = rid;
            let id = row
                .get(1)
                .and_then(sqlite::cell_str)
                .unwrap_or_default()
                .trim()
                .to_string();
            if id.is_empty() {
                continue;
            }
            let mut title = row
                .get(2)
                .and_then(sqlite::cell_str)
                .unwrap_or_default()
                .trim()
                .to_string();
            let slug = row
                .get(3)
                .and_then(sqlite::cell_str)
                .unwrap_or_default()
                .trim()
                .to_string();
            let mut directory = row
                .get(4)
                .and_then(sqlite::cell_str)
                .unwrap_or_default()
                .trim()
                .to_string();
            if (title.is_empty() || directory.is_empty()) && has_data {
                if let Some(raw_data) = row.get(5).and_then(sqlite::cell_str) {
                    if let Ok(v) = serde_json::from_str::<Value>(&raw_data) {
                        if let Some((_, parsed)) = parse_session_json(&v) {
                            if title.is_empty() {
                                title = parsed.title;
                            }
                            if directory.is_empty() {
                                directory = parsed.directory;
                            }
                        }
                    }
                }
            }
            if title.is_empty() {
                title = slug;
            }
            map.insert(id, SessionMeta { title, directory });
        }
        if count < SQLITE_SESSION_PAGE_ROWS || page_last <= cursor {
            break;
        }
        cursor = page_last;
    }
    map
}

struct DbScanOutcome {
    items: Vec<ScanRecord>,
    update: Option<FileUpdate>,
    has_more: bool,
}

fn scan_sqlite_db(
    root: &DiscoveredRoot,
    db_path: &str,
    prev_state: Option<&FileState>,
    force_rescan: bool,
    now_ms: i64,
    seen_keys: &mut HashSet<String>,
) -> DbScanOutcome {
    let Ok(stat) = fs::stat(db_path) else {
        return DbScanOutcome {
            items: Vec::new(),
            update: None,
            has_more: false,
        };
    };
    if !stat.exists || !stat.is_file || stat.size_bytes <= 0 {
        return DbScanOutcome {
            items: Vec::new(),
            update: None,
            has_more: false,
        };
    }

    let fp_mtime = if stat.fingerprint_mtime_ms > 0 {
        stat.fingerprint_mtime_ms
    } else {
        stat.mtime_ms
    };
    let fp_size = if stat.fingerprint_size_bytes > 0 {
        stat.fingerprint_size_bytes
    } else {
        stat.size_bytes
    };

    if !force_rescan {
        if let Some(prev) = prev_state {
            if (prev.mtime_ms > 0 || prev.size_bytes > 0)
                && prev.mtime_ms == fp_mtime
                && prev.size_bytes == fp_size
            {
                return DbScanOutcome {
                    items: Vec::new(),
                    update: None,
                    has_more: false,
                };
            }
        }
    }

    let schema = detect_db_schema(db_path);
    let Some(msg_table) = schema.message_table else {
        return DbScanOutcome {
            items: Vec::new(),
            update: Some(FileUpdate {
                file_path: db_path.to_string(),
                mtime_ms: fp_mtime,
                size_bytes: fp_size,
                last_step_idx: -1,
            }),
            has_more: false,
        };
    };

    let msg_cols = detect_table_columns(db_path, msg_table);
    if !msg_cols.contains("data") {
        return DbScanOutcome {
            items: Vec::new(),
            update: Some(FileUpdate {
                file_path: db_path.to_string(),
                mtime_ms: fp_mtime,
                size_bytes: fp_size,
                last_step_idx: -1,
            }),
            has_more: false,
        };
    }

    let sessions = schema
        .session_table
        .map(|t| load_sqlite_sessions(db_path, t))
        .unwrap_or_default();

    let id_expr = if msg_cols.contains("id") { "id" } else { "''" };
    let sid_expr = if msg_cols.contains("session_id") {
        "session_id"
    } else {
        "''"
    };
    let created_expr = if msg_cols.contains("time_created") {
        "time_created"
    } else {
        "0"
    };
    let page_sql = format!(
        "SELECT rowid, {id_expr}, {sid_expr}, {created_expr}, data \
         FROM {msg_table} WHERE rowid > ?1 ORDER BY rowid ASC LIMIT {SQLITE_MESSAGE_PAGE_ROWS}"
    );

    let initial_cursor = if force_rescan {
        -1
    } else {
        prev_state.map(|s| s.last_step_idx).unwrap_or(-1)
    };
    let mut query_cursor = initial_cursor;
    let mut safe_done_rowid = initial_cursor;
    let mut blocked_in_progress = false;
    let mut reached_eof = false;
    let mut items = Vec::new();
    let kind_slug = if root.kind.trim().is_empty() {
        "cli"
    } else {
        root.kind.trim()
    };

    for _page in 0..BATCH_MAX_SQLITE_PAGES {
        let Some(qr) = sqlite::query_ok(db_path, &page_sql, &[json!(query_cursor)]) else {
            return DbScanOutcome {
                items,
                update: if safe_done_rowid > initial_cursor {
                    Some(FileUpdate {
                        file_path: db_path.to_string(),
                        mtime_ms: 0,
                        size_bytes: 0,
                        last_step_idx: safe_done_rowid,
                    })
                } else {
                    None
                },
                has_more: false,
            };
        };

        let row_count = qr.rows.len();
        if row_count == 0 {
            reached_eof = true;
            break;
        }

        let mut page_last = query_cursor;
        for row in qr.rows {
            let Some(rowid) = row.first().and_then(sqlite::cell_i64) else {
                continue;
            };
            page_last = rowid;
            let col_id = row.get(1).and_then(sqlite::cell_str).unwrap_or_default();
            let col_sid = row.get(2).and_then(sqlite::cell_str).unwrap_or_default();
            let col_created = row.get(3).and_then(sqlite::cell_i64);
            let Some(raw_data) = row.get(4).and_then(sqlite::cell_str) else {
                if !blocked_in_progress && rowid > safe_done_rowid {
                    safe_done_rowid = rowid;
                }
                continue;
            };
            let Ok(data_val) = serde_json::from_str::<Value>(&raw_data) else {
                if !blocked_in_progress && rowid > safe_done_rowid {
                    safe_done_rowid = rowid;
                }
                continue;
            };

            match parse_message_json(
                &data_val,
                Some(&col_id),
                Some(&col_sid),
                col_created,
                now_ms,
            ) {
                MessageParseOutcome::Ignore => {
                    if !blocked_in_progress && rowid > safe_done_rowid {
                        safe_done_rowid = rowid;
                    }
                }
                MessageParseOutcome::InProgress => {
                    blocked_in_progress = true;
                }
                MessageParseOutcome::Ready(parsed) => {
                    let key = make_source_key(kind_slug, &parsed.session_id, &parsed.id);
                    if seen_keys.insert(key) {
                        let meta = sessions.get(&parsed.session_id);
                        items.push(build_scan_record(
                            root, parsed, meta, db_path, "", rowid,
                        ));
                    }
                    if !blocked_in_progress && rowid > safe_done_rowid {
                        safe_done_rowid = rowid;
                    }
                }
            }
        }

        if row_count < SQLITE_MESSAGE_PAGE_ROWS || page_last <= query_cursor {
            reached_eof = true;
            break;
        }
        query_cursor = page_last;

        if items.len() >= BATCH_MAX_RECORDS {
            break;
        }
    }

    if !reached_eof {
        let progressed = safe_done_rowid > initial_cursor;
        return DbScanOutcome {
            items,
            update: if progressed {
                Some(FileUpdate {
                    file_path: db_path.to_string(),
                    mtime_ms: 0,
                    size_bytes: 0,
                    last_step_idx: safe_done_rowid,
                })
            } else {
                None
            },
            has_more: progressed,
        };
    }

    let update = if blocked_in_progress {
        Some(FileUpdate {
            file_path: db_path.to_string(),
            mtime_ms: 0,
            size_bytes: 0,
            last_step_idx: safe_done_rowid,
        })
    } else {
        Some(FileUpdate {
            file_path: db_path.to_string(),
            mtime_ms: fp_mtime,
            size_bytes: fp_size,
            last_step_idx: safe_done_rowid,
        })
    };

    DbScanOutcome {
        items,
        update,
        has_more: false,
    }
}

fn discover_sqlite_dbs(root_path: &str) -> Vec<String> {
    let Ok(mut entries) = fs::list_dir(root_path, false, Some("db")) else {
        return Vec::new();
    };
    entries.sort_by(|a, b| a.name.cmp(&b.name));

    let has_primary = entries
        .iter()
        .any(|e| e.is_file && e.name.eq_ignore_ascii_case("opencode.db"));

    let mut dbs = Vec::new();
    for entry in entries {
        if !entry.is_file {
            continue;
        }
        let lower = entry.name.to_ascii_lowercase();
        if lower == "opencode.db" {
            dbs.insert(0, entry.path);
        } else if lower.starts_with("opencode-") && lower.ends_with(".db") {
            // `opencode-stable.db` 为部分版本生成的只读副本，主库存在时跳过以避免冗余扫描
            if has_primary && lower == "opencode-stable.db" {
                continue;
            }
            dbs.push(entry.path);
        }
    }
    dbs
}

fn resolve_legacy_dirs(root_path: &str) -> (Option<String>, Option<String>) {
    let storage_msg = join_path(&join_path(root_path, "storage"), "message");
    if fs::stat(&storage_msg)
        .ok()
        .is_some_and(|s| s.exists && s.is_dir)
    {
        return (Some(join_path(root_path, "storage")), Some(storage_msg));
    }
    let direct_msg = join_path(root_path, "message");
    if fs::stat(&direct_msg)
        .ok()
        .is_some_and(|s| s.exists && s.is_dir)
    {
        return (Some(root_path.to_string()), Some(direct_msg));
    }
    if file_name(root_path).eq_ignore_ascii_case("message") {
        return (parent_path(root_path), Some(root_path.to_string()));
    }
    (None, None)
}

fn load_legacy_sessions(storage_dir: &str) -> HashMap<String, SessionMeta> {
    let session_dir = join_path(storage_dir, "session");
    let Ok(entries) = fs::list_dir(&session_dir, true, Some("json")) else {
        return HashMap::new();
    };
    let mut map = HashMap::new();
    for entry in entries.into_iter().take(MAX_LEGACY_SESSION_FILES) {
        if !entry.is_file
            || entry.size_bytes <= 0
            || entry.size_bytes as u64 > MAX_SESSION_JSON_BYTES
        {
            continue;
        }
        let Ok(text) = fs::read_text(&entry.path, MAX_SESSION_JSON_BYTES) else {
            continue;
        };
        let Ok(val) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        if let Some((id, meta)) = parse_session_json(&val) {
            map.insert(id, meta);
        }
    }
    map
}

pub fn scan(input: ScanInput) -> ScanOutput {
    let mut output = ScanOutput::default();
    let now_ms = if input.now_ms > 0 {
        input.now_ms
    } else {
        agent2api_collector_sdk::now_ms()
    };

    let mut seen_keys: HashSet<String> = HashSet::new();
    let mut seen_files: HashSet<String> = HashSet::new();
    let mut parsed_json_files: usize = 0;

    for root in input.roots.into_iter().filter(|r| r.exists) {
        let kind_slug = if root.kind.trim().is_empty() {
            "cli"
        } else {
            root.kind.trim()
        };

        // 1. 优先扫描新版 SQLite（opencode.db / opencode-*.db）
        for db_path in discover_sqlite_dbs(&root.path) {
            if !seen_files.insert(db_path.clone()) {
                continue;
            }
            if !output.file_updates.is_empty() && output.items.len() >= BATCH_MAX_RECORDS {
                output.has_more = true;
                return output;
            }
            let prev = lookup_file_state(&input.file_states, &db_path);
            let res = scan_sqlite_db(
                &root,
                &db_path,
                prev,
                input.force_rescan,
                now_ms,
                &mut seen_keys,
            );
            output.items.extend(res.items);
            if let Some(upd) = res.update {
                output.file_updates.push(upd);
            }
            if res.has_more {
                output.has_more = true;
                return output;
            }
        }

        // 2. 兼容旧版文件存储（storage/message/<sessionID>/<msgID>.json）
        let (storage_dir, Some(msg_dir)) = resolve_legacy_dirs(&root.path) else {
            continue;
        };
        let Ok(mut entries) = fs::list_dir(&msg_dir, true, Some("json")) else {
            continue;
        };
        entries.sort_by(|a, b| a.path.cmp(&b.path));

        let mut legacy_sessions: Option<HashMap<String, SessionMeta>> = None;

        for entry in entries {
            if !entry.is_file {
                continue;
            }
            if !seen_files.insert(entry.path.clone()) {
                continue;
            }
            let prev = lookup_file_state(&input.file_states, &entry.path);
            if !input.force_rescan {
                if let Some(p) = prev {
                    if p.mtime_ms == entry.mtime_ms && p.size_bytes == entry.size_bytes {
                        continue;
                    }
                }
            }
            if !output.file_updates.is_empty()
                && (parsed_json_files >= BATCH_MAX_JSON_FILES
                    || output.items.len() >= BATCH_MAX_RECORDS)
            {
                output.has_more = true;
                return output;
            }
            if entry.size_bytes <= 0 || entry.size_bytes as u64 > MAX_JSON_FILE_BYTES {
                output.file_updates.push(FileUpdate {
                    file_path: entry.path,
                    mtime_ms: entry.mtime_ms,
                    size_bytes: entry.size_bytes,
                    last_step_idx: 0,
                });
                continue;
            }
            let Ok(text) = fs::read_text(&entry.path, MAX_JSON_FILE_BYTES) else {
                continue;
            };
            parsed_json_files += 1;

            let Ok(val) = serde_json::from_str::<Value>(&text) else {
                output.file_updates.push(FileUpdate {
                    file_path: entry.path,
                    mtime_ms: entry.mtime_ms,
                    size_bytes: entry.size_bytes,
                    last_step_idx: 0,
                });
                continue;
            };

            let fallback_id = file_stem(&entry.path);
            let fallback_sid = parent_path(&entry.path)
                .map(|p| file_name(&p).to_string())
                .filter(|s| !s.eq_ignore_ascii_case("message"));

            match parse_message_json(
                &val,
                Some(fallback_id),
                fallback_sid.as_deref(),
                Some(entry.mtime_ms),
                now_ms,
            ) {
                MessageParseOutcome::InProgress => {
                    // 不写入水位，等下一轮流式完成后重新读取
                }
                MessageParseOutcome::Ignore => {
                    output.file_updates.push(FileUpdate {
                        file_path: entry.path,
                        mtime_ms: entry.mtime_ms,
                        size_bytes: entry.size_bytes,
                        last_step_idx: 0,
                    });
                }
                MessageParseOutcome::Ready(parsed) => {
                    let key = make_source_key(kind_slug, &parsed.session_id, &parsed.id);
                    if seen_keys.insert(key) {
                        let sessions_map = legacy_sessions.get_or_insert_with(|| {
                            storage_dir
                                .as_deref()
                                .map(load_legacy_sessions)
                                .unwrap_or_default()
                        });
                        let meta = sessions_map.get(&parsed.session_id);
                        let step_idx = parsed.ts_ms;
                        output.items.push(build_scan_record(
                            &root,
                            parsed,
                            meta,
                            "",
                            &entry.path,
                            step_idx,
                        ));
                    }
                    output.file_updates.push(FileUpdate {
                        file_path: entry.path,
                        mtime_ms: entry.mtime_ms,
                        size_bytes: entry.size_bytes,
                        last_step_idx: 0,
                    });
                }
            }
        }
    }

    output
}
