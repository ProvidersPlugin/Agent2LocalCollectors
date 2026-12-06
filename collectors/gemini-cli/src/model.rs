//! Gemini CLI 会话数据模型与字段提取逻辑。
//!
//! ── Token 统计口径（对齐主程序 Gemini 协议与 `local_direct` 入库约定）────────
//! - `tokens.input`（`promptTokenCount`）已包含 `tokens.cached`（`cachedContentTokenCount`）；
//! - `tokens.tool`（`toolUsePromptTokenCount`）作为额外工具提示词计入总输入；
//! - `prompt_tokens = max(input, cached) + tool`，`cache_read_tokens = min(cached, prompt_tokens)`；
//! - `completion_tokens = output + thoughts`（Gemini 思考 Token 计入输出消耗）；
//! - 若 `output + thoughts == 0` 且 `total > prompt_tokens`，用 `total - prompt_tokens` 反推。

use agent2api_collector_sdk::parse_rfc3339_ms;
use serde_json::{Map, Value};

const MAX_TOOL_RESULT_CHARS: usize = 16 * 1024;
const MAX_TITLE_CHARS: usize = 80;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MessageRole {
    User,
    Gemini,
    #[default]
    Other,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TokenCounts {
    pub input: i64,
    pub cached: i64,
    pub tool: i64,
    pub output: i64,
    pub thoughts: i64,
    pub total: i64,
}

impl TokenCounts {
    pub fn is_zero(&self) -> bool {
        self.input == 0
            && self.cached == 0
            && self.tool == 0
            && self.output == 0
            && self.thoughts == 0
            && self.total == 0
    }

    pub fn merge(&mut self, next: &TokenCounts) {
        self.input = self.input.max(next.input);
        self.cached = self.cached.max(next.cached);
        self.tool = self.tool.max(next.tool);
        self.output = self.output.max(next.output);
        self.thoughts = self.thoughts.max(next.thoughts);
        self.total = self.total.max(next.total);
    }

    /// 转换为网关统一口径：`(prompt_tokens, completion_tokens, cache_read_tokens)`。
    pub fn to_gateway_usage(&self) -> (i64, i64, i64) {
        let raw_input = self.input.max(0);
        let cached = self.cached.max(0);
        let tool = self.tool.max(0);
        let raw_output = self.output.max(0);
        let thoughts = self.thoughts.max(0);
        let total = self.total.max(0);

        let prompt_tokens = raw_input.max(cached).saturating_add(tool);
        let cache_read_tokens = cached.min(prompt_tokens);
        let mut completion_tokens = raw_output.saturating_add(thoughts);
        if completion_tokens == 0 && total > prompt_tokens {
            completion_tokens = total.saturating_sub(prompt_tokens);
        }
        (prompt_tokens, completion_tokens, cache_read_tokens)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ParsedToolCall {
    pub id: String,
    pub name: String,
    pub args: String,
    pub result: String,
}

#[derive(Clone, Debug, Default)]
pub struct ParsedMessage {
    pub id: String,
    pub role: MessageRole,
    pub timestamp_ms: Option<i64>,
    pub duration_ms: i64,
    pub model: String,
    pub reasoning: String,
    pub content: String,
    pub thoughts: Vec<String>,
    pub tool_calls: Vec<ParsedToolCall>,
    pub tokens: Option<TokenCounts>,
}

#[derive(Clone, Debug, Default)]
pub struct ParsedSession {
    pub session_id: String,
    pub project_hash: String,
    pub start_time_ms: Option<i64>,
    pub last_updated_ms: Option<i64>,
    pub summary: String,
    pub default_model: String,
    pub workspace: String,
    pub messages: Vec<ParsedMessage>,
}

impl ParsedSession {
    pub fn conversation_title(&self) -> String {
        let cleaned_summary = normalize_single_line(&self.summary, MAX_TITLE_CHARS);
        if !cleaned_summary.is_empty() {
            return cleaned_summary;
        }
        for msg in &self.messages {
            if msg.role == MessageRole::User {
                let candidate = normalize_single_line(&msg.content, MAX_TITLE_CHARS);
                if !candidate.is_empty() && !candidate.starts_with("<system-reminder>") {
                    return candidate;
                }
            }
        }
        String::new()
    }
}

fn normalize_single_line(raw: &str, max_chars: usize) -> String {
    let mut out = String::new();
    let mut prev_space = false;
    let mut count = 0usize;
    for ch in raw.trim().chars() {
        if count >= max_chars {
            break;
        }
        if ch.is_whitespace() {
            if !prev_space && !out.is_empty() {
                out.push(' ');
                count += 1;
                prev_space = true;
            }
        } else {
            out.push(ch);
            count += 1;
            prev_space = false;
        }
    }
    out.trim().to_string()
}

fn truncate_chars(raw: &str, max_chars: usize) -> String {
    let mut iter = raw.chars();
    let prefix: String = iter.by_ref().take(max_chars).collect();
    if iter.next().is_some() {
        format!("{prefix}\n...(已截断)")
    } else {
        prefix
    }
}

pub(crate) fn first_str<'a>(obj: &'a Map<String, Value>, keys: &[&str]) -> Option<&'a str> {
    for key in keys {
        if let Some(s) = obj
            .get(*key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(s);
        }
    }
    None
}

fn value_as_nonneg_i64(val: &Value) -> Option<i64> {
    if let Some(i) = val.as_i64() {
        return Some(i.max(0));
    }
    if let Some(u) = val.as_u64() {
        return Some(i64::try_from(u).unwrap_or(i64::MAX));
    }
    if let Some(f) = val.as_f64() {
        if f.is_finite() && f >= 0.0 {
            return Some(f as i64);
        }
    }
    if let Some(s) = val.as_str() {
        if let Ok(i) = s.trim().parse::<i64>() {
            return Some(i.max(0));
        }
    }
    None
}

fn first_i64(obj: &Map<String, Value>, keys: &[&str]) -> Option<i64> {
    for key in keys {
        if let Some(v) = obj.get(*key).and_then(value_as_nonneg_i64) {
            return Some(v);
        }
    }
    None
}

pub(crate) fn parse_timestamp_ms(val: Option<&Value>) -> Option<i64> {
    let v = val?;
    if let Some(s) = v.as_str() {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            return None;
        }
        if let Some(ms) = parse_rfc3339_ms(trimmed) {
            return Some(ms);
        }
        if let Ok(num) = trimmed.parse::<i64>() {
            return normalize_epoch_ms(num);
        }
        return None;
    }
    if let Some(i) = v.as_i64() {
        return normalize_epoch_ms(i);
    }
    if let Some(f) = v.as_f64() {
        if f.is_finite() && f > 0.0 {
            return normalize_epoch_ms(f as i64);
        }
    }
    None
}

