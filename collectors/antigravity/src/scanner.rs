//! Antigravity 增量扫描与思考等级补全逻辑（100% 兼容历史 `source_key` 与 `request_id`）。

use std::collections::{HashMap, HashSet};

use agent2api_collector_sdk::{
    file_name, file_stem, fs, join_path, join_segments, parent_path, parse_rfc3339_ms, sqlite,
    types::{DiscoveredRoot, FileState, FileUpdate, ScanInput, ScanOutput, ScanRecord},
};
use serde_json::{json, Value};

const SQLITE_PAGE_ROWS: usize = 300;
const MAX_SQLITE_PAGES: usize = 2000;
const BATCH_MAX_PARSED_FILES: usize = 16;
const BATCH_MAX_RECORDS: usize = 1500;

/// 分页读取 `(idx, blob)` 表，防止单个大对话库在一次宿主调用中突破 32 MiB 消息上限；
/// 若某页因体积超限失败，自动将页大小折半重试，单行仍超限时跳过该异常行以保住其余步骤。
pub(crate) fn query_idx_blob_pages(
    db_path: &str,
    table: &str,
    blob_col: &str,
) -> Option<Vec<(i64, Vec<u8>)>> {
    let mut all = Vec::new();
    let mut last_idx: Option<i64> = None;
    let mut page_limit = SQLITE_PAGE_ROWS;
    let first_sql = format!("SELECT idx, {blob_col} FROM {table} ORDER BY idx ASC LIMIT ?1");
    let next_sql =
        format!("SELECT idx, {blob_col} FROM {table} WHERE idx > ?1 ORDER BY idx ASC LIMIT ?2");
    let skip_first_sql = format!("SELECT idx FROM {table} ORDER BY idx ASC LIMIT 1");
    let skip_next_sql = format!("SELECT idx FROM {table} WHERE idx > ?1 ORDER BY idx ASC LIMIT 1");

    for _page in 0..MAX_SQLITE_PAGES {
        let qr = match last_idx {
            None => sqlite::query_ok(db_path, &first_sql, &[json!(page_limit as i64)]),
            Some(cursor) => {
                sqlite::query_ok(db_path, &next_sql, &[json!(cursor), json!(page_limit as i64)])
            }
        };
        let Some(qr) = qr else {
            if page_limit > 1 {
                page_limit = (page_limit / 2).max(1);
                continue;
            }
            // 单行依然失败（例如单条 BLOB 超出 32 MiB 上限）：只跳过这一行继续读取后续行
            let skipped = match last_idx {
                None => sqlite::query_ok(db_path, &skip_first_sql, &[]),
                Some(cursor) => sqlite::query_ok(db_path, &skip_next_sql, &[json!(cursor)]),
            }
            .and_then(|res| res.rows.first().and_then(|r| r.first()).and_then(sqlite::cell_i64));
            match skipped {
                Some(next) if last_idx.map_or(true, |prev| next > prev) => {
                    last_idx = Some(next);
                    continue;
                }
                _ => return if all.is_empty() { None } else { Some(all) },
            }
        };
        let count = qr.rows.len();
        if count == 0 {
            break;
        }
        let mut page_last = None;
        for row in qr.rows {
            let Some(idx) = row.first().and_then(sqlite::cell_i64) else {
                continue;
            };
            page_last = Some(idx);
            if let Some(data) = row.get(1).and_then(sqlite::cell_bytes) {
                all.push((idx, data));
            }
        }
        if count < page_limit {
            break;
        }
        match page_last {
            Some(next) if last_idx.map_or(true, |prev| next > prev) => last_idx = Some(next),
            _ => break,
        }
    }
    Some(all)
}

use crate::account::{detect_root_email, fallback_account_label, is_isolated_instance_path};
use crate::gen_metadata::{load_gen_metadata, load_latest_gen_metadata};
use crate::protobuf::{
    canonical_reasoning_level, decode_workspace_uri, extract_reasoning_from_display_label,
    parse_step_metadata, split_model_effort_suffix, strip_gemini_deployment_suffix,
};

#[derive(Clone, Debug, Default)]
struct ConversationSummaryMeta {
    title: String,
    workspace_uri: String,
}

struct ExtractedStep {
    step_index: i64,
    model_raw: String,
    model_norm: String,
    reasoning: String,
    began_ms: Option<i64>,
    first_ms: Option<i64>,
    ended_ms: Option<i64>,
    uncached_input: i64,
    output: i64,
    cache_write: i64,
    cache_read: i64,
    response_id: String,
}

pub fn split_transcript_model_and_reasoning(raw: &str) -> (String, String, Option<String>) {
    let (no_paren, paren_level) = extract_reasoning_from_display_label(raw);
    let deploy_stripped = strip_gemini_deployment_suffix(&no_paren);
    let (base, suffix_level) =
        split_model_effort_suffix(&deploy_stripped, paren_level.as_deref() == Some("max"));
    let reasoning = paren_level.or(suffix_level);
    if reasoning.is_some() {
        (base.clone(), base, reasoning)
    } else {
        (no_paren, deploy_stripped, None)
    }
}

