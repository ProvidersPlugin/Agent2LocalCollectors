//! Kimi CLI / Kimi Code CLI 目录扫描调度与增量水位管理。

use std::collections::{HashMap, HashSet};

use agent2api_collector_sdk::{
    file_name, fs, join_path,
    types::{DiscoveredRoot, FileState, FileUpdate, ScanInput, ScanOutput, ScanRecord},
};

use crate::metadata::{
    load_root_metadata, load_session_meta, parse_session_path, RootMetadata, SessionMeta,
};
use crate::parser::{parse_context_jsonl, parse_wire_jsonl, FileParseContext};

const MAX_SCAN_FILE_BYTES: u64 = 32 * 1024 * 1024;
const BATCH_MAX_PARSED_FILES: usize = 50;
const BATCH_MAX_RECORDS: usize = 1500;

fn scan_single_file(
    root: &DiscoveredRoot,
    root_meta: &RootMetadata,
    file_path: &str,
    is_wire: bool,
    prev_state: Option<&FileState>,
    force_rescan: bool,
    now_ms: i64,
    session_meta_cache: &mut HashMap<String, SessionMeta>,
) -> (Vec<ScanRecord>, Option<FileUpdate>) {
    let Ok(stat) = fs::stat(file_path) else {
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
    let Ok(text) = fs::read_text(file_path, MAX_SCAN_FILE_BYTES) else {
        return (Vec::new(), None);
    };

    let last_done = if force_rescan {
        -1
    } else {
        prev_state.map(|s| s.last_step_idx).unwrap_or(-1)
    };
    let path_info = parse_session_path(file_path);
    let session_meta = session_meta_cache
        .entry(path_info.session_dir.clone())
        .or_insert_with(|| load_session_meta(&path_info.session_dir))
        .clone();
    let fallback_ts_ms = if stat.mtime_ms > 0 {
        stat.mtime_ms
    } else {
        now_ms
    };
    let ctx = FileParseContext {
        root_kind: &root.kind,
        file_path,
        path_info,
        session_meta,
        root_meta,
        last_done,
        force_rescan,
        fallback_ts_ms,
    };

    let parsed = if is_wire {
        parse_wire_jsonl(&text, &ctx)
    } else {
        parse_context_jsonl(&text, &ctx)
    };

    (
        parsed.items,
        Some(FileUpdate {
            file_path: file_path.to_string(),
            mtime_ms: stat.mtime_ms,
            size_bytes: stat.size_bytes,
            last_step_idx: parsed.new_last,
        }),
    )
}

fn norm_dir_key(path: &str) -> String {
    path.replace('\\', "/")
        .trim_end_matches('/')
        .to_ascii_lowercase()
}

pub fn scan(input: ScanInput) -> ScanOutput {
    let mut output = ScanOutput::default();
    let mut parsed_files = 0usize;
    let now_ms = if input.now_ms > 0 {
        input.now_ms
    } else {
        agent2api_collector_sdk::now_ms()
    };
    let mut seen_files = HashSet::new();

    for root in input.roots.into_iter().filter(|r| r.exists) {
        let root_meta = load_root_metadata(&root.path);
        let scan_dir = {
            let sessions = join_path(&root.path, "sessions");
            if fs::stat(&sessions)
                .ok()
                .is_some_and(|s| s.exists && s.is_dir)
            {
                sessions
            } else {
                root.path.clone()
            }
        };
        let Ok(entries) = fs::list_dir(&scan_dir, true, Some("jsonl")) else {
            continue;
        };

        let mut wire_entries = Vec::new();
        let mut context_entries = Vec::new();
        let mut wire_session_dirs = HashSet::new();

        for entry in entries {
            if !entry.is_file {
                continue;
            }
            let lower_name = file_name(&entry.path).to_ascii_lowercase();
            if lower_name == "wire.jsonl" {
                let info = parse_session_path(&entry.path);
                if !info.session_dir.is_empty() {
                    wire_session_dirs.insert(norm_dir_key(&info.session_dir));
                }
                wire_entries.push(entry);
            } else if lower_name == "context.jsonl" {
                context_entries.push(entry);
            }
        }

        wire_entries.sort_by(|a, b| a.path.cmp(&b.path));
        context_entries.sort_by(|a, b| a.path.cmp(&b.path));

        let mut ordered_targets: Vec<(fs::DirEntry, bool)> = Vec::new();
        for e in wire_entries {
            ordered_targets.push((e, true));
        }
        for e in context_entries {
            let info = parse_session_path(&e.path);
            if !info.session_dir.is_empty()
                && wire_session_dirs.contains(&norm_dir_key(&info.session_dir))
            {
                continue;
            }
            ordered_targets.push((e, false));
        }

        let mut session_meta_cache: HashMap<String, SessionMeta> = HashMap::new();

        for (entry, is_wire) in ordered_targets {
            if !seen_files.insert(entry.path.clone()) {
                continue;
            }
            let prev = input.file_states.get(&entry.path).or_else(|| {
                entry
                    .path
                    .strip_prefix(r"\\?\")
                    .and_then(|s| input.file_states.get(s))
            });
            if !input.force_rescan {
                if let Some(p) = prev {
                    if p.mtime_ms == entry.mtime_ms && p.size_bytes == entry.size_bytes {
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

            let (mut items, upd) = scan_single_file(
                &root,
                &root_meta,
                &entry.path,
                is_wire,
                prev,
                input.force_rescan,
                now_ms,
                &mut session_meta_cache,
            );
            output.items.append(&mut items);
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
    use crate::config::parse_config_toml;
    use crate::metadata::{parse_kimi_json, parse_session_index_jsonl};

    #[test]
    fn parses_legacy_kimi_cli_wire_jsonl_and_deduplicates_status_updates() {
        let mut root_meta = RootMetadata::default();
        root_meta.config = parse_config_toml(
            r#"
default_model = "moonshot/kimi-k2-thinking"

[providers.moonshot]
type = "kimi"

[models."moonshot/kimi-k2-thinking"]
provider = "moonshot"
model = "kimi-k2-thinking"
"#,
        );
        parse_kimi_json(
            r#"{"work_dirs":[{"path":"/home/alice/demo","last_session_id":"sess-01"}]}"#,
            &mut root_meta,
        );

        let wire = r#"{"type":"metadata","protocol_version":"1.3"}
{"timestamp":1770983420.10,"message":{"type":"TurnBegin","payload":{"user_input":"帮我排查登录接口超时"}}}
{"timestamp":1770983421.00,"message":{"type":"StepBegin","payload":{"n":1}}}
{"timestamp":1770983425.25,"message":{"type":"StatusUpdate","payload":{"context_usage":0.12,"token_usage":{"input_other":1000,"output":200,"input_cache_read":400,"input_cache_creation":100},"message_id":"chatcmpl-1"}}}
{"timestamp":1770983426.42,"message":{"type":"StatusUpdate","payload":{"context_usage":0.15,"token_usage":{"input_other":1562,"output":2463,"input_cache_read":500,"input_cache_creation":100},"message_id":"chatcmpl-1"}}}
{"timestamp":1770983427.00,"message":{"type":"StatusUpdate","payload":{"context_usage":0.15,"plan_mode":false}}}
{"timestamp":1770983430.50,"message":{"type":"SubagentEvent","payload":{"task_tool_call_id":"call_sub_1","event":{"type":"StatusUpdate","payload":{"token_usage":{"input_other":300,"output":120,"input_cache_read":50,"input_cache_creation":0},"message_id":"chatcmpl-sub-1"}}}}}
"#;

        let path = "/home/alice/.kimi/sessions/8f3d2/sess-01/wire.jsonl";
        let ctx = FileParseContext {
            root_kind: "cli",
            file_path: path,
            path_info: parse_session_path(path),
            session_meta: SessionMeta::default(),
            root_meta: &root_meta,
            last_done: -1,
            force_rescan: false,
            fallback_ts_ms: 1770983400000,
        };
        let parsed = parse_wire_jsonl(wire, &ctx);
        assert_eq!(parsed.items.len(), 2);

        let first = &parsed.items[0];
        assert_eq!(first.model, "kimi-k2-thinking");
        assert_eq!(first.provider, "moonshot");
        assert_eq!(first.protocol, "chat_completions");
        assert_eq!(first.prompt_tokens, 2162);
        assert_eq!(first.completion_tokens, 2463);
        assert_eq!(first.cache_read_tokens, 500);
        assert_eq!(first.cache_creation_tokens, 100);
        assert_eq!(first.ts, 1770983426420);
        assert_eq!(first.conversation_title, "帮我排查登录接口超时");
        assert_eq!(first.workspace_uri, "/home/alice/demo");
        assert_eq!(first.response_id, "chatcmpl-1");

        let sub = &parsed.items[1];
        assert_eq!(sub.prompt_tokens, 350);
        assert_eq!(sub.completion_tokens, 120);
        assert_eq!(sub.cache_read_tokens, 50);
        assert_eq!(sub.response_id, "chatcmpl-sub-1");
        assert_ne!(first.source_key, sub.source_key);
    }

    #[test]
    fn parses_modern_kimi_code_usage_records_and_skips_session_totals() {
        let mut root_meta = RootMetadata::default();
        parse_session_index_jsonl(
            r#"{"sessionId":"s-100","workDirKey":"wk-demo","workDir":"D:\\Code\\App","title":"重构认证模块"}"#,
            &mut root_meta,
        );

        let wire = r#"{"type":"turn.begin","timestamp":"2026-03-15T10:00:00.000Z","origin":{"kind":"user"},"prompt":"帮我重构认证模块"}
{"type":"llm.request","timestamp":"2026-03-15T10:00:01.000Z","model":"kimi-k2.5","reasoning_effort":"high"}
{"type":"usage.record","timestamp":"2026-03-15T10:00:05.500Z","model":"kimi-code/kimi-for-coding","usage":{"inputOther":3064,"output":76,"inputCacheRead":14848,"inputCacheCreation":256},"usageScope":"turn"}
{"type":"usage.record","timestamp":"2026-03-15T10:00:05.600Z","model":"kimi-code/kimi-for-coding","usage":{"inputOther":3064,"output":76,"inputCacheRead":14848,"inputCacheCreation":256},"usageScope":"session"}
{"type":"usage.record","timestamp":"2026-03-15T10:01:10.000Z","model":"kimi-code/kimi-for-coding","usage":{"inputOther":500,"output":120,"inputCacheRead":16000,"inputCacheCreation":0},"usageScope":"turn"}
{"type":"usage.record","timestamp":"2026-03-15T10:01:10.100Z","model":"kimi-code/kimi-for-coding","usage":{"inputOther":3564,"output":196,"inputCacheRead":30848,"inputCacheCreation":256},"usageScope":"session"}
"#;

        let path = r"C:\Users\Alice\.kimi-code\sessions\wk-demo\s-100\agents\main\wire.jsonl";
        let ctx = FileParseContext {
            root_kind: "kimi_code",
            file_path: path,
            path_info: parse_session_path(path),
            session_meta: SessionMeta::default(),
            root_meta: &root_meta,
            last_done: -1,
            force_rescan: false,
            fallback_ts_ms: 1773568800000,
        };
        let parsed = parse_wire_jsonl(wire, &ctx);
        assert_eq!(parsed.items.len(), 2);

        let r1 = &parsed.items[0];
        assert_eq!(r1.model, "kimi-k2.5");
        assert_eq!(r1.client_model, "kimi-code/kimi-for-coding");
        assert_eq!(r1.reasoning, "high");
        assert_eq!(r1.prompt_tokens, 3064 + 14848 + 256);
        assert_eq!(r1.completion_tokens, 76);
        assert_eq!(r1.cache_read_tokens, 14848);
        assert_eq!(r1.cache_creation_tokens, 256);
        assert_eq!(r1.conversation_title, "重构认证模块");
        assert_eq!(r1.workspace_uri, r"D:\Code\App");

        let r2 = &parsed.items[1];
        assert_eq!(r2.model, "kimi-for-coding");
        assert_eq!(r2.client_model, "kimi-code/kimi-for-coding");
        assert_eq!(r2.prompt_tokens, 500 + 16000);
        assert_eq!(r2.completion_tokens, 120);

        let ctx_inc = FileParseContext {
            last_done: 3,
            ..ctx
        };
        let inc = parse_wire_jsonl(wire, &ctx_inc);
        assert_eq!(inc.items.len(), 1);
        assert_eq!(inc.items[0].step_index, 5);
    }

    #[test]
    fn falls_back_to_session_cumulative_deltas_when_no_turn_records() {
        let root_meta = RootMetadata::default();
        let wire = r#"{"type":"usage.record","timestamp":1773568801.0,"model":"kimi-for-coding","usage":{"inputOther":100,"output":20,"inputCacheRead":50,"inputCacheCreation":0},"usageScope":"session"}
{"type":"usage.record","timestamp":1773568802.0,"model":"kimi-for-coding","usage":{"inputOther":100,"output":20,"inputCacheRead":50,"inputCacheCreation":0},"usageScope":"session"}
{"type":"usage.record","timestamp":1773568810.0,"model":"kimi-for-coding","usage":{"inputOther":260,"output":65,"inputCacheRead":150,"inputCacheCreation":0},"usageScope":"session"}
"#;
        let path = "/home/alice/.kimi-code/sessions/wk/s-cum/agents/main/wire.jsonl";
        let ctx = FileParseContext {
            root_kind: "kimi_code",
            file_path: path,
            path_info: parse_session_path(path),
            session_meta: SessionMeta::default(),
            root_meta: &root_meta,
            last_done: -1,
            force_rescan: false,
            fallback_ts_ms: 1773568800000,
        };
        let parsed = parse_wire_jsonl(wire, &ctx);
        assert_eq!(parsed.items.len(), 2);
        assert_eq!(parsed.items[0].prompt_tokens, 150);
        assert_eq!(parsed.items[0].completion_tokens, 20);
        assert_eq!(parsed.items[1].prompt_tokens, 260);
        assert_eq!(parsed.items[1].completion_tokens, 45);
        assert_eq!(parsed.items[1].cache_read_tokens, 100);
    }

    #[test]
    fn parses_context_jsonl_fallback_without_double_counting_usage() {
        let root_meta = RootMetadata::default();
        let content = r#"{"role":"user","content":"解释 Rust 所有权"}
{"role":"assistant","content":[{"type":"text","text":"所有权是..."}]}
{"role":"_usage","token_count":1200}
{"role":"user","content":"再给个例子"}
{"role":"assistant","content":"好的..."}
{"role":"_usage","token_count":2100}
{"role":"_checkpoint","id":1}
{"role":"_usage","token_count":2100}
"#;
        let path = "/home/alice/.kimi/sessions/abc/s-legacy/context.jsonl";
        let ctx = FileParseContext {
            root_kind: "cli",
            file_path: path,
            path_info: parse_session_path(path),
            session_meta: SessionMeta::default(),
            root_meta: &root_meta,
            last_done: -1,
            force_rescan: false,
            fallback_ts_ms: 1770983400000,
        };
        let parsed = parse_context_jsonl(content, &ctx);
        assert_eq!(parsed.items.len(), 2);
        assert_eq!(parsed.items[0].prompt_tokens, 1200);
        assert_eq!(parsed.items[1].prompt_tokens, 900);
        assert_eq!(parsed.items[0].conversation_title, "解释 Rust 所有权");
    }
}
