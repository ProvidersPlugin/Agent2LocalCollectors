//! Gemini CLI 本机与 WSL 会话增量扫描器。
//!
//! 扫描规则：
//! 1. 优先识别 `~/.gemini/tmp/<project>/chats/`（以及自定义根目录下的 `.gemini/tmp/*/chats`、
//!    `tmp/*/chats`、`chats/`），显式排除 `checkpoints/`、`plans/`、`logs.json` 与凭据文件，
//!    防止与检查点快照重复统计。
//! 2. 同时兼容旧版 `session-*.json` 与新版追加式 `session-*.jsonl`（含子代理嵌套会话）。
//! 3. 按 `(mtime_ms, size_bytes)` 增量跳过未变化文件，按 `last_step_idx` 跳过已采回合，
//!    并按 `source_key`（基于 `sessionId + messageId`）去重，确保 `.json`/`.jsonl` 共存或重扫不重复计数。

use std::collections::{HashMap, HashSet};

use agent2api_collector_sdk::{
    file_name, file_stem, fs, join_path,
    types::{DiscoveredRoot, FileState, FileUpdate, ScanInput, ScanOutput, ScanRecord},
};

use crate::parser::{
    parse_active_account_email, parse_projects_map, parse_session_text, MessageRole, ParsedSession,
};

const MAX_SCAN_FILE_BYTES: u64 = 32 * 1024 * 1024;
const MAX_META_FILE_BYTES: u64 = 2 * 1024 * 1024;
const MAX_ACCOUNT_FILE_BYTES: u64 = 256 * 1024;
const MAX_PROJECT_ROOT_BYTES: u64 = 4096;
const BATCH_MAX_PARSED_FILES: usize = 50;
const BATCH_MAX_RECORDS: usize = 1500;

const IGNORED_FILENAMES: &[&str] = &[
    "logs.json",
    "settings.json",
    "projects.json",
    "google_accounts.json",
    "oauth_creds.json",
    "tokens.json",
    "trustedfolders.json",
    "mcp-oauth-tokens.json",
    "package.json",
    "tsconfig.json",
];

const IGNORED_DIR_SEGMENTS: &[&str] = &[
    "checkpoints",
    "plans",
    "otel",
    "logs",
    ".git",
    "node_modules",
];

struct DiscoveredSessionFile {
    path: String,
    mtime_ms: i64,
    size_bytes: i64,
    project_slug: String,
    project_dir: Option<String>,
}

fn infer_provider(model: &str) -> &'static str {
    let lower = model.trim().to_ascii_lowercase();
    if lower.starts_with("gemini") || lower.contains("google") {
        "gemini"
    } else {
        "gemini-cli"
    }
}

fn fallback_label(kind: &str) -> &'static str {
    match kind {
        "wsl" => "WSL 目录",
        "custom" => "自定义目录",
        _ => "Gemini CLI",
    }
}

fn is_session_extension(path: &str) -> bool {
    let name = file_name(path);
    let lower = name.to_ascii_lowercase();
    if IGNORED_FILENAMES.contains(&lower.as_str()) {
        return false;
    }
    lower.ends_with(".jsonl") || lower.ends_with(".json")
}

fn is_jsonl_path(path: &str) -> bool {
    file_name(path).to_ascii_lowercase().ends_with(".jsonl")
}

fn has_ignored_relative_segment(path: &str, base_dir: &str) -> bool {
    let norm_path = path.replace('\\', "/");
    let norm_base = base_dir.replace('\\', "/");
    let rel = norm_path
        .strip_prefix(norm_base.trim_end_matches('/'))
        .unwrap_or(&norm_path)
        .trim_start_matches('/');
    let mut parts: Vec<&str> = rel.split('/').filter(|s| !s.is_empty()).collect();
    if !parts.is_empty() {
        parts.pop(); // 仅检查目录段，不检查文件名本身
    }
    parts.into_iter().any(|seg| {
        let lower = seg.to_ascii_lowercase();
        IGNORED_DIR_SEGMENTS.contains(&lower.as_str())
    })
}

fn collect_chat_dir_files(
    chat_dir: &str,
    project_slug: &str,
    project_dir: Option<&str>,
    out: &mut Vec<DiscoveredSessionFile>,
) {
    let Ok(entries) = fs::list_dir(chat_dir, true, None) else {
        return;
    };
    for entry in entries {
        if !entry.is_file || !is_session_extension(&entry.path) {
            continue;
        }
        if has_ignored_relative_segment(&entry.path, chat_dir) {
            continue;
        }
        out.push(DiscoveredSessionFile {
            path: entry.path,
            mtime_ms: entry.mtime_ms,
            size_bytes: entry.size_bytes,
            project_slug: project_slug.to_string(),
            project_dir: project_dir.map(ToString::to_string),
        });
    }
}