pub fn transcript_row_explicit_reasoning(row: &Value) -> Option<String> {
    for key in [
        "reasoning_effort",
        "reasoningEffort",
        "thinking_level",
        "thinkingLevel",
        "effort",
    ] {
        if let Some(raw) = row.get(key).and_then(Value::as_str) {
            if let Some(level) = canonical_reasoning_level(raw) {
                return Some(level.to_string());
            }
        }
    }
    None
}

/// 保持与原内置 Antigravity 采集器逐字节一致的哈希，确保历史 21,309+ 条记录无缝续接不重导。
fn legacy_antigravity_request_id(source_key: &str) -> String {
    let bytes = source_key.as_bytes();
    let mut h1: u64 = 0xcbf29ce484222325;
    let mut h2: u64 = 0x84222325cbf29ce4;
    for (idx, &b) in bytes.iter().enumerate() {
        h1 ^= u64::from(b);
        h1 = h1.wrapping_mul(0x100000001b3);
        h2 ^= u64::from(b).wrapping_add((idx as u64).wrapping_mul(31));
        h2 = h2.wrapping_mul(0x9e3779b97f4a7c15).rotate_left(13);
    }
    format!("ld-ag-{h1:016x}{h2:016x}")
}

fn normalize_root_path(path: &str) -> String {
    let name = file_name(path);
    if name.eq_ignore_ascii_case("conversations") || name.eq_ignore_ascii_case("brain") {
        if let Some(parent) = parent_path(path) {
            return parent;
        }
    }
    path.to_string()
}

fn load_conversation_summaries(root_path: &str) -> HashMap<String, ConversationSummaryMeta> {
    let db = join_path(root_path, "conversation_summaries.db");
    let Ok(st) = fs::stat(&db) else {
        return HashMap::new();
    };
    if !st.exists || !st.is_file {
        return HashMap::new();
    }
    let res = sqlite::query(
        &db,
        "SELECT conversation_id, title, preview, workspace_uris FROM conversation_summaries",
        &[],
    )
    .or_else(|_| {
        sqlite::query(
            &db,
            "SELECT conversation_id, title, '' AS preview, workspace_uris FROM conversation_summaries",
            &[],
        )
    });
    let Ok(qr) = res else {
        return HashMap::new();
    };
    let mut map = HashMap::new();
    for row in qr.rows {
        let conv_id = row.first().and_then(sqlite::cell_str).unwrap_or_default();
        if conv_id.trim().is_empty() {
            continue;
        }
        let title_raw = row.get(1).and_then(sqlite::cell_str).unwrap_or_default();
        let preview_raw = row.get(2).and_then(sqlite::cell_str).unwrap_or_default();
        let ws_raw = row.get(3).and_then(sqlite::cell_str).unwrap_or_default();
        let title = if !title_raw.trim().is_empty() {
            title_raw.trim().to_string()
        } else {
            preview_raw.trim().chars().take(80).collect()
        };
        map.insert(
            conv_id,
            ConversationSummaryMeta {
                title,
                workspace_uri: decode_workspace_uri(&ws_raw),
            },
        );
    }
    map
}

pub fn find_transcript_path(root_path: &str, conv_id: &str) -> Option<String> {
    for name in ["transcript_full.jsonl", "transcript.jsonl"] {
        let cand = join_segments(root_path, &["brain", conv_id, ".system_generated", "logs", name]);
        if fs::stat(&cand).ok().is_some_and(|s| s.exists && s.is_file) {
            return Some(cand);
        }
    }
    None
}

