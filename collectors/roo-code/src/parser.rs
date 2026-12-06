//! Roo Code 本地任务元数据与 `ui_messages.json` 纯解析逻辑。

use std::collections::HashMap;

use agent2api_collector_sdk::parse_rfc3339_ms;
use serde_json::Value;

const MAX_REASONABLE_DURATION_MS: i64 = 15 * 60 * 1000;

#[derive(Clone, Debug, Default)]
pub struct TaskHistoryMeta {
    pub title: String,
    pub workspace: String,
    pub model_id: String,
    pub provider_id: String,
    pub api_protocol: String,
}

#[derive(Clone, Debug)]
pub struct ModelUsagePoint {
    pub ts: i64,
    pub model_id: String,
    pub provider_id: String,
}

#[derive(Clone, Debug, Default)]
pub struct TaskMetadata {
    pub model_usage: Vec<ModelUsagePoint>,
    pub fallback_model_id: String,
    pub fallback_provider_id: String,
    pub fallback_protocol: String,
    pub workspace: String,
}

impl TaskMetadata {
    /// 查找时间戳 `turn_ts` 发生时最近一次生效的模型与提供商记录。
    pub fn resolve_at(&self, turn_ts: i64) -> (Option<&str>, Option<&str>) {
        if !self.model_usage.is_empty() {
            let matched = self
                .model_usage
                .iter()
                .rev()
                .find(|entry| entry.ts > 0 && entry.ts <= turn_ts)
                .or_else(|| self.model_usage.first());
            if let Some(point) = matched {
                let model = (!point.model_id.is_empty()).then_some(point.model_id.as_str());
                let provider =
                    (!point.provider_id.is_empty()).then_some(point.provider_id.as_str());
                if model.is_some() || provider.is_some() {
                    return (model, provider);
                }
            }
        }
        let model = (!self.fallback_model_id.is_empty()).then_some(self.fallback_model_id.as_str());
        let provider =
            (!self.fallback_provider_id.is_empty()).then_some(self.fallback_provider_id.as_str());
        (model, provider)
    }
}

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

pub fn parse_ts_ms(val: Option<&Value>) -> Option<i64> {
    let v = val?;
    if let Some(n) = v.as_i64() {
        return normalize_epoch_ms(n);
    }
    if let Some(f) = v.as_f64() {
        if f.is_finite() && f > 0.0 {
            return normalize_epoch_ms(f as i64);
        }
    }
    if let Some(s) = v.as_str() {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            return None;
        }
        if let Ok(n) = trimmed.parse::<i64>() {
            return normalize_epoch_ms(n);
        }
        return parse_rfc3339_ms(trimmed);
    }
    None
}

fn normalize_epoch_ms(raw: i64) -> Option<i64> {
    if raw <= 0 {
        return None;
    }
    if raw < 10_000_000_000 {
        Some(raw.saturating_mul(1000))
    } else {
        Some(raw)
    }
}

fn value_i64(obj: &Value, keys: &[&str]) -> i64 {
    for key in keys {
        if let Some(v) = obj.get(*key) {
            if let Some(n) = v.as_i64() {
                return n.max(0);
            }
            if let Some(f) = v.as_f64() {
                if f.is_finite() && f > 0.0 {
                    return (f.round() as i64).max(0);
                }
            }
            if let Some(s) = v.as_str() {
                if let Ok(n) = s.trim().parse::<i64>() {
                    return n.max(0);
                }
            }
        }
    }
    0
}

fn value_str<'a>(obj: &'a Value, keys: &[&str]) -> Option<&'a str> {
    for key in keys {
        if let Some(s) = obj.get(*key).and_then(Value::as_str) {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                return Some(trimmed);
            }
        }
    }
    None
}

pub fn clean_title(raw: &str) -> String {
    let mut text = raw.trim().to_string();
    for tag in [
        "<task>",
        "</task>",
        "<user_message>",
        "</user_message>",
        "<feedback>",
        "</feedback>",
    ] {
        text = text.replace(tag, " ");
    }
    if let Some(pos) = text.find("<environment_details>") {
        text.truncate(pos);
    }
    let collapsed: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    collapsed.chars().take(80).collect()
}