fn normalize_epoch_ms(raw: i64) -> Option<i64> {
    if raw >= 1_000_000_000_000 {
        Some(raw)
    } else if raw >= 1_000_000_000 {
        Some(raw.saturating_mul(1000))
    } else {
        None
    }
}

fn canonical_reasoning(raw: &str) -> Option<&'static str> {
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

pub(crate) fn parse_tokens_value(val: &Value) -> Option<TokenCounts> {
    let obj = val.as_object()?;
    let input = first_i64(
        obj,
        &["input", "promptTokenCount", "prompt_tokens", "input_tokens", "inputTokens"],
    );
    let cached = first_i64(
        obj,
        &[
            "cached",
            "cachedContentTokenCount",
            "cached_tokens",
            "cache_read_tokens",
            "cacheReadTokens",
        ],
    );
    let tool = first_i64(obj, &["tool", "toolUsePromptTokenCount", "tool_tokens"]);
    let output = first_i64(
        obj,
        &[
            "output",
            "candidatesTokenCount",
            "completion_tokens",
            "output_tokens",
            "outputTokens",
        ],
    );
    let thoughts = first_i64(
        obj,
        &["thoughts", "thoughtsTokenCount", "reasoning_tokens", "reasoningTokens"],
    );
    let total = first_i64(obj, &["total", "totalTokenCount", "total_tokens", "totalTokens"]);

    if input.is_none()
        && cached.is_none()
        && tool.is_none()
        && output.is_none()
        && thoughts.is_none()
        && total.is_none()
    {
        return None;
    }

    let counts = TokenCounts {
        input: input.unwrap_or(0),
        cached: cached.unwrap_or(0),
        tool: tool.unwrap_or(0),
        output: output.unwrap_or(0),
        thoughts: thoughts.unwrap_or(0),
        total: total.unwrap_or(0),
    };
    if counts.is_zero() {
        None
    } else {
        Some(counts)
    }
}

fn extract_tokens_from_obj(obj: &Map<String, Value>) -> Option<TokenCounts> {
    for key in ["tokens", "usageMetadata", "usage_metadata", "usage"] {
        if let Some(sub) = obj.get(key) {
            if let Some(tc) = parse_tokens_value(sub) {
                return Some(tc);
            }
        }
    }
    None
}