fn collect_from_tmp_dir(tmp_dir: &str, out: &mut Vec<DiscoveredSessionFile>) -> bool {
    let Ok(project_entries) = fs::list_dir(tmp_dir, false, None) else {
        return false;
    };
    let mut found_any_chats_dir = false;
    for proj in project_entries {
        if !proj.is_dir {
            continue;
        }
        let chats_dir = join_path(&proj.path, "chats");
        if fs::stat(&chats_dir)
            .ok()
            .is_some_and(|s| s.exists && s.is_dir)
        {
            found_any_chats_dir = true;
            collect_chat_dir_files(&chats_dir, &proj.name, Some(&proj.path), out);
        }
    }
    found_any_chats_dir
}

fn discover_session_files(root_path: &str) -> (String, Vec<DiscoveredSessionFile>) {
    let mut files = Vec::new();

    // 1. 标准 `.gemini` 目录：`<root>/tmp/<project>/chats/`
    let direct_tmp = join_path(root_path, "tmp");
    if fs::stat(&direct_tmp)
        .ok()
        .is_some_and(|s| s.exists && s.is_dir)
    {
        collect_from_tmp_dir(&direct_tmp, &mut files);
        return (root_path.to_string(), files);
    }

    // 2. 用户填写了 `GEMINI_CLI_HOME` 父目录：`<root>/.gemini/tmp/<project>/chats/`
    let nested_gemini = join_path(root_path, ".gemini");
    let nested_tmp = join_path(&nested_gemini, "tmp");
    if fs::stat(&nested_tmp)
        .ok()
        .is_some_and(|s| s.exists && s.is_dir)
    {
        collect_from_tmp_dir(&nested_tmp, &mut files);
        return (nested_gemini, files);
    }

    // 3. 用户填写了单个项目目录：`<root>/chats/`
    let direct_chats = join_path(root_path, "chats");
    if fs::stat(&direct_chats)
        .ok()
        .is_some_and(|s| s.exists && s.is_dir)
    {
        let slug = file_name(root_path).to_string();
        collect_chat_dir_files(&direct_chats, &slug, Some(root_path), &mut files);
        return (root_path.to_string(), files);
    }

    // 4. 用户直接填写了 `tmp` 目录（其子目录下包含 `chats/`）
    if collect_from_tmp_dir(root_path, &mut files) {
        return (root_path.to_string(), files);
    }

    // 5. 用户直接填写了 `chats` 目录或自定义会话文件目录
    collect_chat_dir_files(root_path, "", None, &mut files);
    (root_path.to_string(), files)
}

fn read_small_text(path: &str, max_bytes: u64) -> Option<String> {
    let st = fs::stat(path).ok()?;
    if !st.exists || !st.is_file || st.size_bytes <= 0 || st.size_bytes as u64 > max_bytes {
        return None;
    }
    fs::read_text(path, max_bytes).ok()
}

fn load_root_context(gemini_base: &str) -> (HashMap<String, String>, Option<String>) {
    let projects_path = join_path(gemini_base, "projects.json");
    let projects = read_small_text(&projects_path, MAX_META_FILE_BYTES)
        .map(|text| parse_projects_map(&text))
        .unwrap_or_default();

    let accounts_path = join_path(gemini_base, "google_accounts.json");
    let email = read_small_text(&accounts_path, MAX_ACCOUNT_FILE_BYTES)
        .and_then(|text| parse_active_account_email(&text));

    (projects, email)
}

fn resolve_workspace_for_file(
    file: &DiscoveredSessionFile,
    session: &ParsedSession,
    projects: &HashMap<String, String>,
    project_root_cache: &mut HashMap<String, String>,
) -> String {
    if !session.workspace.trim().is_empty() {
        return session.workspace.trim().to_string();
    }
    if let Some(ref pdir) = file.project_dir {
        if let Some(cached) = project_root_cache.get(pdir) {
            if !cached.is_empty() {
                return cached.clone();
            }
        } else {
            let root_file = join_path(pdir, ".project_root");
            let loaded = read_small_text(&root_file, MAX_PROJECT_ROOT_BYTES)
                .map(|s| s.trim().to_string())
                .unwrap_or_default();
            project_root_cache.insert(pdir.clone(), loaded.clone());
            if !loaded.is_empty() {
                return loaded;
            }
        }
    }
    for key in [&session.project_hash, &file.project_slug] {
        let k = key.trim();
        if k.is_empty() {
            continue;
        }
        if let Some(ws) = projects.get(k).or_else(|| projects.get(&k.to_ascii_lowercase())) {
            return ws.clone();
        }
    }
    String::new()
}