fn build_record(
    root: &DiscoveredRoot,
    conv_id: &str,
    summary: Option<&ConversationSummaryMeta>,
    db_path: Option<&str>,
    transcript_path: Option<&str>,
    detected_email: Option<&str>,
    now_ms: i64,
    step: ExtractedStep,
) -> ScanRecord {
    let ts = step
        .ended_ms
        .filter(|v| *v > 0)
        .or(step.began_ms.filter(|v| *v > 0))
        .unwrap_or(now_ms);
    let duration_ms = match (step.began_ms, step.ended_ms) {
        (Some(b), Some(e)) if e >= b => e - b,
        _ => 0,
    };
    let first_response_ms = match (step.began_ms, step.first_ms) {
        (Some(b), Some(f)) if f >= b => Some(f - b),
        _ => None,
    };
    let prompt_tokens = step
        .uncached_input
        .saturating_add(step.cache_read)
        .saturating_add(step.cache_write)
        .max(0);
    let completion_tokens = step.output.max(0);

    let model = if step.model_norm.is_empty() {
        "antigravity".to_string()
    } else {
        step.model_norm
    };
    let client_model = if step.model_raw.is_empty() {
        model.clone()
    } else {
        step.model_raw
    };

    let source_key = if !step.response_id.is_empty() {
        format!("antigravity:{}:{}:r:{}", root.kind, conv_id, step.response_id)
    } else {
        format!("antigravity:{}:{}:s:{}", root.kind, conv_id, step.step_index)
    };
    let request_id = legacy_antigravity_request_id(&source_key);
    let kind_slug = if root.kind.trim().is_empty() {
        "unknown"
    } else {
        root.kind.trim()
    };
    let clean_email = detected_email.map(str::trim).filter(|s| !s.is_empty());
    let is_isolated = root.kind == "desktop_isolated" || is_isolated_instance_path(&root.path);
    let (account_id, account_name) = match (is_isolated, clean_email) {
        // 多开窗口天然一号一目录、不会切号，历史记录也直接按该实例专属邮箱归属，避免多开账号混成一团。
        (true, Some(email)) => (
            format!("local-direct:antigravity:{}", email.to_ascii_lowercase()),
            email.to_string(),
        ),
        _ => (
            format!("local-direct:antigravity:{kind_slug}"),
            fallback_account_label(&root.kind).to_string(),
        ),
    };

    ScanRecord {
        source_key,
        request_id,
        provider: "antigravity".to_string(),
        client: "Antigravity".to_string(),
        root_kind: root.kind.clone(),
        account_id,
        account_name,
        account_email_hint: clean_email.map(ToString::to_string),
        model,
        client_model,
        reasoning: step.reasoning,
        protocol: "gemini".to_string(),
        ts,
        duration_ms,
        first_response_ms,
        prompt_tokens,
        completion_tokens,
        cache_read_tokens: step.cache_read.max(0),
        cache_creation_tokens: step.cache_write.max(0),
        conversation_id: conv_id.to_string(),
        conversation_title: summary.map(|s| s.title.clone()).unwrap_or_default(),
        workspace_uri: summary.map(|s| s.workspace_uri.clone()).unwrap_or_default(),
        db_path: db_path.unwrap_or("").to_string(),
        transcript_path: transcript_path.unwrap_or("").to_string(),
        step_index: step.step_index,
        response_id: step.response_id,
    }
}

