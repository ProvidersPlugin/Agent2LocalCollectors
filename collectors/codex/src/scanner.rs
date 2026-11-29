//! Codex（CLI / IDE 扩展 / 桌面版）本地 rollout JSONL 增量采集器。
//!
//! ── 关键口径 ──────────────────────────────────────────────────
//! 1. Codex 在同一轮内可能重复输出多条 `total_token_usage` 相同的 `token_count` 事件，
//!    通过追踪累计值增量避免重复计数。
//! 2. OpenAI Responses API 的 `input_tokens` 已包含 `cached_input_tokens`，
//!    `output_tokens` 已包含 `reasoning_output_tokens`，直接对齐网关口径不重复叠加。

use std::collections::HashSet;

use agent2api_collector_sdk::{
    file_name, file_stem, fs, join_path, parse_rfc3339_ms,
    types::{DiscoveredRoot, FileState, FileUpdate, ScanInput, ScanOutput, ScanRecord},
};
use serde_json::Value;

const MAX_SCAN_FILE_BYTES: u64 = 32 * 1024 * 1024;

#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct UsageTuple {
    input: i64,
    cached: i64,
    output: i64,
    reasoning: i64,
    total: i64,
}

fn parse_usage(obj: &Value) -> UsageTuple {
    UsageTuple {
        input: obj.get("input_tokens").and_then(Value::as_i64).unwrap_or(0).max(0),
        cached: obj
            .get("cached_input_tokens")
            .and_then(Value::as_i64)
            .unwrap_or(0)
            .max(0),
        output: obj.get("output_tokens").and_then(Value::as_i64).unwrap_or(0).max(0),
        reasoning: obj
            .get("reasoning_output_tokens")
            .and_then(Value::as_i64)
            .unwrap_or(0)
            .max(0),
        total: obj.get("total_tokens").and_then(Value::as_i64).unwrap_or(0).max(0),
    }
}

fn canonical_effort(raw: &str) -> Option<&'static str> {
    let norm: String = raw
        .trim()
        .chars()
        .filter(|c| !matches!(c, ' ' | '-' | '_' | '\t'))
        .map(|c| c.to_ascii_lowercase())
        .collect();
    match norm.as_str() {
        "off" => Some("off"),
        "none" => Some("none"),
        "minimal" => Some("minimal"),
        "xlow" | "extralow" => Some("xlow"),
        "low" => Some("low"),
        "medium" | "med" => Some("medium"),
        "high" => Some("high"),
        "xhigh" | "extrahigh" => Some("xhigh"),
        "max" => Some("max"),
        "ultra" => Some("ultra"),
        _ => None,
    }
}

fn infer_provider(model: &str, model_provider: &str) -> &'static str {
    let m = model.trim().to_ascii_lowercase();
    let mp = model_provider.trim().to_ascii_lowercase();
    if m.starts_with("gpt")
        || m.starts_with("o1")
        || m.starts_with("o3")
        || m.starts_with("o4")
        || m.contains("codex")
        || mp == "openai"
    {
        "openai"
    } else {
        "codex"
    }
}

fn originator_label(root_kind: &str, originator: &str) -> String {
    if root_kind == "wsl" {
        return "WSL 目录".to_string();
    }
    let lower = originator.to_ascii_lowercase();
    if lower.contains("desktop") {
        "Codex 桌面版".to_string()
    } else if lower.contains("vscode") || lower.contains("cursor") {
        "Codex 插件".to_string()
    } else if lower.contains("cli") || lower.contains("tui") {
        "Codex CLI".to_string()
    } else if root_kind == "custom" {
        "自定义目录".to_string()
    } else {
        "Codex".to_string()
    }
}