/// 将已解析的会话转换为标准 `ScanRecord` 列表并返回推进后的 `last_step_idx`。
pub fn extract_records_from_session(
    root: &DiscoveredRoot,
    file_path: &str,
    file_mtime_ms: i64,
    session: &ParsedSession,
    workspace_uri: &str,
    account_email_hint: Option<&str>,
    last_done: i64,
    force_rescan: bool,
    now_ms: i64,
) -> (Vec<ScanRecord>, i64) {
    let conv_id = if session.session_id.trim().is_empty() {
        file_stem(file_path).to_string()
    } else {
        session.session_id.trim().to_string()
    };
    let title = session.conversation_title();
    let kind_slug = if root.kind.trim().is_empty() {
        "cli"
    } else {
        root.kind.trim()
    };

    let mut new_last = last_done;
    let mut items = Vec::new();

    for (idx, msg) in session.messages.iter().enumerate() {
        if msg.role == MessageRole::User {
            continue;
        }
        let Some(ref tokens) = msg.tokens else {
            continue;
        };
        let (prompt_tokens, completion_tokens, cache_read_tokens) = tokens.to_gateway_usage();
        if prompt_tokens == 0 && completion_tokens == 0 && cache_read_tokens == 0 {
            continue;
        }

        let step_index = (idx + 1) as i64;
        if !force_rescan && last_done >= 0 && step_index <= last_done {
            continue;
        }
        if step_index > new_last {
            new_last = step_index;
        }

        let model = if !msg.model.trim().is_empty() {
            msg.model.trim().to_string()
        } else if !session.default_model.trim().is_empty() {
            session.default_model.trim().to_string()
        } else {
            "gemini-cli".to_string()
        };
        let provider = infer_provider(&model);

        let ts = msg
            .timestamp_ms
            .or(session.last_updated_ms)
            .or(session.start_time_ms)
            .or_else(|| (file_mtime_ms > 0).then_some(file_mtime_ms))
            .unwrap_or(now_ms);

        let msg_id = msg.id.trim();
        let source_key = if !msg_id.is_empty() {
            format!("gemini-cli:{kind_slug}:{conv_id}:m:{msg_id}")
        } else {
            format!("gemini-cli:{kind_slug}:{conv_id}:idx:{step_index}")
        };

        items.push(ScanRecord {
            source_key,
            request_id: String::new(),
            provider: provider.to_string(),
            client: "Gemini CLI".to_string(),
            root_kind: root.kind.clone(),
            account_id: format!("local-direct:{provider}:{kind_slug}"),
            account_name: fallback_label(kind_slug).to_string(),
            account_email_hint: account_email_hint.map(ToString::to_string),
            model: model.clone(),
            client_model: model,
            reasoning: msg.reasoning.clone(),
            protocol: "gemini".to_string(),
            ts,
            duration_ms: msg.duration_ms.max(0),
            first_response_ms: None,
            prompt_tokens,
            completion_tokens,
            cache_read_tokens,
            cache_creation_tokens: 0,
            conversation_id: conv_id.clone(),
            conversation_title: title.clone(),
            workspace_uri: workspace_uri.to_string(),
            db_path: String::new(),
            transcript_path: file_path.to_string(),
            step_index,
            response_id: msg_id.to_string(),
        });
    }

    (items, new_last)
}

