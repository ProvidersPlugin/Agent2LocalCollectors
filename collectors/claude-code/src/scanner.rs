//! Claude Code 本地会话增量扫描（支持按 message.id/requestId 合并流式多行与缓存统计）。

use std::collections::HashMap;

use agent2api_collector_sdk::{
    file_name, file_stem, fs, join_path, parse_rfc3339_ms,
    types::{DiscoveredRoot, FileState, FileUpdate, ScanInput, ScanOutput, ScanRecord},
};
use serde_json::Value;

const MAX_SCAN_FILE_BYTES: u64 = 32 * 1024 * 1024;

struct CollapsedTurn {
    dedup_key: String,
    response_id: String,
    step_index: i64,
    model: String,
    reasoning: String,
    ts: i64,
    uncached_input: i64,
    output: i64,
    cache_read: i64,
    cache_creation: i64,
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

fn infer_provider(model: &str) -> &'static str {
    let lower = model.trim().to_ascii_lowercase();
    if lower.starts_with("claude") || lower.contains("anthropic") {
        "anthropic"
    } else {
        "claude-code"
    }
}

fn fallback_label(kind: &str) -> &'static str {
    match kind {
        "wsl" => "WSL 目录",
        "custom" => "自定义目录",
        _ => "Claude Code",
    }
}

fn extract_user_preview(msg: &Value) -> String {
    let Some(content) = msg.get("content") else {
        return String::new();
    };
    if let Some(s) = content.as_str() {
        return s.trim().chars().take(80).collect();
    }
    if let Some(arr) = content.as_array() {
        for item in arr {
            if item.get("type").and_then(Value::as_str) == Some("text") {
                if let Some(t) = item.get("text").and_then(Value::as_str) {
                    let clean = t.trim();
                    if !clean.is_empty() && !clean.starts_with("<system-reminder>") {
                        return clean.chars().take(80).collect();
                    }
                }
            }
        }
    }
    String::new()
}