fn scan_conversation_db(
    root: &DiscoveredRoot,
    db_path: &str,
    conv_id: &str,
    summary: Option<&ConversationSummaryMeta>,
    transcript_path: Option<&str>,
    detected_email: Option<&str>,
    prev_state: Option<&FileState>,
    force_rescan: bool,
    now_ms: i64,
) -> (Vec<ScanRecord>, Option<FileUpdate>, bool, bool) {
    let Ok(stat) = fs::stat(db_path) else {
        return (Vec::new(), None, false, false);
    };
    if !stat.exists || !stat.is_file {
        return (Vec::new(), None, false, false);
    }
    let mtime_ms = stat.fingerprint_mtime_ms;
    let size_bytes = stat.fingerprint_size_bytes;
    if !force_rescan {
        if let Some(prev) = prev_state {
            if prev.mtime_ms == mtime_ms && prev.size_bytes == size_bytes {
                return (Vec::new(), None, true, false);
            }
        }
    }

    let mut gen_models: HashMap<i64, (String, String)> = HashMap::new();
    let mut step_to_gen: HashMap<i64, i64> = HashMap::new();
    for (gen_idx, parsed) in load_gen_metadata(db_path) {
        if parsed.model.is_some() || parsed.reasoning.is_some() {
            gen_models.insert(
                gen_idx,
                (
                    parsed.model.unwrap_or_default(),
                    parsed.reasoning.unwrap_or_default(),
                ),
            );
        }
        for (step_idx, g_idx) in parsed.step_indices {
            step_to_gen.insert(step_idx, g_idx);
        }
    }

    let Some(step_rows) = query_idx_blob_pages(db_path, "steps", "metadata") else {
        return (
            Vec::new(),
            Some(FileUpdate {
                file_path: db_path.to_string(),
                mtime_ms,
                size_bytes,
                last_step_idx: -1,
            }),
            false,
            true,
        );
    };
    let mut raw_steps = Vec::with_capacity(step_rows.len());
    for (step_idx, data) in step_rows {
        raw_steps.push((step_idx, parse_step_metadata(&data)));
    }

    let mut fallback_models: Vec<(i64, &(String, String))> =
        gen_models.iter().map(|(k, v)| (*k, v)).collect();
    fallback_models.sort_by_key(|(k, _)| *k);

    let resolve_model = |gen_idx: i64| -> (String, String, String) {
        if let Some((raw, reasoning)) = gen_models.get(&gen_idx) {
            if !raw.is_empty() {
                return (
                    raw.clone(),
                    strip_gemini_deployment_suffix(raw),
                    reasoning.clone(),
                );
            }
            if let Some((_, (fb_raw, fb_reasoning))) = fallback_models
                .iter()
                .rfind(|(idx, (r, _))| *idx <= gen_idx && !r.is_empty())
                .or_else(|| fallback_models.iter().rfind(|(_, (r, _))| !r.is_empty()))
            {
                let effective_reasoning = if reasoning.is_empty() {
                    fb_reasoning.clone()
                } else {
                    reasoning.clone()
                };
                return (
                    fb_raw.clone(),
                    strip_gemini_deployment_suffix(fb_raw),
                    effective_reasoning,
                );
            }
            return (String::new(), String::new(), reasoning.clone());
        }
        if let Some((_, (raw, reasoning))) = fallback_models
            .iter()
            .rfind(|(idx, (r, _))| *idx <= gen_idx && !r.is_empty())
            .or_else(|| fallback_models.iter().rfind(|(_, (r, _))| !r.is_empty()))
            .or_else(|| fallback_models.last())
        {
            return (
                raw.clone(),
                strip_gemini_deployment_suffix(raw),
                reasoning.clone(),
            );
        }
        (String::new(), String::new(), String::new())
    };

    let mut collapsed: Vec<ExtractedStep> = Vec::new();
    let mut resp_positions: HashMap<String, usize> = HashMap::new();
    let mut saw_any_usage = false;

    for (step_idx, meta) in raw_steps {
        let has_usage = meta.uncached_input > 0
            || meta.output > 0
            || meta.cache_read > 0
            || meta.cache_write > 0
            || !meta.response_id.is_empty();
        if has_usage {
            saw_any_usage = true;
        } else {
            continue;
        }
        let gen_idx = step_to_gen
            .get(&step_idx)
            .copied()
            .or(meta.gen_idx)
            .unwrap_or(0);
        let (model_raw, model_norm, reasoning) = resolve_model(gen_idx);

        if !meta.response_id.is_empty() {
            if let Some(&pos) = resp_positions.get(&meta.response_id) {
                let existing = &mut collapsed[pos];
                existing.began_ms = match (existing.began_ms, meta.began_ms) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    (a, b) => a.or(b),
                };
                existing.first_ms = match (existing.first_ms, meta.first_ms) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    (a, b) => a.or(b),
                };
                existing.ended_ms = match (existing.ended_ms, meta.ended_ms) {
                    (Some(a), Some(b)) => Some(a.max(b)),
                    (a, b) => a.or(b),
                };
                existing.uncached_input = existing.uncached_input.max(meta.uncached_input);
                existing.output = existing.output.max(meta.output);
                existing.cache_write = existing.cache_write.max(meta.cache_write);
                existing.cache_read = existing.cache_read.max(meta.cache_read);
                if existing.model_norm.is_empty() && !model_norm.is_empty() {
                    existing.model_raw = model_raw;
                    existing.model_norm = model_norm;
                }
                if existing.reasoning.is_empty() && !reasoning.is_empty() {
                    existing.reasoning = reasoning;
                }
                continue;
            }
            resp_positions.insert(meta.response_id.clone(), collapsed.len());
        }

        collapsed.push(ExtractedStep {
            step_index: step_idx,
            model_raw,
            model_norm,
            reasoning,
            began_ms: meta.began_ms,
            first_ms: meta.first_ms,
            ended_ms: meta.ended_ms,
            uncached_input: meta.uncached_input,
            output: meta.output,
            cache_write: meta.cache_write,
            cache_read: meta.cache_read,
            response_id: meta.response_id,
        });
    }

    let last_done = prev_state.map(|s| s.last_step_idx).unwrap_or(-1);
    let mut new_last = if force_rescan { -1 } else { last_done };
    let mut blocked_in_progress = false;
    let mut items = Vec::new();

    for step in collapsed {
        let in_progress = step.ended_ms.is_none()
            && step.output == 0
            && step.uncached_input == 0
            && step.cache_read == 0;
        if in_progress {
            blocked_in_progress = true;
            continue;
        }
        if !force_rescan && last_done >= 0 && step.step_index <= last_done {
            continue;
        }
        if !blocked_in_progress && step.step_index > new_last {
            new_last = step.step_index;
        }
        items.push(build_record(
            root,
            conv_id,
            summary,
            Some(db_path),
            transcript_path,
            detected_email,
            now_ms,
            step,
        ));
    }

    let update = if !blocked_in_progress || new_last >= 0 {
        Some(FileUpdate {
            file_path: db_path.to_string(),
            mtime_ms,
            size_bytes,
            last_step_idx: new_last,
        })
    } else {
        None
    };
    (items, update, saw_any_usage, true)
}