pub fn extract_task_tag_text(raw: &str) -> String {
    for (open, close) in [
        ("<task>", "</task>"),
        ("<user_message>", "</user_message>"),
    ] {
        if let Some(start) = raw.find(open) {
            let rest = &raw[start + open.len()..];
            let slice = match rest.find(close) {
                Some(end) => &rest[..end],
                None => rest,
            };
            let cleaned = clean_title(slice);
            if !cleaned.is_empty() {
                return cleaned;
            }
        }
    }
    String::new()
}

pub fn extract_workspace_from_request(raw: &str) -> String {
    let marker = "Current Working Directory (";
    if let Some(start) = raw.find(marker) {
        let rest = &raw[start + marker.len()..];
        if let Some(end) = rest.find(')') {
            let path = rest[..end].trim();
            if !path.is_empty() && path.len() <= 512 && !path.contains('\n') {
                return path.to_string();
            }
        }
    }
    for prefix in ["Working directory:", "Workspace Directory:"] {
        for line in raw.lines() {
            let trimmed = line.trim();
            if let Some(rest) = trimmed.strip_prefix(prefix) {
                let path = rest.trim();
                if !path.is_empty() && path.len() <= 512 {
                    return path.to_string();
                }
            }
        }
    }
    String::new()
}

pub fn parse_task_history_json(text: &str) -> HashMap<String, TaskHistoryMeta> {
    let mut map = HashMap::new();
    let Ok(root) = serde_json::from_str::<Value>(text) else {
        return map;
    };
    let arr = root
        .as_array()
        .or_else(|| root.get("taskHistory").and_then(Value::as_array));
    let Some(items) = arr else {
        return map;
    };
    for item in items {
        let Some(id) = value_str(item, &["id", "taskId"]) else {
            continue;
        };
        map.insert(id.to_string(), parse_history_item_value(item));
    }
    map
}

pub fn parse_history_item_json(text: &str) -> Option<TaskHistoryMeta> {
    let val = serde_json::from_str::<Value>(text).ok()?;
    Some(parse_history_item_value(&val))
}

fn parse_history_item_value(item: &Value) -> TaskHistoryMeta {
    TaskHistoryMeta {
        title: value_str(item, &["task", "title"])
            .map(clean_title)
            .unwrap_or_default(),
        workspace: value_str(
            item,
            &["workspace", "cwdOnTaskInitialization", "workspacePath", "cwd"],
        )
        .unwrap_or("")
        .to_string(),
        model_id: value_str(item, &["modelId", "model_id", "model", "apiModelId"])
            .unwrap_or("")
            .to_string(),
        provider_id: value_str(
            item,
            &["apiProvider", "providerId", "model_provider_id", "provider"],
        )
        .unwrap_or("")
        .to_string(),
        api_protocol: value_str(item, &["apiProtocol", "api_protocol"])
            .unwrap_or("")
            .to_string(),
    }
}

pub fn parse_task_metadata_json(text: &str) -> TaskMetadata {
    let Ok(val) = serde_json::from_str::<Value>(text) else {
        return TaskMetadata::default();
    };
    let mut meta = TaskMetadata {
        fallback_model_id: value_str(&val, &["modelId", "model_id", "apiModelId", "model"])
            .unwrap_or("")
            .to_string(),
        fallback_provider_id: value_str(
            &val,
            &["apiProvider", "providerId", "model_provider_id", "provider"],
        )
        .unwrap_or("")
        .to_string(),
        fallback_protocol: value_str(&val, &["apiProtocol", "api_protocol"])
            .unwrap_or("")
            .to_string(),
        workspace: value_str(
            &val,
            &["workspace", "workspacePath", "cwdOnTaskInitialization", "cwd"],
        )
        .unwrap_or("")
        .to_string(),
        model_usage: Vec::new(),
    };
    if let Some(arr) = val.get("model_usage").and_then(Value::as_array) {
        for item in arr {
            let model_id = value_str(item, &["model_id", "modelId", "model"])
                .unwrap_or("")
                .to_string();
            let provider_id = value_str(
                item,
                &["model_provider_id", "providerId", "apiProvider", "provider"],
            )
            .unwrap_or("")
            .to_string();
            if model_id.is_empty() && provider_id.is_empty() {
                continue;
            }
            let ts = parse_ts_ms(item.get("ts")).unwrap_or(0);
            meta.model_usage.push(ModelUsagePoint {
                ts,
                model_id,
                provider_id,
            });
        }
        meta.model_usage.sort_by_key(|p| p.ts);
    }
    meta
}

