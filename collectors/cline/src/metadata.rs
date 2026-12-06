//! Cline 任务索引、模型时间轴、CLI 配置及协议/提供商规范化。

use std::collections::HashMap;

use agent2api_collector_sdk::parse_rfc3339_ms;
use serde_json::Value;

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

#[derive(Clone, Debug, Default)]
pub struct FallbackModelInfo {
    pub model_id: String,
    pub provider_id: String,
    pub api_protocol: String,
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

pub fn value_i64(obj: &Value, keys: &[&str]) -> i64 {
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

pub fn value_str<'a>(obj: &'a Value, keys: &[&str]) -> Option<&'a str> {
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
    let prefix = "Working directory:";
    for line in raw.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix(prefix) {
            let path = rest.trim();
            if !path.is_empty() && path.len() <= 512 {
                return path.to_string();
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
            &["cwdOnTaskInitialization", "workspace", "workspacePath", "cwd"],
        )
        .unwrap_or("")
        .to_string(),
        model_id: value_str(item, &["modelId", "model_id", "model"])
            .unwrap_or("")
            .to_string(),
        provider_id: value_str(item, &["apiProvider", "providerId", "model_provider_id"])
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
        fallback_model_id: value_str(&val, &["modelId", "model_id", "model"])
            .unwrap_or("")
            .to_string(),
        fallback_provider_id: value_str(
            &val,
            &["apiProvider", "providerId", "model_provider_id", "provider"],
        )
        .unwrap_or("")
        .to_string(),
        workspace: value_str(
            &val,
            &["workspacePath", "workspace", "cwdOnTaskInitialization", "cwd"],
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

/// 兼容 Cline CLI `providers.json` 与任务/全局 `settings.json` / `globalState.json`。
pub fn parse_fallback_model_json(text: &str) -> Option<FallbackModelInfo> {
    let val = serde_json::from_str::<Value>(text).ok()?;
    if let Some(providers) = val.get("providers").and_then(Value::as_object) {
        let active = value_str(&val, &["lastUsedProvider"]);
        let entry = active
            .and_then(|id| providers.get(id).map(|v| (id, v)))
            .or_else(|| providers.iter().next().map(|(k, v)| (k.as_str(), v)));
        if let Some((pid, item)) = entry {
            let settings = item.get("settings").unwrap_or(item);
            let model_id = value_str(settings, &["model", "modelId", "apiModelId"])
                .unwrap_or("")
                .to_string();
            let protocol = value_str(settings, &["protocol", "apiProtocol"])
                .unwrap_or("")
                .to_string();
            if !model_id.is_empty() || !pid.is_empty() {
                return Some(FallbackModelInfo {
                    model_id,
                    provider_id: pid.to_string(),
                    api_protocol: protocol,
                });
            }
        }
    }
    let model_id = value_str(
        &val,
        &[
            "actModeApiModelId",
            "planModeApiModelId",
            "apiModelId",
            "openRouterModelId",
            "openAiModelId",
            "modelId",
            "model",
        ],
    )
    .unwrap_or("")
    .to_string();
    let provider_id = value_str(
        &val,
        &["actModeApiProvider", "planModeApiProvider", "apiProvider", "providerId"],
    )
    .unwrap_or("")
    .to_string();
    let api_protocol = value_str(&val, &["apiProtocol", "protocol"])
        .unwrap_or("")
        .to_string();
    if model_id.is_empty() && provider_id.is_empty() {
        return None;
    }
    Some(FallbackModelInfo {
        model_id,
        provider_id,
        api_protocol,
    })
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
        "qwen" | "dashscope" => return "qwen".to_string(),
        "moonshot" | "kimi" => return "moonshot".to_string(),
        "zhipu" | "glm" | "zai" => return "zhipu".to_string(),
        "cline" => return "cline".to_string(),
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
        "cline".to_string()
    }
}