fn scan_transcript_fallback(
    root: &DiscoveredRoot,
    conv_id: &str,
    summary: Option<&ConversationSummaryMeta>,
    db_path: Option<&str>,
    transcript_path: &str,
    detected_email: Option<&str>,
    prev_state: Option<&FileState>,
    force_rescan: bool,
    now_ms: i64,
) -> (Vec<ScanRecord>, Option<FileUpdate>) {
    let Ok(stat) = fs::stat(transcript_path) else {
        return (Vec::new(), None);
    };
    if !stat.exists || !stat.is_file {
        return (Vec::new(), None);
    }
    if !force_rescan {
        if let Some(prev) = prev_state {
            if prev.mtime_ms == stat.mtime_ms && prev.size_bytes == stat.size_bytes {
                return (Vec::new(), None);
            }
        }
    }
    let Ok(content) = fs::read_text(transcript_path, 32 * 1024 * 1024) else {
        return (Vec::new(), None);
    };
    let last_done = if force_rescan {
        -1
    } else {
        prev_state.map(|s| s.last_step_idx).unwrap_or(-1)
    };

    let (db_model, db_reasoning) = db_path
        .and_then(load_latest_gen_metadata)
        .map(|parsed| {
            (
                parsed.model.unwrap_or_default(),
                parsed.reasoning.unwrap_or_default(),
            )
        })
        .unwrap_or_default();
    let norm_db_model = strip_gemini_deployment_suffix(&db_model);

    let mut new_last = last_done;
    let mut items = Vec::new();
    for (line_idx, line) in content.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(row) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let kind = row.get("type").and_then(Value::as_str).unwrap_or("");
        let source = row.get("source").and_then(Value::as_str).unwrap_or("");
        if !kind.contains("PLANNER_RESPONSE") && source != "assistant" {
            continue;
        }
        let uncached = row.get("input_tokens").and_then(Value::as_i64).unwrap_or(0).max(0);
        let cache_read = row.get("cache_read_tokens").and_then(Value::as_i64).unwrap_or(0).max(0);
        let output = row.get("output_tokens").and_then(Value::as_i64).unwrap_or(0).max(0);
        if uncached == 0 && cache_read == 0 && output == 0 {
            continue;
        }
        let step_index = row
            .get("step_index")
            .and_then(Value::as_i64)
            .unwrap_or((line_idx + 1) as i64);
        if last_done >= 0 && step_index <= last_done {
            continue;
        }
        if step_index > new_last {
            new_last = step_index;
        }
        let row_model = row
            .get("model")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        let (model_raw, model_norm, row_reasoning) = match row_model {
            Some(m) => split_transcript_model_and_reasoning(&m),
            None => (db_model.clone(), norm_db_model.clone(), None),
        };
        let reasoning = row_reasoning
            .or_else(|| transcript_row_explicit_reasoning(&row))
            .or_else(|| (!db_reasoning.is_empty()).then(|| db_reasoning.clone()))
            .unwrap_or_default();
        let ts = row
            .get("created_at")
            .and_then(Value::as_str)
            .and_then(parse_rfc3339_ms);

        items.push(build_record(
            root,
            conv_id,
            summary,
            db_path,
            Some(transcript_path),
            detected_email,
            now_ms,
            ExtractedStep {
                step_index,
                model_raw,
                model_norm,
                reasoning,
                began_ms: ts,
                first_ms: None,
                ended_ms: ts,
                uncached_input: uncached,
                output,
                cache_write: 0,
                cache_read,
                response_id: String::new(),
            },
        ));
    }

    (
        items,
        Some(FileUpdate {
            file_path: transcript_path.to_string(),
            mtime_ms: stat.mtime_ms,
            size_bytes: stat.size_bytes,
            last_step_idx: new_last,
        }),
    )
}

fn db_unchanged(db_path: &str, prev: Option<&FileState>, force_rescan: bool) -> bool {
    if force_rescan {
        return false;
    }
    let Some(prev) = prev else {
        return false;
    };
    let Ok(stat) = fs::stat(db_path) else {
        return true;
    };
    !stat.exists
        || !stat.is_file
        || (prev.mtime_ms == stat.fingerprint_mtime_ms
            && prev.size_bytes == stat.fingerprint_size_bytes)
}

fn plain_unchanged(path: &str, prev: Option<&FileState>, force_rescan: bool) -> bool {
    if force_rescan {
        return false;
    }
    let Some(prev) = prev else {
        return false;
    };
    let Ok(stat) = fs::stat(path) else {
        return true;
    };
    !stat.exists || !stat.is_file || (prev.mtime_ms == stat.mtime_ms && prev.size_bytes == stat.size_bytes)
}

fn lookup_file_state<'a>(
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

fn dir_exists(path: &str) -> bool {
    fs::stat(path).ok().is_some_and(|s| s.exists && s.is_dir)
}