fn scan_session_file(
    root: &DiscoveredRoot,
    file: &DiscoveredSessionFile,
    prev_state: Option<&FileState>,
    force_rescan: bool,
    now_ms: i64,
    projects: &HashMap<String, String>,
    account_email: Option<&str>,
    project_root_cache: &mut HashMap<String, String>,
) -> (Vec<ScanRecord>, Option<FileUpdate>) {
    let Ok(stat) = fs::stat(&file.path) else {
        return (Vec::new(), None);
    };
    if !stat.exists || !stat.is_file || stat.size_bytes <= 0 {
        return (Vec::new(), None);
    }
    if !force_rescan {
        if let Some(prev) = prev_state {
            if prev.mtime_ms == stat.mtime_ms && prev.size_bytes == stat.size_bytes {
                return (Vec::new(), None);
            }
        }
    }
    if stat.size_bytes as u64 > MAX_SCAN_FILE_BYTES {
        return (Vec::new(), None);
    }
    let Ok(text) = fs::read_text(&file.path, MAX_SCAN_FILE_BYTES) else {
        return (Vec::new(), None);
    };

    let last_done = if force_rescan {
        -1
    } else {
        prev_state.map(|s| s.last_step_idx).unwrap_or(-1)
    };

    let fallback_sid = file_stem(&file.path);
    let Some(session) = parse_session_text(&text, fallback_sid) else {
        return (
            Vec::new(),
            Some(FileUpdate {
                file_path: file.path.clone(),
                mtime_ms: stat.mtime_ms,
                size_bytes: stat.size_bytes,
                last_step_idx: last_done,
            }),
        );
    };

    let workspace = resolve_workspace_for_file(file, &session, projects, project_root_cache);
    let (items, new_last) = extract_records_from_session(
        root,
        &file.path,
        stat.mtime_ms,
        &session,
        &workspace,
        account_email,
        last_done,
        force_rescan,
        now_ms,
    );

    (
        items,
        Some(FileUpdate {
            file_path: file.path.clone(),
            mtime_ms: stat.mtime_ms,
            size_bytes: stat.size_bytes,
            last_step_idx: new_last,
        }),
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

    let mut seen_files: HashSet<String> = HashSet::new();
    let mut seen_source_keys: HashSet<String> = HashSet::new();

    for root in input.roots.into_iter().filter(|r| r.exists) {
        let (gemini_base, mut files) = discover_session_files(&root.path);
        // 优先处理新版 `.jsonl`，再处理同目录旧版 `.json`，配合 `seen_source_keys` 防止重复统计
        files.sort_by(|a, b| {
            let a_rank = if is_jsonl_path(&a.path) { 0u8 } else { 1u8 };
            let b_rank = if is_jsonl_path(&b.path) { 0u8 } else { 1u8 };
            a_rank.cmp(&b_rank).then_with(|| a.path.cmp(&b.path))
        });

        let (projects, account_email) = load_root_context(&gemini_base);
        let mut project_root_cache: HashMap<String, String> = HashMap::new();

        for file in files {
            if !seen_files.insert(file.path.clone()) {
                continue;
            }
            let prev = input.file_states.get(&file.path).or_else(|| {
                file.path
                    .strip_prefix(r"\\?\")
                    .and_then(|s| input.file_states.get(s))
            });
            if !input.force_rescan {
                if let Some(p) = prev {
                    if p.mtime_ms == file.mtime_ms && p.size_bytes == file.size_bytes {
                        continue;
                    }
                }
            }
            if !output.file_updates.is_empty()
                && (parsed_files >= BATCH_MAX_PARSED_FILES
                    || output.items.len() >= BATCH_MAX_RECORDS)
            {
                output.has_more = true;
                return output;
            }
            let (items, upd) = scan_session_file(
                &root,
                &file,
                prev,
                input.force_rescan,
                now_ms,
                &projects,
                account_email.as_deref(),
                &mut project_root_cache,
            );
            for rec in items {
                if seen_source_keys.insert(rec.source_key.clone()) {
                    output.items.push(rec);
                }
            }
            if let Some(u) = upd {
                parsed_files += 1;
                output.file_updates.push(u);
            }
        }
    }

    output
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_root() -> DiscoveredRoot {
        DiscoveredRoot {
            path: r"C:\Users\demo\.gemini".to_string(),
            kind: "cli".to_string(),
            kind_label: "Gemini CLI".to_string(),
            custom: false,
            exists: true,
        }
    }

    #[test]
    fn incremental_scan_skips_processed_turns_and_picks_up_new_turns() {
        let json_v1 = r#"{
            "sessionId": "sess-inc",
            "startTime": "2026-06-06T10:00:00.000Z",
            "messages": [
                {"id": "u1", "timestamp": "2026-06-06T10:00:01.000Z", "type": "user", "content": "Hi"},
                {
                    "id": "g1",
                    "timestamp": "2026-06-06T10:00:03.000Z",
                    "type": "gemini",
                    "model": "gemini-2.5-pro",
                    "content": "Hello",
                    "tokens": {"input": 200, "output": 50, "cached": 100, "thoughts": 10, "tool": 0, "total": 260}
                },
                {"id": "u2", "timestamp": "2026-06-06T10:00:10.000Z", "type": "user", "content": "Next"},
                {"id": "g2", "timestamp": "2026-06-06T10:00:11.000Z", "type": "gemini", "model": "gemini-2.5-pro", "content": "Streaming..."}
            ]
        }"#;
        let root = sample_root();
        let path = r"C:\Users\demo\.gemini\tmp\proj\chats\session-1.json";

        let s1 = parse_session_text(json_v1, "session-1").unwrap();
        let (items1, last1) = extract_records_from_session(
            &root,
            path,
            1_780_740_011_000,
            &s1,
            r"D:\Code\App",
            Some("demo@gmail.com"),
            -1,
            false,
            1_780_740_020_000,
        );
        // g2 暂无 tokens，因此仅采 g1，水位停在 2
        assert_eq!(items1.len(), 1);
        assert_eq!(last1, 2);
        assert_eq!(items1[0].protocol, "gemini");
        assert_eq!(items1[0].provider, "gemini");
        assert_eq!(items1[0].prompt_tokens, 200);
        assert_eq!(items1[0].completion_tokens, 60);
        assert_eq!(items1[0].cache_read_tokens, 100);
        assert_eq!(items1[0].source_key, "gemini-cli:cli:sess-inc:m:g1");
        assert_eq!(items1[0].workspace_uri, r"D:\Code\App");
        assert_eq!(items1[0].account_email_hint.as_deref(), Some("demo@gmail.com"));

        // 第二次扫描：g2 补上了 tokens
        let json_v2 = r#"{
            "sessionId": "sess-inc",
            "startTime": "2026-06-06T10:00:00.000Z",
            "messages": [
                {"id": "u1", "timestamp": "2026-06-06T10:00:01.000Z", "type": "user", "content": "Hi"},
                {
                    "id": "g1",
                    "timestamp": "2026-06-06T10:00:03.000Z",
                    "type": "gemini",
                    "model": "gemini-2.5-pro",
                    "content": "Hello",
                    "tokens": {"input": 200, "output": 50, "cached": 100, "thoughts": 10, "tool": 0, "total": 260}
                },
                {"id": "u2", "timestamp": "2026-06-06T10:00:10.000Z", "type": "user", "content": "Next"},
                {
                    "id": "g2",
                    "timestamp": "2026-06-06T10:00:12.000Z",
                    "type": "gemini",
                    "model": "gemini-2.5-pro",
                    "content": "Done",
                    "tokens": {"input": 420, "output": 80, "cached": 250, "thoughts": 30, "tool": 0, "total": 530}
                }
            ]
        }"#;
        let s2 = parse_session_text(json_v2, "session-1").unwrap();
        let (items2, last2) = extract_records_from_session(
            &root,
            path,
            1_780_740_012_000,
            &s2,
            r"D:\Code\App",
            Some("demo@gmail.com"),
            last1,
            false,
            1_780_740_020_000,
        );
        assert_eq!(items2.len(), 1);
        assert_eq!(last2, 4);
        assert_eq!(items2[0].source_key, "gemini-cli:cli:sess-inc:m:g2");
        assert_eq!(items2[0].prompt_tokens, 420);
        assert_eq!(items2[0].completion_tokens, 110);
        assert_eq!(items2[0].cache_read_tokens, 250);
    }

    #[test]
    fn filters_non_session_files_and_checkpoints_dirs() {
        assert!(!is_session_extension(r"C:\Users\u\.gemini\tmp\p\logs.json"));
        assert!(!is_session_extension(r"C:\Users\u\.gemini\settings.json"));
        assert!(!is_session_extension(r"C:\Users\u\.gemini\oauth_creds.json"));
        assert!(is_session_extension(
            r"C:\Users\u\.gemini\tmp\p\chats\session-2026-06-06.json"
        ));
        assert!(is_session_extension(
            r"C:\Users\u\.gemini\tmp\p\chats\session-2026-06-06.jsonl"
        ));
        assert!(has_ignored_relative_segment(
            r"C:\Users\u\.gemini\tmp\p\checkpoints\cp-1.json",
            r"C:\Users\u\.gemini\tmp\p"
        ));
        assert!(!has_ignored_relative_segment(
            r"C:\Users\logs\.gemini\tmp\p\chats\session-1.jsonl",
            r"C:\Users\logs\.gemini\tmp\p\chats"
        ));
    }
}
