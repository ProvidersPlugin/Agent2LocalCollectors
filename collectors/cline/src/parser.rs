//! Cline `ui_messages.json` 轮次解析与 Token 口径换算。

use serde_json::Value;

use crate::metadata::{
    clean_title, extract_task_tag_text, extract_workspace_from_request, infer_protocol,
    normalize_provider, parse_ts_ms, value_i64, value_str, FallbackModelInfo, TaskHistoryMeta,
    TaskMetadata,
};

const MAX_REASONABLE_DURATION_MS: i64 = 15 * 60 * 1000;

#[derive(Clone, Debug)]
pub struct ParsedTurn {
    pub step_index: i64,
    pub turn_ord: usize,
    pub ts: i64,
    pub duration_ms: i64,
    pub prompt_tokens: i64,
    pub completion_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_creation_tokens: i64,
    pub model: String,
    pub provider: String,
    pub protocol: String,
}

#[derive(Clone, Debug, Default)]
pub struct ParsedTaskUi {
    pub title: String,
    pub workspace: String,
    pub turns: Vec<ParsedTurn>,
}

/// 将 Cline `api_req_started` 统计映射为宿主统一口径：
/// `prompt_tokens` 为总输入（含 `cache_read` + `cache_creation`）。
pub fn compute_prompt_tokens(
    tokens_in: i64,
    cache_reads: i64,
    cache_writes: i64,
    protocol: &str,
) -> (i64, i64, i64) {
    let tin = tokens_in.max(0);
    let cread = cache_reads.max(0);
    let cwrite = cache_writes.max(0);

    let prompt_tokens = if protocol == "anthropic" {
        // Anthropic 原生口径下 tokensIn 为未缓存输入，需叠加缓存读写
        tin.saturating_add(cread).saturating_add(cwrite)
    } else if matches!(protocol, "chat_completions" | "responses" | "gemini") {
        // OpenAI / Gemini 上游 prompt_tokens 通常已含 cached_tokens，但部分兼容层做了扣减
        if cwrite == 0 && tin >= cread {
            tin
        } else {
            tin.saturating_add(cread).saturating_add(cwrite)
        }
    } else {
        tin.saturating_add(cread).saturating_add(cwrite)
    };

    let safe_read = cread.min(prompt_tokens);
    let safe_write = cwrite.min(prompt_tokens.saturating_sub(safe_read));
    (prompt_tokens, safe_read, safe_write)
}

fn parse_req_info_payload(msg: &Value) -> Option<Value> {
    let text = msg.get("text")?;
    if text.is_object() {
        return Some(text.clone());
    }
    let raw = text.as_str()?.trim();
    if raw.is_empty() || !raw.starts_with('{') {
        return None;
    }
    serde_json::from_str::<Value>(raw).ok()
}