/// 将声明或自定义根目录解析为实际包含 `conversations/` 或 `brain/` 的数据根目录列表。
///
/// - 标准根目录（桌面版、多开窗口数据目录、Insiders、CLI、T3 Code、或指向单个 Orca 会话目录）直接返回自身；
/// - 单个多开窗口实例根目录（含 `home/.gemini/antigravity`）自动定位到内部数据目录；
/// - 容器目录（如 Orca `agy-sessions` 或用户手动填写的多开窗口父目录，自身不含 `conversations/`/`brain/`）
///   自动下钻一级子目录，避免受宿主单段 `*` 通配上限截断，同时保持界面仅展示父目录。
fn resolve_scan_roots_with<FDir, FList>(
    raw_root_path: &str,
    mut is_dir: FDir,
    mut list_subdirs: FList,
) -> Vec<String>
where
    FDir: FnMut(&str) -> bool,
    FList: FnMut(&str) -> Vec<String>,
{
    let base_path = normalize_root_path(raw_root_path);
    let has_direct_layout = |dir: &str, check: &mut FDir| -> bool {
        check(&join_path(dir, "conversations")) || check(&join_path(dir, "brain"))
    };
    if has_direct_layout(&base_path, &mut is_dir) {
        return vec![base_path];
    }
    let nested_isolated = join_segments(&base_path, &["home", ".gemini", "antigravity"]);
    if has_direct_layout(&nested_isolated, &mut is_dir) {
        return vec![nested_isolated];
    }

    let mut subdirs = list_subdirs(&base_path);
    subdirs.sort();
    let mut slots = Vec::new();
    for subdir in subdirs {
        if has_direct_layout(&subdir, &mut is_dir) {
            slots.push(subdir);
        } else {
            let sub_isolated = join_segments(&subdir, &["home", ".gemini", "antigravity"]);
            if has_direct_layout(&sub_isolated, &mut is_dir) {
                slots.push(sub_isolated);
            }
        }
    }
    slots
}

fn resolve_scan_roots(root: &DiscoveredRoot) -> Vec<String> {
    resolve_scan_roots_with(
        &root.path,
        dir_exists,
        |dir| match fs::list_dir(dir, false, None) {
            Ok(entries) => entries
                .into_iter()
                .filter(|e| e.is_dir)
                .map(|e| e.path)
                .collect(),
            Err(_) => Vec::new(),
        },
    )
}