fn extract_part_list_text(val: &Value) -> String {
    match val {
        Value::String(s) => s.clone(),
        Value::Array(arr) => {
            let mut parts = Vec::new();
            for item in arr {
                let piece = extract_part_list_text(item);
                if !piece.trim().is_empty() {
                    parts.push(piece);
                }
            }
            parts.join("\n")
        }
        Value::Object(obj) => {
            if let Some(text) = obj.get("text").and_then(Value::as_str) {
                return text.to_string();
            }
            if let Some(inline) = obj.get("inlineData").or_else(|| obj.get("inline_data")) {
                let mime = inline
                    .get("mimeType")
                    .or_else(|| inline.get("mime_type"))
                    .and_then(Value::as_str)
                    .unwrap_or("binary");
                return format!("[附件: {mime}]");
            }
            if let Some(file) = obj.get("fileData").or_else(|| obj.get("file_data")) {
                let label = file
                    .get("fileUri")
                    .or_else(|| file.get("file_uri"))
                    .or_else(|| file.get("mimeType"))
                    .and_then(Value::as_str)
                    .unwrap_or("file");
                return format!("[文件: {label}]");
            }
            if let Some(inner) = obj.get("content") {
                return extract_part_list_text(inner);
            }
            String::new()
        }
        _ => String::new(),
    }
}

fn extract_thoughts(val: &Value) -> Vec<String> {
    let mut out = Vec::new();
    match val {
        Value::String(s) => {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                out.push(trimmed.to_string());
            }
        }
        Value::Array(arr) => {
            for item in arr {
                if let Some(s) = item.as_str() {
                    let trimmed = s.trim();
                    if !trimmed.is_empty() {
                        out.push(trimmed.to_string());
                    }
                } else if let Some(obj) = item.as_object() {
                    let subject = first_str(obj, &["subject", "title"]).unwrap_or("");
                    let desc = first_str(obj, &["description", "text", "thinking", "content"])
                        .unwrap_or("");
                    match (subject.is_empty(), desc.is_empty()) {
                        (false, false) => out.push(format!("{subject}: {desc}")),
                        (false, true) => out.push(subject.to_string()),
                        (true, false) => out.push(desc.to_string()),
                        (true, true) => {}
                    }
                }
            }
        }
        _ => {}
    }
    out
}

fn extract_tool_result_text(call_obj: &Map<String, Value>) -> String {
    if let Some(display) = call_obj.get("resultDisplay") {
        let text = match display {
            Value::String(s) => s.clone(),
            Value::Object(dobj) => first_str(dobj, &["fileDiff", "output", "text", "message"])
                .map(ToString::to_string)
                .unwrap_or_else(|| display.to_string()),
            Value::Null => String::new(),
            other => other.to_string(),
        };
        if !text.trim().is_empty() {
            return truncate_chars(&text, MAX_TOOL_RESULT_CHARS);
        }
    }

    let Some(res) = call_obj.get("result") else {
        return String::new();
    };
    let raw = extract_result_value(res);
    if raw.trim().is_empty() {
        String::new()
    } else {
        truncate_chars(&raw, MAX_TOOL_RESULT_CHARS)
    }
}

fn extract_result_value(val: &Value) -> String {
    match val {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        Value::Array(arr) => {
            let mut parts = Vec::new();
            for item in arr {
                let s = extract_result_value(item);
                if !s.trim().is_empty() {
                    parts.push(s);
                }
            }
            parts.join("\n")
        }
        Value::Object(obj) => {
            if let Some(fr) = obj
                .get("functionResponse")
                .or_else(|| obj.get("function_response"))
                .and_then(Value::as_object)
            {
                if let Some(resp) = fr.get("response") {
                    if let Some(robj) = resp.as_object() {
                        if let Some(out) = first_str(robj, &["output", "result", "text", "error"]) {
                            return out.to_string();
                        }
                    }
                    return extract_result_value(resp);
                }
            }
            if let Some(t) = obj.get("text").and_then(Value::as_str) {
                return t.to_string();
            }
            if let Some(o) = obj.get("output").and_then(Value::as_str) {
                return o.to_string();
            }
            val.to_string()
        }
        other => other.to_string(),
    }
}