pub fn parse_ui_messages(
    ui_text: &str,
    task_meta: &TaskMetadata,
    history_meta: Option<&TaskHistoryMeta>,
    fallback_model: Option<&FallbackModelInfo>,
    now_ms: i64,
) -> ParsedTaskUi {
    let mut out = ParsedTaskUi::default();
    let Ok(Value::Array(messages)) = serde_json::from_str::<Value>(ui_text) else {
        return out;
    };

    let mut title = history_meta
        .map(|h| h.title.clone())
        .filter(|s| !s.is_empty())
        .unwrap_or_default();
    let mut workspace = if !task_meta.workspace.is_empty() {
        task_meta.workspace.clone()
    } else {
        history_meta
            .map(|h| h.workspace.clone())
            .unwrap_or_default()
    };

    let mut req_ord = 0usize;
    for (idx, msg) in messages.iter().enumerate() {
        let msg_type = msg.get("type").and_then(Value::as_str).unwrap_or("");
        let say = msg.get("say").and_then(Value::as_str).unwrap_or("");

        if msg_type == "say" && matches!(say, "task" | "user_feedback") && title.is_empty() {
            if let Some(t) = msg.get("text").and_then(Value::as_str) {
                let cleaned = clean_title(t);
                if !cleaned.is_empty() {
                    title = cleaned;
                }
            }
            continue;
        }

        if msg_type != "say" || say != "api_req_started" {
            continue;
        }
        req_ord += 1;

        let Some(info) = parse_req_info_payload(msg) else {
            continue;
        };

        if let Some(req_str) = info.get("request").and_then(Value::as_str) {
            if workspace.is_empty() {
                workspace = extract_workspace_from_request(req_str);
            }
            if title.is_empty() {
                title = extract_task_tag_text(req_str);
            }
        }

        let tokens_in = value_i64(&info, &["tokensIn", "tokens_in", "inputTokens"]);
        let tokens_out = value_i64(&info, &["tokensOut", "tokens_out", "outputTokens"]);
        let cache_writes = value_i64(
            &info,
            &[
                "cacheWrites",
                "cache_writes",
                "cacheWriteTokens",
                "cacheCreationInputTokens",
            ],
        );
        let cache_reads = value_i64(
            &info,
            &[
                "cacheReads",
                "cache_reads",
                "cacheReadTokens",
                "cacheReadInputTokens",
            ],
        );

        // 进行中占位（尚未写入真实 token）或 0-token 失败请求不入账，也不推进水位
        if tokens_in == 0 && tokens_out == 0 && cache_writes == 0 && cache_reads == 0 {
            continue;
        }

        let ts = parse_ts_ms(msg.get("ts")).unwrap_or(now_ms);
        let duration_ms = find_turn_duration_ms(&messages, idx, ts);

        let (meta_model, meta_provider) = task_meta.resolve_at(ts);
        let msg_model_info = msg.get("modelInfo");

        let raw_model = msg_model_info
            .and_then(|mi| value_str(mi, &["modelId", "model_id", "id", "model"]))
            .or_else(|| value_str(&info, &["modelId", "model_id", "model"]))
            .or_else(|| value_str(msg, &["modelId", "model_id"]))
            .or(meta_model)
            .or_else(|| history_meta.map(|h| h.model_id.as_str()).filter(|s| !s.is_empty()))
            .or_else(|| {
                fallback_model
                    .map(|f| f.model_id.as_str())
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or("cline");

        let raw_provider = msg_model_info
            .and_then(|mi| value_str(mi, &["providerId", "provider_id", "apiProvider", "provider"]))
            .or_else(|| {
                value_str(
                    &info,
                    &["inferenceProvider", "providerId", "apiProvider", "provider"],
                )
            })
            .or_else(|| value_str(msg, &["providerId", "apiProvider"]))
            .or(meta_provider)
            .or_else(|| {
                history_meta
                    .map(|h| h.provider_id.as_str())
                    .filter(|s| !s.is_empty())
            })
            .or_else(|| {
                fallback_model
                    .map(|f| f.provider_id.as_str())
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or("");

        let raw_proto = value_str(&info, &["apiProtocol", "api_protocol"])
            .or_else(|| {
                history_meta
                    .map(|h| h.api_protocol.as_str())
                    .filter(|s| !s.is_empty())
            })
            .or_else(|| {
                fallback_model
                    .map(|f| f.api_protocol.as_str())
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or("");

        let provider = normalize_provider(raw_provider, raw_model);
        let protocol = infer_protocol(raw_proto, &provider, raw_model).to_string();
        let (prompt_tokens, cache_read_tokens, cache_creation_tokens) =
            compute_prompt_tokens(tokens_in, cache_reads, cache_writes, &protocol);

        out.turns.push(ParsedTurn {
            step_index: (idx + 1) as i64,
            turn_ord: req_ord,
            ts,
            duration_ms,
            prompt_tokens,
            completion_tokens: tokens_out,
            cache_read_tokens,
            cache_creation_tokens,
            model: raw_model.to_string(),
            provider,
            protocol,
        });
    }

    out.title = title;
    out.workspace = workspace;
    out
}

fn find_turn_duration_ms(messages: &[Value], start_idx: usize, start_ts: i64) -> i64 {
    for next in messages.iter().skip(start_idx + 1) {
        let mtype = next.get("type").and_then(Value::as_str).unwrap_or("");
        let say = next.get("say").and_then(Value::as_str).unwrap_or("");
        if mtype == "say" && say == "api_req_started" {
            break;
        }
        if mtype == "say" && say == "api_req_finished" {
            if let Some(end_ts) = parse_ts_ms(next.get("ts")) {
                let diff = end_ts.saturating_sub(start_ts);
                if diff > 0 && diff <= MAX_REASONABLE_DURATION_MS {
                    return diff;
                }
            }
            break;
        }
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metadata::{
        parse_fallback_model_json, parse_task_history_json, parse_task_metadata_json,
    };

    #[test]
    fn parses_real_cline_ui_messages_with_model_switch_and_cache() {
        let task_meta_json = r#"{
            "files_in_context": [{"path": "src/auth.rs", "record_state": "active"}],
            "model_usage": [
                {
                    "ts": 1740000001000,
                    "model_id": "claude-sonnet-4-5-20250929",
                    "model_provider_id": "anthropic",
                    "mode": "plan"
                },
                {
                    "ts": 1740000015000,
                    "model_id": "gpt-4.1",
                    "model_provider_id": "openai-native",
                    "mode": "act"
                }
            ]
        }"#;
        let history_json = r#"[
            {
                "id": "1740000000000",
                "ts": 1740000000000,
                "task": "Fix JWT validation bug",
                "cwdOnTaskInitialization": "/workspace/my-app"
            }
        ]"#;
        let ui_json = r#"[
            {
                "ts": 1740000000500,
                "type": "say",
                "say": "task",
                "text": "<task>Fix JWT validation bug</task>"
            },
            {
                "ts": 1740000002000,
                "type": "say",
                "say": "api_req_started",
                "text": "{\"request\":\"<task>Fix JWT</task>\",\"tokensIn\":1200,\"tokensOut\":350,\"cacheWrites\":4000,\"cacheReads\":8000,\"cost\":0.018,\"apiProtocol\":\"anthropic\"}"
            },
            {
                "ts": 1740000005200,
                "type": "say",
                "say": "api_req_finished",
                "text": ""
            },
            {
                "ts": 1740000020000,
                "type": "say",
                "say": "api_req_started",
                "text": "{\"request\":\"apply patch\",\"tokensIn\":15000,\"tokensOut\":600,\"cacheWrites\":0,\"cacheReads\":10000,\"cost\":0.01,\"apiProtocol\":\"openai\"}"
            },
            {
                "ts": 1740000030000,
                "type": "say",
                "say": "api_req_started",
                "text": "{\"request\":\"streaming in progress...\"}"
            }
        ]"#;

        let task_meta = parse_task_metadata_json(task_meta_json);
        let history_map = parse_task_history_json(history_json);
        let parsed = parse_ui_messages(
            ui_json,
            &task_meta,
            history_map.get("1740000000000"),
            None,
            1740000099000,
        );

        assert_eq!(parsed.title, "Fix JWT validation bug");
        assert_eq!(parsed.workspace, "/workspace/my-app");
        assert_eq!(parsed.turns.len(), 2);

        let t1 = &parsed.turns[0];
        assert_eq!(t1.step_index, 2);
        assert_eq!(t1.turn_ord, 1);
        assert_eq!(t1.model, "claude-sonnet-4-5-20250929");
        assert_eq!(t1.provider, "anthropic");
        assert_eq!(t1.protocol, "anthropic");
        assert_eq!(t1.prompt_tokens, 13200);
        assert_eq!(t1.completion_tokens, 350);
        assert_eq!(t1.cache_read_tokens, 8000);
        assert_eq!(t1.cache_creation_tokens, 4000);
        assert_eq!(t1.duration_ms, 3200);

        let t2 = &parsed.turns[1];
        assert_eq!(t2.step_index, 4);
        assert_eq!(t2.turn_ord, 2);
        assert_eq!(t2.model, "gpt-4.1");
        assert_eq!(t2.provider, "openai");
        assert_eq!(t2.protocol, "chat_completions");
        assert_eq!(t2.prompt_tokens, 15000);
        assert_eq!(t2.completion_tokens, 600);
        assert_eq!(t2.cache_read_tokens, 10000);
        assert_eq!(t2.cache_creation_tokens, 0);
    }

    #[test]
    fn prefers_message_model_info_and_extracts_workspace_from_env_details() {
        let ui_json = r#"[
            {
                "ts": 1750000001000,
                "type": "say",
                "say": "api_req_started",
                "modelInfo": {
                    "modelId": "anthropic/claude-opus-4-6",
                    "providerId": "openrouter",
                    "mode": "act"
                },
                "text": "{\"request\":\"<task>Refactor router</task>\\n<environment_details>\\n# Current Working Directory (D:/Code/Demo)\\n</environment_details>\",\"tokensIn\":500,\"tokensOut\":200,\"cacheWrites\":0,\"cacheReads\":2500,\"apiProtocol\":\"anthropic\"}"
            }
        ]"#;
        let parsed = parse_ui_messages(ui_json, &TaskMetadata::default(), None, None, 0);
        assert_eq!(parsed.title, "Refactor router");
        assert_eq!(parsed.workspace, "D:/Code/Demo");
        assert_eq!(parsed.turns.len(), 1);
        assert_eq!(parsed.turns[0].model, "anthropic/claude-opus-4-6");
        assert_eq!(parsed.turns[0].provider, "openrouter");
        assert_eq!(parsed.turns[0].prompt_tokens, 3000);
        assert_eq!(parsed.turns[0].cache_read_tokens, 2500);
    }

    #[test]
    fn parses_cline_cli_providers_fallback() {
        let providers_json = r#"{
            "version": 1,
            "lastUsedProvider": "openai-compatible",
            "providers": {
                "openai-compatible": {
                    "settings": {
                        "model": "deepseek-chat",
                        "protocol": "openai-chat"
                    }
                }
            }
        }"#;
        let fb = parse_fallback_model_json(providers_json).expect("fallback parsed");
        assert_eq!(fb.model_id, "deepseek-chat");
        assert_eq!(fb.provider_id, "openai-compatible");
        assert_eq!(fb.api_protocol, "openai-chat");
        assert_eq!(normalize_provider(&fb.provider_id, &fb.model_id), "deepseek");
    }
}