pub fn normalize_explicit_protocol(raw: &str) -> Option<&'static str> {
    let lower = raw.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return None;
    }
    match lower.as_str() {
        "anthropic" | "messages" | "anthropic_messages" | "claude" | "bedrock" => Some("anthropic"),
        "responses" | "openai-responses" | "openai_responses" => Some("responses"),
        "openai" | "openai-chat" | "openai_chat" | "chat" | "chat_completions"
        | "openai-compatible" | "openai-native" => Some("chat_completions"),
        "gemini" | "google" | "google-genai" => Some("gemini"),
        _ => {
            if lower.contains("anthropic") {
                Some("anthropic")
            } else if lower.contains("responses") {
                Some("responses")
            } else if lower.contains("gemini") {
                Some("gemini")
            } else if lower.contains("openai") || lower.contains("chat") {
                Some("chat_completions")
            } else {
                None
            }
        }
    }
}

pub fn infer_protocol(explicit_proto: &str, provider: &str, model: &str) -> &'static str {
    if let Some(p) = normalize_explicit_protocol(explicit_proto) {
        return p;
    }
    let prov = provider.trim().to_ascii_lowercase();
    let m = model.trim().to_ascii_lowercase();
    if prov == "anthropic" || prov == "claude-code" || m.contains("claude") {
        return "anthropic";
    }
    if prov == "gemini" || prov == "google" || m.contains("gemini") {
        return "gemini";
    }
    if (prov == "openai" || prov == "openai-native") && m.contains("codex") {
        return "responses";
    }
    "chat_completions"
}

pub fn normalize_provider(raw_provider: &str, model: &str) -> String {
    let prov = raw_provider.trim().to_ascii_lowercase();
    match prov.as_str() {
        "anthropic" | "claude-code" => return "anthropic".to_string(),
        "openai" | "openai-native" => return "openai".to_string(),
        "gemini" | "google" | "google-genai" => return "gemini".to_string(),
        "openrouter" => return "openrouter".to_string(),
        "deepseek" => return "deepseek".to_string(),
        "bedrock" | "aws-bedrock" => return "bedrock".to_string(),
        "vertex" | "google-vertex" => return "vertex".to_string(),
        "ollama" => return "ollama".to_string(),
        "lmstudio" => return "lmstudio".to_string(),
        "litellm" => return "litellm".to_string(),
        "xai" => return "xai".to_string(),
        "mistral" => return "mistral".to_string(),
        "groq" => return "groq".to_string(),
        "glama" => return "glama".to_string(),
        "requesty" => return "requesty".to_string(),
        "unbound" => return "unbound".to_string(),
        "roo" | "roo-code" => return "roo-code".to_string(),
        "qwen" | "dashscope" => return "qwen".to_string(),
        "moonshot" | "kimi" => return "moonshot".to_string(),
        "zhipu" | "glm" | "zai" => return "zhipu".to_string(),
        _ => {}
    }

    let m = model.trim().to_ascii_lowercase();
    if let Some((prefix, _)) = m.split_once('/') {
        match prefix {
            "anthropic" => return "anthropic".to_string(),
            "openai" => return "openai".to_string(),
            "google" => return "gemini".to_string(),
            "deepseek" => return "deepseek".to_string(),
            "qwen" => return "qwen".to_string(),
            "moonshotai" | "moonshot" => return "moonshot".to_string(),
            "z-ai" | "zhipu" => return "zhipu".to_string(),
            "x-ai" => return "xai".to_string(),
            "mistralai" => return "mistral".to_string(),
            _ => {}
        }
    }
    if m.starts_with("claude") || m.contains("anthropic") {
        "anthropic".to_string()
    } else if m.starts_with("gpt")
        || m.starts_with("o1")
        || m.starts_with("o3")
        || m.starts_with("o4")
        || m.contains("codex")
    {
        "openai".to_string()
    } else if m.starts_with("gemini") {
        "gemini".to_string()
    } else if m.starts_with("deepseek") {
        "deepseek".to_string()
    } else if m.starts_with("qwen") {
        "qwen".to_string()
    } else if m.starts_with("kimi") || m.starts_with("moonshot") {
        "moonshot".to_string()
    } else if m.starts_with("glm") {
        "zhipu".to_string()
    } else if !prov.is_empty() && prov != "openai-compatible" {
        prov
    } else {
        "roo-code".to_string()
    }
}