fn scan_jsonl_file(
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
    let mut title = String::new();
    let mut first_user_title = String::new();
    let mut cwd = String::new();
    let mut last_api_effort = String::new();

    let mut turns: Vec<CollapsedTurn> = Vec::new();
    let mut key_pos: HashMap<String, usize> = HashMap::new();

    for (idx, line) in text.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(row) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        if let Some(sid) = row
            .get("sessionId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if session_id.is_empty() {
                session_id = sid.to_string();
            }
        }
        if cwd.is_empty() {
            if let Some(c) = row
                .get("cwd")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                cwd = c.to_string();
            }
        }

        let row_type = row.get("type").and_then(Value::as_str).unwrap_or("");
        match row_type {
            "ai-title" | "custom-title" => {
                if let Some(t) = row
                    .get("aiTitle")
                    .or_else(|| row.get("customTitle"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    title = t.to_string();
                }
            }
            "user" => {
                if first_user_title.is_empty() {
                    if let Some(msg) = row.get("message") {
                        first_user_title = extract_user_preview(msg);
                    }
                }
            }
            "api-request" => {
                if let Some(eff) = row
                    .pointer("/params/output_config/effort")
                    .and_then(Value::as_str)
                    .and_then(canonical_effort)
                {
                    last_api_effort = eff.to_string();
                }
            }
            "assistant" => {
                let Some(msg) = row.get("message") else {
                    continue;
                };
                let Some(usage) = msg.get("usage") else {
                    continue;
                };
                let model = msg
                    .get("model")
                    .and_then(Value::as_str)
                    .or_else(|| row.get("requestedModel").and_then(Value::as_str))
                    .map(str::trim)
                    .unwrap_or("");
                if model.is_empty() || model == "<synthetic>" {
                    continue;
                }

                let uncached_input = usage
                    .get("input_tokens")
                    .and_then(Value::as_i64)
                    .unwrap_or(0)
                    .max(0);
                let output = usage
                    .get("output_tokens")
                    .and_then(Value::as_i64)
                    .unwrap_or(0)
                    .max(0);
                let cache_read = usage
                    .get("cache_read_input_tokens")
                    .and_then(Value::as_i64)
                    .unwrap_or(0)
                    .max(0);
                let cache_creation = usage
                    .get("cache_creation_input_tokens")
                    .and_then(Value::as_i64)
                    .unwrap_or(0)
                    .max(0);

                if uncached_input == 0 && output == 0 && cache_read == 0 && cache_creation == 0 {
                    continue;
                }

                let step_index = (idx + 1) as i64;
                let ts = row
                    .get("timestamp")
                    .and_then(Value::as_str)
                    .and_then(parse_rfc3339_ms)
                    .unwrap_or(now_ms);
                let msg_id = msg
                    .get("id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or("");
                let req_ref = row
                    .get("requestId")
                    .or_else(|| row.get("requestRef"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or("");

                let response_id = if !msg_id.is_empty() {
                    msg_id.to_string()
                } else if !req_ref.is_empty() {
                    req_ref.to_string()
                } else {
                    String::new()
                };
                let dedup_key = if !msg_id.is_empty() && !req_ref.is_empty() {
                    format!("{msg_id}:{req_ref}")
                } else if !response_id.is_empty() {
                    response_id.clone()
                } else {
                    format!("line:{step_index}")
                };

                let reasoning = row
                    .get("perTurnEffort")
                    .and_then(Value::as_str)
                    .and_then(canonical_effort)
                    .or_else(|| {
                        row.get("effort")
                            .and_then(Value::as_str)
                            .and_then(canonical_effort)
                    })
                    .map(ToString::to_string)
                    .unwrap_or_else(|| last_api_effort.clone());

                if let Some(&pos) = key_pos.get(&dedup_key) {
                    let existing = &mut turns[pos];
                    existing.step_index = existing.step_index.max(step_index);
                    existing.ts = existing.ts.max(ts);
                    existing.uncached_input = existing.uncached_input.max(uncached_input);
                    existing.output = existing.output.max(output);
                    existing.cache_read = existing.cache_read.max(cache_read);
                    existing.cache_creation = existing.cache_creation.max(cache_creation);
                    if existing.reasoning.is_empty() && !reasoning.is_empty() {
                        existing.reasoning = reasoning;
                    }
                } else {
                    key_pos.insert(dedup_key.clone(), turns.len());
                    turns.push(CollapsedTurn {
                        dedup_key,
                        response_id,
                        step_index,
                        model: model.to_string(),
                        reasoning,
                        ts,
                        uncached_input,
                        output,
                        cache_read,
                        cache_creation,
                    });
                }
            }
            _ => {}
        }
    }

    let final_title = if !title.is_empty() {
        title
    } else {
        first_user_title
    };
    let file_stem_id = file_stem(file_path);
    let kind_slug = if root.kind.trim().is_empty() {
        "cli"
    } else {
        root.kind.trim()
    };

    let mut new_last = last_done;
    let mut items = Vec::new();
    for turn in turns {
        if !force_rescan && last_done >= 0 && turn.step_index <= last_done {
            continue;
        }
        if turn.step_index > new_last {
            new_last = turn.step_index;
        }
        let prompt_tokens = turn
            .uncached_input
            .saturating_add(turn.cache_read)
            .saturating_add(turn.cache_creation);
        let provider = infer_provider(&turn.model);
        let source_key = format!(
            "claude-code:{}:{}:{}",
            kind_slug, file_stem_id, turn.dedup_key
        );

        items.push(ScanRecord {
            source_key,
            request_id: String::new(),
            provider: provider.to_string(),
            client: "Claude Code".to_string(),
            root_kind: root.kind.clone(),
            account_id: format!("local-direct:{provider}:{kind_slug}"),
            account_name: fallback_label(kind_slug).to_string(),
            account_email_hint: None,
            model: turn.model.clone(),
            client_model: turn.model,
            reasoning: turn.reasoning,
            protocol: "anthropic".to_string(),
            ts: turn.ts,
            duration_ms: 0,
            first_response_ms: None,
            prompt_tokens,
            completion_tokens: turn.output,
            cache_read_tokens: turn.cache_read,
            cache_creation_tokens: turn.cache_creation,
            conversation_id: session_id.clone(),
            conversation_title: final_title.clone(),
            workspace_uri: cwd.clone(),
            db_path: String::new(),
            transcript_path: file_path.to_string(),
            step_index: turn.step_index,
            response_id: turn.response_id,
        });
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

    for root in input.roots.into_iter().filter(|r| r.exists) {
        let scan_dir = {
            let projects = join_path(&root.path, "projects");
            if fs::stat(&projects).ok().is_some_and(|s| s.exists && s.is_dir) {
                projects
            } else {
                root.path.clone()
            }
        };
        let Ok(mut entries) = fs::list_dir(&scan_dir, true, Some("jsonl")) else {
            continue;
        };
        entries.sort_by(|a, b| a.path.cmp(&b.path));
        for entry in entries {
            if !entry.is_file {
                continue;
            }
            if file_name(&entry.path).eq_ignore_ascii_case("history.jsonl") {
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
                scan_jsonl_file(&root, &entry.path, prev, input.force_rescan, now_ms);
            output.items.append(&mut items);
            if let Some(u) = upd {
                parsed_files += 1;
                output.file_updates.push(u);
            }
        }
    }
    output
}
