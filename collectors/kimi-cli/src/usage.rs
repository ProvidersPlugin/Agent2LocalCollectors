//! Kimi CLI / Kimi Code CLI Token 用量提取与 Wire 事件拆包工具。

use serde_json::Value;

use crate::metadata::parse_timestamp_ms;

const MAX_UNWRAP_DEPTH: usize = 8;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UsageMetrics {
    pub prompt_tokens: i64,
    pub completion_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_creation_tokens: i64,
}

impl UsageMetrics {
    pub fn is_zero(&self) -> bool {
        self.prompt_tokens == 0
            && self.completion_tokens == 0
            && self.cache_read_tokens == 0
            && self.cache_creation_tokens == 0
    }

    pub fn merge_max(&mut self, other: Self) {
        self.prompt_tokens = self.prompt_tokens.max(other.prompt_tokens);
        self.completion_tokens = self.completion_tokens.max(other.completion_tokens);
        self.cache_read_tokens = self.cache_read_tokens.max(other.cache_read_tokens);
        self.cache_creation_tokens = self.cache_creation_tokens.max(other.cache_creation_tokens);
    }

    pub fn delta_from(&self, prev: Self) -> Self {
        if self.prompt_tokens >= prev.prompt_tokens
            && self.completion_tokens >= prev.completion_tokens
        {
            let prompt = self.prompt_tokens - prev.prompt_tokens;
            let completion = self.completion_tokens - prev.completion_tokens;
            let cache_read = (self.cache_read_tokens - prev.cache_read_tokens)
                .max(0)
                .min(prompt);
            let cache_creation = (self.cache_creation_tokens - prev.cache_creation_tokens)
                .max(0)
                .min(prompt.saturating_sub(cache_read));
            Self {
                prompt_tokens: prompt,
                completion_tokens: completion,
                cache_read_tokens: cache_read,
                cache_creation_tokens: cache_creation,
            }
        } else {
            *self
        }
    }
}

pub fn non_neg_i64(obj: &Value, keys: &[&str]) -> Option<i64> {
    for key in keys {
        if let Some(v) = obj.get(*key) {
            if let Some(n) = v.as_i64() {
                return Some(n.max(0));
            }
            if let Some(n) = v.as_u64() {
                return Some((n as i64).max(0));
            }
            if let Some(f) = v.as_f64().filter(|f| f.is_finite() && *f >= 0.0) {
                return Some(f.round() as i64);
            }
        }
    }
    None
}

pub fn str_field<'a>(obj: &'a Value, keys: &[&str]) -> Option<&'a str> {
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

pub fn parse_usage_object(obj: &Value) -> Option<UsageMetrics> {
    if !obj.is_object() {
        return None;
    }

    let uncached = non_neg_i64(
        obj,
        &[
            "input_other",
            "inputOther",
            "input_tokens",
            "inputTokens",
            "uncached_input_tokens",
            "uncachedInputTokens",
        ],
    );
    let cache_read = non_neg_i64(
        obj,
        &[
            "input_cache_read",
            "inputCacheRead",
            "cache_read_input_tokens",
            "cacheReadInputTokens",
            "cache_read_tokens",
            "cacheReadTokens",
            "cached_tokens",
            "cachedTokens",
            "cached_input_tokens",
        ],
    )
    .or_else(|| {
        obj.pointer("/prompt_tokens_details/cached_tokens")
            .or_else(|| obj.pointer("/input_tokens_details/cached_tokens"))
            .and_then(Value::as_i64)
            .map(|n| n.max(0))
    })
    .unwrap_or(0);

    let cache_creation = non_neg_i64(
        obj,
        &[
            "input_cache_creation",
            "inputCacheCreation",
            "cache_creation_input_tokens",
            "cacheCreationInputTokens",
            "cache_creation_tokens",
            "cacheCreationTokens",
        ],
    )
    .or_else(|| {
        obj.pointer("/prompt_tokens_details/cache_creation_tokens")
            .and_then(Value::as_i64)
            .map(|n| n.max(0))
    })
    .unwrap_or(0);

    let output = non_neg_i64(
        obj,
        &[
            "output",
            "output_tokens",
            "outputTokens",
            "completion_tokens",
            "completionTokens",
        ],
    )
    .unwrap_or(0);

    let prompt_total = if let Some(u) = uncached {
        u.saturating_add(cache_read).saturating_add(cache_creation)
    } else if let Some(p) = non_neg_i64(obj, &["prompt_tokens", "promptTokens"]) {
        p.max(cache_read.saturating_add(cache_creation))
    } else if let Some(inp) = non_neg_i64(obj, &["input"]) {
        let total_hint = non_neg_i64(obj, &["total_tokens", "totalTokens", "total"]);
        if total_hint == Some(inp.saturating_add(output)) {
            inp.max(cache_read.saturating_add(cache_creation))
        } else {
            inp.saturating_add(cache_read).saturating_add(cache_creation)
        }
    } else {
        cache_read.saturating_add(cache_creation)
    };

    let clamped_read = cache_read.min(prompt_total);
    let metrics = UsageMetrics {
        prompt_tokens: prompt_total,
        completion_tokens: output,
        cache_read_tokens: clamped_read,
        cache_creation_tokens: cache_creation.min(prompt_total.saturating_sub(clamped_read)),
    };

    if metrics.is_zero() {
        None
    } else {
        Some(metrics)
    }
}