/// 将 Roo Code `api_req_started` 统计映射为宿主统一口径：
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
        tin.saturating_add(cread).saturating_add(cwrite)
    } else if matches!(protocol, "chat_completions" | "responses" | "gemini") {
        // Roo Code 的 OpenAI / DeepSeek / Gemini handler 通常直接将 prompt_tokens（已含 cached_tokens）写入 tokensIn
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
    let mut seen_any_api_req = false;

    for (idx, msg) in messages.iter().enumerate() {
        let msg_type = msg.get("type").and_then(Value::as_str).unwrap_or("");
        let say = msg.get("say").and_then(Value::as_str).unwrap_or("");

        // Roo Code 首条任务消息常为 say:"task" 或旧版 say:"text"（位于首个 api_req_started 之前）
        if msg_type == "say"
            && title.is_empty()
            && (matches!(say, "task" | "user_feedback") || (!seen_any_api_req && say == "text"))
        {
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
        seen_any_api_req = true;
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

        // 进行中占位（未回填真实 token）或 0-token 失败请求不入账，也不推进水位
        if tokens_in == 0 && tokens_out == 0 && cache_writes == 0 && cache_reads == 0 {
            continue;
        }

        let ts = parse_ts_ms(msg.get("ts")).unwrap_or(now_ms);
        let duration_ms = find_turn_duration_ms(&messages, idx, ts);

        let (meta_model, meta_provider) = task_meta.resolve_at(ts);
        let msg_model_info = msg.get("modelInfo").or_else(|| msg.get("metadata"));

        let raw_model = msg_model_info
            .and_then(|mi| value_str(mi, &["modelId", "model_id", "apiModelId", "id", "model"]))
            .or_else(|| value_str(&info, &["modelId", "model_id", "apiModelId", "model"]))
            .or_else(|| value_str(msg, &["modelId", "model_id"]))
            .or(meta_model)
            .or_else(|| history_meta.map(|h| h.model_id.as_str()).filter(|s| !s.is_empty()))
            .unwrap_or("roo-code");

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
            .unwrap_or("");

        let raw_proto = value_str(&info, &["apiProtocol", "api_protocol"])
            .or_else(|| {
                if task_meta.fallback_protocol.is_empty() {
                    None
                } else {
                    Some(task_meta.fallback_protocol.as_str())
                }
            })
            .or_else(|| {
                history_meta
                    .map(|h| h.api_protocol.as_str())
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

    #[test]
    fn parses_real_roo_code_ui_messages_and_history_item() {
        let history_item_json = r#"{
            "id": "0195a0b1-1234-7abc-8def-000000000001",
            "ts": 1765982690000,
            "task": "Add dark mode toggle to settings panel",
            "workspace": "/home/dev/web-app",
            "mode": "code",
            "apiProvider": "openai-native",
            "modelId": "gpt-4.1-mini"
        }"#;

        let ui_json = r#"[
            {
                "ts": 1765982691000,
                "type": "say",
                "say": "text",
                "text": "Add dark mode toggle to settings panel"
            },
            {
                "ts": 1765982692274,
                "type": "say",
                "say": "api_req_started",
                "text": "{\"apiProtocol\":\"openai\",\"tokensIn\":1233,\"tokensOut\":339,\"cacheWrites\":0,\"cacheReads\":800,\"cost\":0.0021}"
            },
            {
                "ts": 1765982694500,
                "type": "say",
                "say": "api_req_finished",
                "text": ""
            },
            {
                "ts": 1765982705000,
                "type": "say",
                "say": "api_req_started",
                "text": "{\"apiProtocol\":\"anthropic\",\"modelId\":\"claude-sonnet-4-5\",\"inferenceProvider\":\"anthropic\",\"tokensIn\":210,\"tokensOut\":420,\"cacheWrites\":1500,\"cacheReads\":6000,\"cost\":0.011}"
            },
            {
                "ts": 1765982715000,
                "type": "say",
                "say": "api_req_started",
                "text": "{\"apiProtocol\":\"anthropic\"}"
            }
        ]"#;

        let history_meta = parse_history_item_json(history_item_json).expect("history item");
        let parsed = parse_ui_messages(
            ui_json,
            &TaskMetadata::default(),
            Some(&history_meta),
            1765982799000,
        );

        assert_eq!(parsed.title, "Add dark mode toggle to settings panel");
        assert_eq!(parsed.workspace, "/home/dev/web-app");
        assert_eq!(parsed.turns.len(), 2);

        // 第 1 轮：OpenAI 协议，tokensIn 已包含 cacheReads，不重复叠加
        let t1 = &parsed.turns[0];
        assert_eq!(t1.step_index, 2);
        assert_eq!(t1.model, "gpt-4.1-mini");
        assert_eq!(t1.provider, "openai");
        assert_eq!(t1.protocol, "chat_completions");
        assert_eq!(t1.prompt_tokens, 1233);
        assert_eq!(t1.completion_tokens, 339);
        assert_eq!(t1.cache_read_tokens, 800);
        assert_eq!(t1.cache_creation_tokens, 0);
        assert_eq!(t1.duration_ms, 2226);

        // 第 2 轮：Anthropic 协议，总输入 = 210 + 6000 + 1500 = 7710
        let t2 = &parsed.turns[1];
        assert_eq!(t2.step_index, 4);
        assert_eq!(t2.model, "claude-sonnet-4-5");
        assert_eq!(t2.provider, "anthropic");
        assert_eq!(t2.protocol, "anthropic");
        assert_eq!(t2.prompt_tokens, 7710);
        assert_eq!(t2.completion_tokens, 420);
        assert_eq!(t2.cache_read_tokens, 6000);
        assert_eq!(t2.cache_creation_tokens, 1500);
    }

    #[test]
    fn falls_back_to_roo_code_when_model_absent_and_handles_deducted_openai_cache() {
        let ui_json = r#"[
            {
                "ts": 1766000001000,
                "type": "say",
                "say": "text",
                "text": "Quick test task"
            },
            {
                "ts": 1766000002000,
                "type": "say",
                "say": "api_req_started",
                "text": "{\"apiProtocol\":\"openai\",\"tokensIn\":300,\"tokensOut\":120,\"cacheWrites\":0,\"cacheReads\":2400}"
            }
        ]"#;
        let parsed = parse_ui_messages(ui_json, &TaskMetadata::default(), None, 0);
        assert_eq!(parsed.title, "Quick test task");
        assert_eq!(parsed.turns.len(), 1);
        assert_eq!(parsed.turns[0].model, "roo-code");
        assert_eq!(parsed.turns[0].provider, "roo-code");
        assert_eq!(parsed.turns[0].protocol, "chat_completions");
        // 当 tokensIn(300) < cacheReads(2400) 时说明上游已扣减缓存，自动补齐总输入 = 2700
        assert_eq!(parsed.turns[0].prompt_tokens, 2700);
        assert_eq!(parsed.turns[0].cache_read_tokens, 2400);
    }
}