pub fn scan(input: ScanInput) -> ScanOutput {
    let mut output = ScanOutput::default();
    let mut parsed_files = 0usize;
    let now_ms = if input.now_ms > 0 {
        input.now_ms
    } else {
        agent2api_collector_sdk::now_ms()
    };

    for root in input.roots.into_iter().filter(|r| r.exists) {
        for base_path in resolve_scan_roots(&root) {
            let slot_root = if base_path == root.path {
                root.clone()
            } else {
                let mut cloned = root.clone();
                cloned.path = base_path.clone();
                cloned
            };
            let mut summaries_cache: Option<HashMap<String, ConversationSummaryMeta>> = None;
            let mut detected_email_cache: Option<Option<String>> = None;
            let mut handled_convs = HashSet::new();

            let conv_dir = join_path(&base_path, "conversations");
            if let Ok(mut entries) = fs::list_dir(&conv_dir, false, Some("db")) {
                entries.sort_by(|a, b| a.path.cmp(&b.path));
                for entry in entries {
                    if !entry.is_file {
                        continue;
                    }
                    let conv_id = file_stem(&entry.path).to_string();
                    if conv_id.is_empty() {
                        continue;
                    }
                    handled_convs.insert(conv_id.clone());
                    let prev = lookup_file_state(&input.file_states, &entry.path);
                    // 已有有效水位且 `.db`（含 `-wal`）未变化时直接跳过，避免对数百个历史目录重复 `fs::stat` 和查摘要库。
                    if !input.force_rescan
                        && prev.is_some_and(|p| p.last_step_idx >= 0)
                        && db_unchanged(&entry.path, prev, false)
                    {
                        continue;
                    }
                    let budget_reached = !output.file_updates.is_empty()
                        && (parsed_files >= BATCH_MAX_PARSED_FILES
                            || output.items.len() >= BATCH_MAX_RECORDS);
                    if budget_reached {
                        if db_unchanged(&entry.path, prev, input.force_rescan) {
                            continue;
                        }
                        output.has_more = true;
                        return output;
                    }

                    let summaries =
                        summaries_cache.get_or_insert_with(|| load_conversation_summaries(&base_path));
                    let detected_email = detected_email_cache
                        .get_or_insert_with(|| detect_root_email(&slot_root, &input.auxiliary_roots))
                        .as_deref();
                    let summary = summaries.get(&conv_id);
                    let transcript = find_transcript_path(&base_path, &conv_id);

                    let (mut items, file_update, saw_usage_in_db, did_parse) = scan_conversation_db(
                        &slot_root,
                        &entry.path,
                        &conv_id,
                        summary,
                        transcript.as_deref(),
                        detected_email,
                        prev,
                        input.force_rescan,
                        now_ms,
                    );
                    if did_parse {
                        parsed_files += 1;
                    }
                    output.items.append(&mut items);
                    if let Some(upd) = file_update {
                        output.file_updates.push(upd);
                    }

                    if !saw_usage_in_db {
                        if let Some(tp) = transcript.as_deref() {
                            let tp_prev = lookup_file_state(&input.file_states, tp);
                            let (mut t_items, t_update) = scan_transcript_fallback(
                                &slot_root,
                                &conv_id,
                                summary,
                                Some(&entry.path),
                                tp,
                                detected_email,
                                tp_prev,
                                input.force_rescan,
                                now_ms,
                            );
                            output.items.append(&mut t_items);
                            if let Some(upd) = t_update {
                                output.file_updates.push(upd);
                            }
                        }
                    }
                }
            }

            let brain_dir = join_path(&base_path, "brain");
            if let Ok(mut entries) = fs::list_dir(&brain_dir, false, None) {
                entries.sort_by(|a, b| a.name.cmp(&b.name));
                for entry in entries {
                    if !entry.is_dir {
                        continue;
                    }
                    let conv_id = entry.name;
                    if conv_id.is_empty() || handled_convs.contains(&conv_id) {
                        continue;
                    }
                    let Some(tp) = find_transcript_path(&base_path, &conv_id) else {
                        continue;
                    };
                    let tp_prev = lookup_file_state(&input.file_states, &tp);
                    if plain_unchanged(&tp, tp_prev, input.force_rescan) {
                        continue;
                    }
                    let budget_reached = !output.file_updates.is_empty()
                        && (parsed_files >= BATCH_MAX_PARSED_FILES
                            || output.items.len() >= BATCH_MAX_RECORDS);
                    if budget_reached {
                        output.has_more = true;
                        return output;
                    }
                    let summaries =
                        summaries_cache.get_or_insert_with(|| load_conversation_summaries(&base_path));
                    let detected_email = detected_email_cache
                        .get_or_insert_with(|| detect_root_email(&slot_root, &input.auxiliary_roots))
                        .as_deref();
                    let summary = summaries.get(&conv_id);
                    let (mut t_items, t_update) = scan_transcript_fallback(
                        &slot_root,
                        &conv_id,
                        summary,
                        None,
                        &tp,
                        detected_email,
                        tp_prev,
                        input.force_rescan,
                        now_ms,
                    );
                    output.items.append(&mut t_items);
                    if let Some(upd) = t_update {
                        parsed_files += 1;
                        output.file_updates.push(upd);
                    }
                }
            }
        }
    }

    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_scan_roots_keeps_direct_root_without_descending() {
        let existing: HashSet<&str> = [
            r"C:\Users\alice\.gemini\antigravity\conversations",
            r"C:\Users\alice\.gemini\antigravity\nested\conversations",
        ]
        .into_iter()
        .collect();
        let mut list_called = false;
        let resolved = resolve_scan_roots_with(
            r"C:\Users\alice\.gemini\antigravity",
            |p| existing.contains(p),
            |_| {
                list_called = true;
                vec![r"C:\Users\alice\.gemini\antigravity\nested".to_string()]
            },
        );
        assert!(!list_called);
        assert_eq!(resolved, vec![r"C:\Users\alice\.gemini\antigravity"]);
    }

    #[test]
    fn resolve_scan_roots_expands_orca_agy_sessions_container() {
        let existing: HashSet<&str> = [
            r"C:\Users\alice\AppData\Roaming\orca\agy-sessions\slot-b\conversations",
            r"C:\Users\alice\AppData\Roaming\orca\agy-sessions\slot-a\brain",
        ]
        .into_iter()
        .collect();
        let resolved = resolve_scan_roots_with(
            r"C:\Users\alice\AppData\Roaming\orca\agy-sessions",
            |p| existing.contains(p),
            |dir| {
                assert_eq!(dir, r"C:\Users\alice\AppData\Roaming\orca\agy-sessions");
                vec![
                    r"C:\Users\alice\AppData\Roaming\orca\agy-sessions\slot-b".to_string(),
                    r"C:\Users\alice\AppData\Roaming\orca\agy-sessions\empty-slot".to_string(),
                    r"C:\Users\alice\AppData\Roaming\orca\agy-sessions\slot-a".to_string(),
                ]
            },
        );
        assert_eq!(
            resolved,
            vec![
                r"C:\Users\alice\AppData\Roaming\orca\agy-sessions\slot-a",
                r"C:\Users\alice\AppData\Roaming\orca\agy-sessions\slot-b",
            ]
        );
    }

    #[test]
    fn resolve_scan_roots_normalizes_conversations_subdir() {
        let existing: HashSet<&str> =
            ["/home/alice/.config/orca/agy-sessions/hash1/conversations"]
                .into_iter()
                .collect();
        let resolved = resolve_scan_roots_with(
            "/home/alice/.config/orca/agy-sessions/hash1/conversations",
            |p| existing.contains(p),
            |_| Vec::new(),
        );
        assert_eq!(
            resolved,
            vec!["/home/alice/.config/orca/agy-sessions/hash1"]
        );
    }

    #[test]
    fn build_record_sets_orca_acp_identity() {
        let root = DiscoveredRoot {
            path: "/home/alice/.config/orca/agy-sessions/hash1".to_string(),
            kind: "orca_acp".to_string(),
            kind_label: "Orca Antigravity".to_string(),
            custom: false,
            exists: true,
        };
        let rec = build_record(
            &root,
            "conv-123",
            None,
            Some("/home/alice/.config/orca/agy-sessions/hash1/conversations/conv-123.db"),
            None,
            None,
            1_700_000_000_000,
            ExtractedStep {
                step_index: 1,
                model_raw: "gemini-2.5-pro".to_string(),
                model_norm: "gemini-2.5-pro".to_string(),
                reasoning: "high".to_string(),
                began_ms: Some(1_700_000_000_000),
                first_ms: Some(1_700_000_000_500),
                ended_ms: Some(1_700_000_001_000),
                uncached_input: 100,
                output: 50,
                cache_write: 0,
                cache_read: 20,
                response_id: "resp-1".to_string(),
            },
        );
        assert_eq!(rec.root_kind, "orca_acp");
        assert_eq!(rec.source_key, "antigravity:orca_acp:conv-123:r:resp-1");
        assert_eq!(rec.account_id, "local-direct:antigravity:orca_acp");
        assert_eq!(rec.account_name, "Orca Antigravity");
    }

    #[test]
    fn resolve_scan_roots_supports_isolated_instance_and_parent_container() {
        let existing: HashSet<&str> = [
            r"C:\Users\alice\.agent2api\runtime\desktop-instances\antigravity\classic\aaa\home\.gemini\antigravity\conversations",
            r"C:\Users\alice\.agent2api\runtime\desktop-instances\antigravity\classic\bbb\home\.gemini\antigravity\brain",
        ]
        .into_iter()
        .collect();

        let single = resolve_scan_roots_with(
            r"C:\Users\alice\.agent2api\runtime\desktop-instances\antigravity\classic\aaa",
            |p| existing.contains(p),
            |_| Vec::new(),
        );
        assert_eq!(
            single,
            vec![r"C:\Users\alice\.agent2api\runtime\desktop-instances\antigravity\classic\aaa\home\.gemini\antigravity"]
        );

        let container = resolve_scan_roots_with(
            r"C:\Users\alice\.agent2api\runtime\desktop-instances\antigravity\classic",
            |p| existing.contains(p),
            |_| {
                vec![
                    r"C:\Users\alice\.agent2api\runtime\desktop-instances\antigravity\classic\bbb".to_string(),
                    r"C:\Users\alice\.agent2api\runtime\desktop-instances\antigravity\classic\empty".to_string(),
                    r"C:\Users\alice\.agent2api\runtime\desktop-instances\antigravity\classic\aaa".to_string(),
                ]
            },
        );
        assert_eq!(
            container,
            vec![
                r"C:\Users\alice\.agent2api\runtime\desktop-instances\antigravity\classic\aaa\home\.gemini\antigravity",
                r"C:\Users\alice\.agent2api\runtime\desktop-instances\antigravity\classic\bbb\home\.gemini\antigravity",
            ]
        );
    }

    #[test]
    fn build_record_sets_isolated_instance_identity_with_and_without_email() {
        let root = DiscoveredRoot {
            path: r"C:\Users\alice\.agent2api\runtime\desktop-instances\antigravity\classic\aaa\home\.gemini\antigravity".to_string(),
            kind: "desktop_isolated".to_string(),
            kind_label: "Antigravity 多开窗口".to_string(),
            custom: false,
            exists: true,
        };
        let mk_step = || ExtractedStep {
            step_index: 1,
            model_raw: "gemini-2.5-pro".to_string(),
            model_norm: "gemini-2.5-pro".to_string(),
            reasoning: "high".to_string(),
            began_ms: Some(1_700_000_000_000),
            first_ms: Some(1_700_000_000_500),
            ended_ms: Some(1_700_000_001_000),
            uncached_input: 100,
            output: 50,
            cache_write: 0,
            cache_read: 20,
            response_id: "resp-iso-1".to_string(),
        };

        let with_email = build_record(
            &root,
            "conv-iso",
            None,
            None,
            None,
            Some("Alice@Example.com"),
            1_700_000_000_000,
            mk_step(),
        );
        assert_eq!(with_email.root_kind, "desktop_isolated");
        assert_eq!(with_email.source_key, "antigravity:desktop_isolated:conv-iso:r:resp-iso-1");
        assert_eq!(with_email.account_id, "local-direct:antigravity:alice@example.com");
        assert_eq!(with_email.account_name, "Alice@Example.com");
        assert_eq!(
            with_email.account_email_hint.as_deref(),
            Some("Alice@Example.com")
        );

        let without_email = build_record(
            &root,
            "conv-iso",
            None,
            None,
            None,
            None,
            1_700_000_000_000,
            mk_step(),
        );
        assert_eq!(without_email.account_id, "local-direct:antigravity:desktop_isolated");
        assert_eq!(without_email.account_name, "多开窗口");
        assert_eq!(without_email.account_email_hint, None);
    }
}