pub fn is_session_cumulative_scope(obj: &Value) -> bool {
    if obj.get("cumulative").and_then(Value::as_bool) == Some(true) {
        return true;
    }
    if let Some(scope) = str_field(obj, &["usageScope", "usage_scope", "scope"]) {
        return matches!(
            scope.to_ascii_lowercase().as_str(),
            "session" | "total" | "cumulative" | "summary" | "aggregate"
        );
    }
    false
}

pub fn extract_row_timestamp(row: &Value, event: &Value, payload: &Value, fallback: i64) -> i64 {
    for target in [payload, event, row] {
        for key in ["timestamp", "ts", "createdAt", "created_at", "time"] {
            if let Some(val) = target.get(key) {
                if let Some(ms) = parse_timestamp_ms(val) {
                    return ms;
                }
            }
        }
    }
    fallback
}

/// 拆解一行 `wire.jsonl` 为 `(event_type, event_obj, payload_obj)` 并写入子代理作用域 `scope`。
pub fn unwrap_wire_event<'a>(
    row: &'a Value,
    depth: usize,
    scope: &mut String,
) -> Option<(&'a str, &'a Value, &'a Value)> {
    if depth >= MAX_UNWRAP_DEPTH || !row.is_object() {
        return None;
    }
    if row.get("method").and_then(Value::as_str) == Some("event") {
        if let Some(params) = row.get("params") {
            return unwrap_wire_event(params, depth + 1, scope);
        }
    }
    if row.get("type").is_none() {
        if let Some(msg) = row.get("message").filter(|v| v.is_object()) {
            return unwrap_wire_event(msg, depth + 1, scope);
        }
        if let Some(ev) = row.get("event").filter(|v| v.is_object()) {
            return unwrap_wire_event(ev, depth + 1, scope);
        }
    }

    let ev_type = row.get("type").and_then(Value::as_str).unwrap_or("");
    if ev_type.is_empty() {
        return None;
    }
    let payload = row
        .get("payload")
        .or_else(|| row.get("data"))
        .filter(|v| v.is_object())
        .unwrap_or(row);

    if ev_type.eq_ignore_ascii_case("SubagentEvent") || ev_type == "subagent.event" {
        if let Some(sub_id) = str_field(
            payload,
            &[
                "task_tool_call_id",
                "taskToolCallId",
                "subagentId",
                "agentId",
                "id",
            ],
        ) {
            if !scope.is_empty() {
                scope.push(':');
            }
            scope.push_str(sub_id);
        }
        if let Some(inner) = payload.get("event").filter(|v| v.is_object()) {
            return unwrap_wire_event(inner, depth + 1, scope);
        }
        return None;
    }

    if matches!(ev_type, "context.append_loop_event" | "loop.event") {
        if let Some(inner) = payload
            .get("event")
            .or_else(|| payload.get("loopEvent"))
            .or_else(|| row.get("event"))
            .filter(|v| v.is_object())
        {
            return unwrap_wire_event(inner, depth + 1, scope);
        }
    }

    Some((ev_type, row, payload))
}