fn scan_rollout_file(
    root: &DiscoveredRoot,
    file_path: &str,
    prev_state: Option<&FileState>,
    force_rescan: bool,
    now_ms: i64,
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

    let mut session_id = file_stem(file_path).to_string();
    let mut cwd = String::new();
    let mut originator = String::new();
    let mut model_provider = String::new();
    let mut current_model = String::new();
    let mut current_effort = String::new();
    let mut title = String::new();

    let mut prev_total = UsageTuple::default();
    let mut have_prev_total = false;

    let mut items: Vec<ScanRecord> = Vec::new();
    let mut last_turn_item_idx: Option<usize> = None;
    let mut new_last = last_done;

    let kind_slug = if root.kind.trim().is_empty() {
        "cli"
    } else {
        root.kind.trim()
    };

    for (idx, line) in text.lines().enumerate() {
        let line_no = (idx + 1) as i64;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(row) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let row_type = row.get("type").and_then(Value::as_str).unwrap_or("");
        let payload = row.get("payload").unwrap_or(&Value::Null);

        match row_type {
            "session_meta" => {
                if let Some(sid) = payload
                    .get("id")
                    .or_else(|| payload.get("session_id"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    session_id = sid.to_string();
                }
                if let Some(c) = payload
                    .get("cwd")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    cwd = c.to_string();
                }
                if let Some(o) = payload.get("originator").and_then(Value::as_str) {
                    originator = o.trim().to_string();
                }
                if let Some(mp) = payload.get("model_provider").and_then(Value::as_str) {
                    model_provider = mp.trim().to_string();
                }
            }
            "turn_context" => {
                if let Some(m) = payload
                    .get("model")
                    .or_else(|| payload.pointer("/collaboration_mode/settings/model"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    current_model = m.to_string();
                }
                if let Some(eff) = payload
                    .get("effort")
                    .or_else(|| payload.pointer("/collaboration_mode/settings/reasoning_effort"))
                    .and_then(Value::as_str)
                    .and_then(canonical_effort)
                {
                    current_effort = eff.to_string();
                }
                if cwd.is_empty() {
                    if let Some(c) = payload
                        .get("cwd")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        cwd = c.to_string();
                    }
                }
            }
            "event_msg" => {
                let ev_type = payload.get("type").and_then(Value::as_str).unwrap_or("");
                match ev_type {
                    "user_message" => {
                        if title.is_empty() {
                            if let Some(msg) = payload
                                .get("message")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                            {
                                title = msg.chars().take(80).collect();
                            }
                        }
                    }
                    "task_started" => {
                        last_turn_item_idx = None;
                    }
                    "task_complete" => {
                        if let Some(pos) = last_turn_item_idx {
                            if let Some(rec) = items.get_mut(pos) {
                                if let Some(dur) = payload.get("duration_ms").and_then(Value::as_i64)
                                {
                                    if dur > 0 {
                                        rec.duration_ms = dur;
                                    }
                                }
                                if let Some(ttft) =
                                    payload.get("time_to_first_token_ms").and_then(Value::as_i64)
                                {
                                    if ttft >= 0 {
                                        rec.first_response_ms = Some(ttft);
                                    }
                                }
                            }
                        }
                    }
                    "token_count" => {
                        let Some(info) = payload.get("info").filter(|v| v.is_object()) else {
                            continue;
                        };
                        let total_opt = info.get("total_token_usage").filter(|v| v.is_object());
                        let last_opt = info.get("last_token_usage").filter(|v| v.is_object());

                        let (delta_in, delta_cached, delta_out) = if let Some(tot_obj) = total_opt {
                            let cur = parse_usage(tot_obj);
                            if have_prev_total && cur == prev_total {
                                continue;
                            }
                            let diff = if have_prev_total
                                && cur.input >= prev_total.input
                                && cur.output >= prev_total.output
                            {
                                (
                                    cur.input - prev_total.input,
                                    (cur.cached - prev_total.cached).max(0),
                                    cur.output - prev_total.output,
                                )
                            } else if let Some(last_obj) = last_opt {
                                let last = parse_usage(last_obj);
                                (last.input, last.cached, last.output)
                            } else {
                                (cur.input, cur.cached, cur.output)
                            };
                            prev_total = cur;
                            have_prev_total = true;
                            diff
                        } else if let Some(last_obj) = last_opt {
                            let last = parse_usage(last_obj);
                            (last.input, last.cached, last.output)
                        } else {
                            continue;
                        };

                        if delta_in == 0 && delta_out == 0 {
                            continue;
                        }
                        if !force_rescan && last_done >= 0 && line_no <= last_done {
                            continue;
                        }
                        if line_no > new_last {
                            new_last = line_no;
                        }

                        let ts = row
                            .get("timestamp")
                            .and_then(Value::as_str)
                            .and_then(parse_rfc3339_ms)
                            .unwrap_or(now_ms);
                        let model = if current_model.is_empty() {
                            "codex".to_string()
                        } else {
                            current_model.clone()
                        };
                        let provider = infer_provider(&model, &model_provider);
                        let source_key = format!("codex:{}:{}:l:{}", kind_slug, session_id, line_no);

                        let pos = items.len();
                        items.push(ScanRecord {
                            source_key,
                            request_id: String::new(),
                            provider: provider.to_string(),
                            client: "Codex".to_string(),
                            root_kind: root.kind.clone(),
                            account_id: format!("local-direct:{provider}:{kind_slug}"),
                            account_name: originator_label(kind_slug, &originator),
                            account_email_hint: None,
                            model: model.clone(),
                            client_model: model,
                            reasoning: current_effort.clone(),
                            protocol: "responses".to_string(),
                            ts,
                            duration_ms: 0,
                            first_response_ms: None,
                            prompt_tokens: delta_in,
                            completion_tokens: delta_out,
                            cache_read_tokens: delta_cached.min(delta_in),
                            cache_creation_tokens: 0,
                            conversation_id: session_id.clone(),
                            conversation_title: title.clone(),
                            workspace_uri: cwd.clone(),
                            db_path: String::new(),
                            transcript_path: file_path.to_string(),
                            step_index: line_no,
                            response_id: String::new(),
                        });
                        last_turn_item_idx = Some(pos);
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    // 回填首条用户消息作为整场会话标题
    if !title.is_empty() {
        for item in &mut items {
            if item.conversation_title.is_empty() {
                item.conversation_title = title.clone();
            }
        }
    }

    (
        items,
        Some(FileUpdate {
            file_path: file_path.to_string(),
            mtime_ms: stat.mtime_ms,
            size_bytes: stat.size_bytes,
            last_step_idx: new_last,
        }),
    )
}

const BATCH_MAX_PARSED_FILES: usize = 50;
const BATCH_MAX_RECORDS: usize = 1500;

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
        let mut scan_dirs = Vec::new();
        for sub in ["sessions", "archived_sessions"] {
            let cand = join_path(&root.path, sub);
            if fs::stat(&cand).ok().is_some_and(|s| s.exists && s.is_dir) {
                scan_dirs.push(cand);
            }
        }
        if scan_dirs.is_empty() {
            scan_dirs.push(root.path.clone());
        }

        for dir in scan_dirs {
            let Ok(mut entries) = fs::list_dir(&dir, true, Some("jsonl")) else {
                continue;
            };
            entries.sort_by(|a, b| a.path.cmp(&b.path));
            for entry in entries {
                if !entry.is_file {
                    continue;
                }
                let name = file_name(&entry.path).to_ascii_lowercase();
                if name == "history.jsonl"
                    || name == "session_index.jsonl"
                    || name == "transcription-history.jsonl"
                {
                    continue;
                }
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
                let (mut items, upd) =
                    scan_rollout_file(&root, &entry.path, prev, input.force_rescan, now_ms);
                output.items.append(&mut items);
                if let Some(u) = upd {
                    parsed_files += 1;
                    output.file_updates.push(u);
                }
            }
        }
    }

    output
}