fn extract_tool_calls(val: &Value) -> Vec<ParsedToolCall> {
    let Some(arr) = val.as_array() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (idx, item) in arr.iter().enumerate() {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let id = first_str(obj, &["id", "callId", "call_id"])
            .map(ToString::to_string)
            .unwrap_or_else(|| format!("call_{}", idx + 1));
        let name = first_str(obj, &["name", "displayName", "toolName"])
            .unwrap_or("tool")
            .to_string();
        let args = match obj
            .get("args")
            .or_else(|| obj.get("arguments"))
            .or_else(|| obj.get("input"))
        {
            Some(Value::String(s)) => s.clone(),
            Some(other) if !other.is_null() => other.to_string(),
            _ => "{}".to_string(),
        };
        let result = extract_tool_result_text(obj);
        out.push(ParsedToolCall {
            id,
            name,
            args,
            result,
        });
    }
    out
}

fn classify_role(obj: &Map<String, Value>) -> MessageRole {
    let raw = first_str(obj, &["type", "role", "author"]).unwrap_or("");
    match raw.to_ascii_lowercase().as_str() {
        "user" | "human" => MessageRole::User,
        "gemini" | "model" | "assistant" => MessageRole::Gemini,
        _ => {
            if extract_tokens_from_obj(obj).is_some()
                || obj.get("thoughts").is_some()
                || obj.get("toolCalls").is_some()
            {
                MessageRole::Gemini
            } else {
                MessageRole::Other
            }
        }
    }
}

pub(crate) fn parse_message_object(obj: &Map<String, Value>) -> ParsedMessage {
    let id = first_str(obj, &["id", "messageId", "message_id"])
        .unwrap_or("")
        .to_string();
    let role = classify_role(obj);
    let timestamp_ms = parse_timestamp_ms(obj.get("timestamp").or_else(|| obj.get("ts")));
    let duration_ms = first_i64(obj, &["durationMs", "duration_ms"]).unwrap_or(0);
    let model = first_str(obj, &["model", "modelName", "model_name"])
        .unwrap_or("")
        .to_string();
    let reasoning = first_str(
        obj,
        &[
            "thinkingLevel",
            "thinking_level",
            "reasoningEffort",
            "reasoning_effort",
            "effort",
        ],
    )
    .and_then(canonical_reasoning)
    .unwrap_or("")
    .to_string();
    let content = obj
        .get("content")
        .or_else(|| obj.get("message"))
        .map(extract_part_list_text)
        .unwrap_or_default();
    let thoughts = obj
        .get("thoughts")
        .map(extract_thoughts)
        .unwrap_or_default();
    let tool_calls = obj
        .get("toolCalls")
        .or_else(|| obj.get("tool_calls"))
        .map(extract_tool_calls)
        .unwrap_or_default();
    let tokens = extract_tokens_from_obj(obj);

    ParsedMessage {
        id,
        role,
        timestamp_ms,
        duration_ms,
        model,
        reasoning,
        content,
        thoughts,
        tool_calls,
        tokens,
    }
}

pub(crate) fn merge_message(dst: &mut ParsedMessage, incoming: ParsedMessage) {
    if dst.role == MessageRole::Other && incoming.role != MessageRole::Other {
        dst.role = incoming.role;
    }
    if let Some(ts) = incoming.timestamp_ms {
        dst.timestamp_ms = Some(dst.timestamp_ms.map_or(ts, |old| old.max(ts)));
    }
    if incoming.duration_ms > dst.duration_ms {
        dst.duration_ms = incoming.duration_ms;
    }
    if !incoming.model.is_empty() {
        dst.model = incoming.model;
    }
    if !incoming.reasoning.is_empty() {
        dst.reasoning = incoming.reasoning;
    }
    if !incoming.content.trim().is_empty() && incoming.content.len() >= dst.content.len() {
        dst.content = incoming.content;
    }
    for t in incoming.thoughts {
        if !dst.thoughts.contains(&t) {
            dst.thoughts.push(t);
        }
    }
    for call in incoming.tool_calls {
        if let Some(existing) = dst.tool_calls.iter_mut().find(|c| c.id == call.id) {
            if !call.name.is_empty() && existing.name == "tool" {
                existing.name = call.name;
            }
            if call.args.len() > existing.args.len() {
                existing.args = call.args;
            }
            if !call.result.is_empty() {
                existing.result = call.result;
            }
        } else {
            dst.tool_calls.push(call);
        }
    }
    if let Some(next_tokens) = incoming.tokens {
        match dst.tokens.as_mut() {
            Some(existing) => existing.merge(&next_tokens),
            None => dst.tokens = Some(next_tokens),
        }
    }
}
