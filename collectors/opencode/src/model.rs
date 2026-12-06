//! OpenCode 消息与会话解析、Token 归一化与记录构建（纯函数，无宿主依赖，便于单测）。

use agent2api_collector_sdk::{
    parse_rfc3339_ms,
    types::{DiscoveredRoot, ScanRecord},
};
use serde_json::Value;

/// 未显式写入 `time.completed`/`finish`/`error` 且距今小于 2 分钟的助手消息视作流式生成中，
/// 避免在最终 Token 落盘前提前入库导致统计偏小或后续去重无法更新。
pub const IN_PROGRESS_WINDOW_MS: i64 = 120_000;
const MAX_REASONABLE_DURATION_MS: i64 = 24 * 60 * 60 * 1000;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SessionMeta {
    pub title: String,
    pub directory: String,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TokenBreakdown {
    pub prompt_tokens: i64,
    pub completion_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_creation_tokens: i64,
}

impl TokenBreakdown {
    pub fn is_empty(&self) -> bool {
        self.prompt_tokens == 0
            && self.completion_tokens == 0
            && self.cache_read_tokens == 0
            && self.cache_creation_tokens == 0
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedAssistantMessage {
    pub id: String,
    pub session_id: String,
    pub provider_id: String,
    pub model_raw: String,
    pub model_norm: String,
    pub protocol: String,
    pub reasoning: String,
    pub ts_ms: i64,
    pub duration_ms: i64,
    pub tokens: TokenBreakdown,
    pub cwd: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MessageParseOutcome {
    Ignore,
    InProgress,
    Ready(ParsedAssistantMessage),
}

pub fn json_i64(val: &Value) -> Option<i64> {
    val.as_i64()
        .or_else(|| val.as_u64().and_then(|u| i64::try_from(u).ok()))
        .or_else(|| {
            val.as_f64()
                .filter(|f| f.is_finite())
                .map(|f| f.round() as i64)
        })
        .or_else(|| val.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
}

pub fn non_empty_str<'a>(val: Option<&'a Value>) -> Option<&'a str> {
    val.and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// 将秒 / 毫秒 / 微秒 / 纳秒时间戳或 RFC3339 文本统一归一化为毫秒。
pub fn normalize_epoch_ms(raw: i64) -> Option<i64> {
    if raw <= 0 {
        return None;
    }
    if raw < 10_000_000_000 {
        Some(raw.saturating_mul(1000))
    } else if raw < 10_000_000_000_000 {
        Some(raw)
    } else if raw < 10_000_000_000_000_000 {
        Some(raw / 1000)
    } else {
        Some(raw / 1_000_000)
    }
}

pub fn parse_ts_value(val: Option<&Value>) -> Option<i64> {
    let v = val?;
    if let Some(n) = json_i64(v) {
        return normalize_epoch_ms(n);
    }
    if let Some(s) = v.as_str().map(str::trim).filter(|s| !s.is_empty()) {
        if let Ok(n) = s.parse::<i64>() {
            return normalize_epoch_ms(n);
        }
        return parse_rfc3339_ms(s);
    }
    None
}

pub fn canonical_effort(raw: &str) -> Option<&'static str> {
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

/// 从 OpenCode 会话 JSON（`storage/session/.../*.json` 或 `session.data`）提取标题与工作目录。
pub fn parse_session_json(val: &Value) -> Option<(String, SessionMeta)> {
    let id = non_empty_str(val.get("id"))?.to_string();
    let title = non_empty_str(val.get("title"))
        .or_else(|| non_empty_str(val.get("slug")))
        .unwrap_or("")
        .to_string();
    let directory = non_empty_str(val.get("directory"))
        .or_else(|| non_empty_str(val.pointer("/path/cwd")))
        .or_else(|| non_empty_str(val.pointer("/path/root")))
        .unwrap_or("")
        .to_string();
    Some((id, SessionMeta { title, directory }))
}

/// 解析 OpenCode 助手消息中的 Token 明细。
///
/// OpenCode 标准口径（`MessageV2.Assistant.tokens`）：
/// - `input`：未命中缓存的新增输入 Token
/// - `cache.read`：命中缓存的输入 Token
/// - `cache.write`：写入缓存的输入 Token
/// - `output`：可见输出 Token
/// - `reasoning`：思考 / 推理输出 Token
///
/// 宿主按 `total_tokens = prompt_tokens + completion_tokens` 入库，因此：
/// - `prompt_tokens = input + cache.read + cache.write`
/// - `completion_tokens = output + reasoning`
///
/// 若消息显式携带 `tokens.total`，会额外做防重复叠加校验，避免某些兼容实现已将
/// `cache` 计入 `input` 或将 `reasoning` 计入 `output` 时出现双倍统计。
pub fn extract_tokens(val: &Value) -> TokenBreakdown {
    let tokens = val.get("tokens").filter(|v| v.is_object());
    let read_num = |keys: &[&str]| -> i64 {
        if let Some(obj) = tokens {
            for k in keys {
                if let Some(n) = obj.get(*k).and_then(json_i64) {
                    return n.max(0);
                }
            }
        }
        0
    };

    let uncached_input = {
        let primary = read_num(&["input", "input_tokens", "prompt_tokens"]);
        if primary > 0 {
            primary
        } else {
            val.get("tokens_input")
                .and_then(json_i64)
                .unwrap_or(0)
                .max(0)
        }
    };
    let output = {
        let primary = read_num(&["output", "output_tokens", "completion_tokens"]);
        if primary > 0 {
            primary
        } else {
            val.get("tokens_output")
                .and_then(json_i64)
                .unwrap_or(0)
                .max(0)
        }
    };
    let reasoning = {
        let primary = read_num(&["reasoning", "reasoning_tokens", "reasoningTokens"]);
        if primary > 0 {
            primary
        } else {
            val.get("tokens_reasoning")
                .and_then(json_i64)
                .unwrap_or(0)
                .max(0)
        }
    };

    let cache_obj = tokens
        .and_then(|t| t.get("cache"))
        .filter(|v| v.is_object());
    let cache_read = cache_obj
        .and_then(|c| c.get("read").and_then(json_i64))
        .map(|n| n.max(0))
        .unwrap_or_else(|| {
            let alt = read_num(&[
                "cacheRead",
                "cache_read",
                "cache_read_input_tokens",
                "cached_input_tokens",
            ]);
            if alt > 0 {
                alt
            } else {
                val.get("tokens_cache_read")
                    .and_then(json_i64)
                    .unwrap_or(0)
                    .max(0)
            }
        });
    let cache_write = cache_obj
        .and_then(|c| c.get("write").and_then(json_i64))
        .map(|n| n.max(0))
        .unwrap_or_else(|| {
            let alt = read_num(&[
                "cacheWrite",
                "cache_write",
                "cache_creation_input_tokens",
            ]);
            if alt > 0 {
                alt
            } else {
                val.get("tokens_cache_write")
                    .and_then(json_i64)
                    .unwrap_or(0)
                    .max(0)
            }
        });

    let total_opt = tokens
        .and_then(|t| {
            t.get("total")
                .or_else(|| t.get("totalTokens"))
                .or_else(|| t.get("total_tokens"))
                .and_then(json_i64)
        })
        .filter(|&n| n > 0);

    let cache_sum = cache_read.saturating_add(cache_write);
    let mut prompt_tokens = uncached_input.saturating_add(cache_sum);
    let mut completion_tokens = output.saturating_add(reasoning);

    if let Some(reported_total) = total_opt {
        let standard_total = prompt_tokens.saturating_add(completion_tokens);
        if standard_total != reported_total {
            if reasoning > 0
                && prompt_tokens.saturating_add(output) == reported_total
            {
                completion_tokens = output;
            } else if cache_sum > 0
                && uncached_input >= cache_sum
                && uncached_input.saturating_add(completion_tokens) == reported_total
            {
                prompt_tokens = uncached_input;
            } else if cache_sum > 0
                && reasoning > 0
                && uncached_input >= cache_sum
                && uncached_input.saturating_add(output) == reported_total
            {
                prompt_tokens = uncached_input;
                completion_tokens = output;
            }
        }
    }

    TokenBreakdown {
        prompt_tokens,
        completion_tokens,
        cache_read_tokens: cache_read.min(prompt_tokens),
        cache_creation_tokens: cache_write.min(prompt_tokens),
    }
}

pub fn infer_provider(provider_id: &str, model_id: &str) -> String {
    let p = provider_id.trim().to_ascii_lowercase();
    if !p.is_empty() {
        return p;
    }
    let m = model_id.trim().to_ascii_lowercase();
    let tail = m.rsplit('/').next().unwrap_or(&m);
    if tail.starts_with("claude") || m.contains("anthropic") {
        "anthropic".to_string()
    } else if tail.starts_with("gpt")
        || tail.starts_with("o1")
        || tail.starts_with("o3")
        || tail.starts_with("o4")
        || tail.contains("codex")
    {
        "openai".to_string()
    } else if tail.starts_with("gemini") {
        "google".to_string()
    } else if tail.starts_with("deepseek") {
        "deepseek".to_string()
    } else {
        "opencode".to_string()
    }
}

pub fn infer_protocol(provider_id: &str, model_id: &str) -> &'static str {
    let p = provider_id.trim().to_ascii_lowercase();
    let m = model_id.trim().to_ascii_lowercase();
    let tail = m.rsplit('/').next().unwrap_or(&m);

    if p == "anthropic" || p == "claude" || p.contains("anthropic") {
        return "anthropic";
    }
    if p == "openai" || p == "chatgpt" || p == "codex" {
        return "responses";
    }
    if p == "google"
        || p == "gemini"
        || p.starts_with("google-")
        || p.contains("vertex")
    {
        if tail.starts_with("claude") {
            return "anthropic";
        }
        return "gemini";
    }
    if p == "amazon-bedrock" || p == "bedrock" {
        if tail.contains("claude") {
            return "anthropic";
        }
        return "chat_completions";
    }
    if p.is_empty() || p == "opencode" {
        if tail.starts_with("claude") {
            return "anthropic";
        }
        if tail.starts_with("gemini") {
            return "gemini";
        }
        if tail.starts_with("gpt-5")
            || tail.starts_with("o1")
            || tail.starts_with("o3")
            || tail.starts_with("o4")
            || tail.contains("codex")
        {
            return "responses";
        }
    }
    "chat_completions"
}

pub fn normalize_model_name(provider_id: &str, raw_model: &str) -> (String, String) {
    let trimmed = raw_model.trim();
    if trimmed.is_empty() {
        return ("opencode".to_string(), "opencode".to_string());
    }
    let p = provider_id.trim();
    let norm = if !p.is_empty() {
        if let Some((prefix, rest)) = trimmed.split_once('/') {
            if prefix.eq_ignore_ascii_case(p) && !rest.trim().is_empty() {
                rest.trim().to_string()
            } else {
                trimmed.to_string()
            }
        } else {
            trimmed.to_string()
        }
    } else {
        trimmed.to_string()
    };
    (trimmed.to_string(), norm)
}

/// 解析单条 OpenCode 消息 JSON（兼容 SQLite `message.data` 与旧版 `storage/message/.../*.json`）。
pub fn parse_message_json(
    val: &Value,
    fallback_id: Option<&str>,
    fallback_session_id: Option<&str>,
    fallback_created_ms: Option<i64>,
    now_ms: i64,
) -> MessageParseOutcome {
    let role = non_empty_str(val.get("role")).unwrap_or("");
    if !role.eq_ignore_ascii_case("assistant") {
        return MessageParseOutcome::Ignore;
    }

    let id = non_empty_str(val.get("id"))
        .or_else(|| fallback_id.map(str::trim).filter(|s| !s.is_empty()))
        .unwrap_or("")
        .to_string();
    if id.is_empty() {
        return MessageParseOutcome::Ignore;
    }

    let session_id = non_empty_str(val.get("sessionID"))
        .or_else(|| non_empty_str(val.get("session_id")))
        .or_else(|| fallback_session_id.map(str::trim).filter(|s| !s.is_empty()))
        .unwrap_or("")
        .to_string();

    let created_ms = parse_ts_value(val.pointer("/time/created"))
        .or_else(|| parse_ts_value(val.get("timestamp")))
        .or_else(|| {
            val.get("time")
                .filter(|v| !v.is_object())
                .and_then(|v| parse_ts_value(Some(v)))
        })
        .or_else(|| fallback_created_ms.and_then(normalize_epoch_ms));

    let completed_ms = parse_ts_value(val.pointer("/time/completed"));
    let has_finish = non_empty_str(val.get("finish")).is_some();
    let has_error = val.get("error").is_some_and(|v| !v.is_null());
    let is_finished = completed_ms.is_some() || has_finish || has_error;

    let tokens = extract_tokens(val);

    if !is_finished {
        let is_recent = now_ms > 0
            && created_ms.is_some_and(|c| {
                now_ms.saturating_sub(c) < IN_PROGRESS_WINDOW_MS
                    && c <= now_ms.saturating_add(300_000)
            });
        if is_recent {
            return MessageParseOutcome::InProgress;
        }
        if tokens.is_empty() {
            return MessageParseOutcome::Ignore;
        }
    } else if tokens.is_empty() {
        return MessageParseOutcome::Ignore;
    }

    let provider_id_raw = non_empty_str(val.get("providerID"))
        .or_else(|| non_empty_str(val.get("provider_id")))
        .or_else(|| non_empty_str(val.pointer("/model/providerID")))
        .or_else(|| non_empty_str(val.pointer("/model/provider_id")))
        .unwrap_or("");

    let model_id_raw = non_empty_str(val.get("modelID"))
        .or_else(|| non_empty_str(val.get("model_id")))
        .or_else(|| non_empty_str(val.pointer("/model/modelID")))
        .or_else(|| non_empty_str(val.pointer("/model/model_id")))
        .or_else(|| non_empty_str(val.pointer("/model/id")))
        .or_else(|| {
            val.get("model")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("");

    // 若 modelID 带 `provider/model` 而 providerID 为空，从中提取前缀作参考
    let inferred_provider_hint = if provider_id_raw.is_empty() {
        model_id_raw
            .split_once('/')
            .map(|(p, _)| p.trim())
            .unwrap_or("")
    } else {
        provider_id_raw
    };

    let (model_raw, model_norm) = normalize_model_name(inferred_provider_hint, model_id_raw);
    let provider_id = infer_provider(inferred_provider_hint, &model_norm);
    let protocol = infer_protocol(inferred_provider_hint, &model_norm).to_string();

    let reasoning = [
        val.get("variant"),
        val.get("reasoningEffort"),
        val.get("reasoning_effort"),
        val.get("effort"),
        val.get("thinkingLevel"),
        val.get("thinking_level"),
    ]
    .into_iter()
    .flatten()
    .filter_map(Value::as_str)
    .find_map(canonical_effort)
    .unwrap_or("")
    .to_string();

    let ts_ms = completed_ms.or(created_ms).unwrap_or(now_ms);
    let duration_ms = match (created_ms, completed_ms) {
        (Some(start), Some(end))
            if end >= start && end.saturating_sub(start) <= MAX_REASONABLE_DURATION_MS =>
        {
            end - start
        }
        _ => 0,
    };

    let cwd = non_empty_str(val.pointer("/path/cwd"))
        .or_else(|| non_empty_str(val.pointer("/path/root")))
        .or_else(|| non_empty_str(val.get("directory")))
        .unwrap_or("")
        .to_string();

    MessageParseOutcome::Ready(ParsedAssistantMessage {
        id,
        session_id,
        provider_id,
        model_raw,
        model_norm,
        protocol,
        reasoning,
        ts_ms,
        duration_ms,
        tokens,
        cwd,
    })
}

pub fn make_source_key(kind_slug: &str, session_id: &str, msg_id: &str) -> String {
    if session_id.is_empty() {
        format!("opencode:{kind_slug}:{msg_id}")
    } else {
        format!("opencode:{kind_slug}:{session_id}:{msg_id}")
    }
}

pub fn root_account_label(kind_slug: &str) -> &'static str {
    match kind_slug {
        "wsl" => "WSL 目录",
        "custom" => "自定义目录",
        _ => "OpenCode",
    }
}

pub fn build_scan_record(
    root: &DiscoveredRoot,
    parsed: ParsedAssistantMessage,
    session_meta: Option<&SessionMeta>,
    db_path: &str,
    transcript_path: &str,
    step_index: i64,
) -> ScanRecord {
    let kind_slug = if root.kind.trim().is_empty() {
        "cli"
    } else {
        root.kind.trim()
    };
    let source_key = make_source_key(kind_slug, &parsed.session_id, &parsed.id);
    let conversation_title = session_meta
        .map(|s| s.title.clone())
        .unwrap_or_default();
    let workspace_uri = if let Some(dir) = session_meta
        .map(|s| s.directory.as_str())
        .filter(|s| !s.is_empty())
    {
        dir.to_string()
    } else {
        parsed.cwd
    };

    ScanRecord {
        source_key,
        request_id: String::new(),
        provider: parsed.provider_id.clone(),
        client: "OpenCode".to_string(),
        root_kind: root.kind.clone(),
        account_id: format!("local-direct:{}:{kind_slug}", parsed.provider_id),
        account_name: root_account_label(kind_slug).to_string(),
        account_email_hint: None,
        model: parsed.model_norm,
        client_model: parsed.model_raw,
        reasoning: parsed.reasoning,
        protocol: parsed.protocol,
        ts: parsed.ts_ms,
        duration_ms: parsed.duration_ms,
        first_response_ms: None,
        prompt_tokens: parsed.tokens.prompt_tokens,
        completion_tokens: parsed.tokens.completion_tokens,
        cache_read_tokens: parsed.tokens.cache_read_tokens,
        cache_creation_tokens: parsed.tokens.cache_creation_tokens,
        conversation_id: parsed.session_id,
        conversation_title,
        workspace_uri,
        db_path: db_path.to_string(),
        transcript_path: transcript_path.to_string(),
        step_index,
        response_id: parsed.id,
    }
}

