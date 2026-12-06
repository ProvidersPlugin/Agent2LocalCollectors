//! Kimi CLI / Kimi Code CLI `wire.jsonl` 与 `context.jsonl` 核心事件解析。

use std::collections::HashMap;

use agent2api_collector_sdk::types::ScanRecord;
use serde_json::Value;

use crate::metadata::{
    canonical_effort, clean_title, extract_text_from_value, RootMetadata, SessionMeta,
    SessionPathInfo,
};
use crate::usage::{
    extract_row_timestamp, is_session_cumulative_scope, non_neg_i64, parse_usage_object,
    str_field, unwrap_wire_event, UsageMetrics,
};

struct CollapsedTurn {
    dedup_key: String,
    response_id: String,
    step_index: i64,
    model: String,
    client_model: String,
    provider: String,
    protocol: String,
    reasoning: String,
    ts: i64,
    duration_ms: i64,
    usage: UsageMetrics,
}

#[derive(Default)]
struct ScopeState {
    turn_no: u64,
    step_no: u64,
    has_step_begin: bool,
    step_llm_model: String,
    last_model: String,
    last_provider: String,
    last_protocol: String,
    last_reasoning: String,
    prev_total: Option<UsageMetrics>,
    prev_cumulative_session: Option<UsageMetrics>,
    last_unkeyed_usage: Option<UsageMetrics>,
}

pub struct FileParseContext<'a> {
    pub root_kind: &'a str,
    pub file_path: &'a str,
    pub path_info: SessionPathInfo,
    pub session_meta: SessionMeta,
    pub root_meta: &'a RootMetadata,
    pub last_done: i64,
    pub force_rescan: bool,
    pub fallback_ts_ms: i64,
}

pub struct ParsedFileResult {
    pub items: Vec<ScanRecord>,
    pub new_last: i64,
}

fn account_label(root_kind: &str) -> &'static str {
    match root_kind {
        "wsl" => "WSL 目录",
        "custom" => "自定义目录",
        "kimi_code" | "kimi_data" => "Kimi Code CLI",
        _ => "Kimi CLI",
    }
}

fn push_or_collapse(
    turns: &mut Vec<CollapsedTurn>,
    key_pos: &mut HashMap<String, usize>,
    turn: CollapsedTurn,
) {
    if let Some(&pos) = key_pos.get(&turn.dedup_key) {
        let existing = &mut turns[pos];
        existing.step_index = existing.step_index.max(turn.step_index);
        existing.ts = existing.ts.max(turn.ts);
        existing.usage.merge_max(turn.usage);
        if existing.duration_ms == 0 && turn.duration_ms > 0 {
            existing.duration_ms = turn.duration_ms;
        }
        if existing.reasoning.is_empty() && !turn.reasoning.is_empty() {
            existing.reasoning = turn.reasoning;
        }
        if (existing.model.is_empty()
            || existing.model == "kimi-cli"
            || existing.model == "kimi-code")
            && !turn.model.is_empty()
        {
            existing.model = turn.model;
            existing.client_model = turn.client_model;
            existing.provider = turn.provider;
            existing.protocol = turn.protocol;
        }
    } else {
        key_pos.insert(turn.dedup_key.clone(), turns.len());
        turns.push(turn);
    }
}

pub fn parse_wire_jsonl(text: &str, ctx: &FileParseContext<'_>) -> ParsedFileResult {
    let mut scopes: HashMap<String, ScopeState> = HashMap::new();
    let mut turn_records: Vec<CollapsedTurn> = Vec::new();
    let mut turn_key_pos: HashMap<String, usize> = HashMap::new();
    let mut session_fallback_records: Vec<CollapsedTurn> = Vec::new();

    let mut session_id = if !ctx.session_meta.session_id.is_empty() {
        ctx.session_meta.session_id.clone()
    } else {
        ctx.path_info.session_id.clone()
    };
    let mut first_user_title = String::new();
    let mut cwd = String::new();
    let fallback_model = if ctx.root_kind == "kimi_code" || ctx.root_kind == "kimi_data" {
        "kimi-code"
    } else {
        "kimi-cli"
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

        let mut scope_key = String::new();
        let Some((ev_type, event_obj, payload)) = unwrap_wire_event(&row, 0, &mut scope_key) else {
            continue;
        };

        if session_id.is_empty() {
            if let Some(sid) = str_field(payload, &["session_id", "sessionId"])
                .or_else(|| str_field(event_obj, &["session_id", "sessionId"]))
            {
                session_id = sid.to_string();
            }
        }
        if cwd.is_empty() {
            if let Some(c) = str_field(payload, &["cwd", "workDir", "work_dir"])
                .or_else(|| str_field(event_obj, &["cwd", "workDir", "work_dir"]))
            {
                cwd = c.to_string();
            }
        }

        let scope = scopes.entry(scope_key.clone()).or_default();

        match ev_type {
            "metadata" | "session.meta" | "session.start" | "session.init" => {
                if let Some(m) = str_field(payload, &["model", "defaultModel", "default_model"]) {
                    scope.last_model = m.to_string();
                }
                if let Some(p) = str_field(payload, &["provider", "providerId"]) {
                    scope.last_provider = p.to_string();
                }
                if let Some(proto) = str_field(payload, &["protocol", "apiType", "api_type"]) {
                    scope.last_protocol = proto.to_string();
                }
            }
            "TurnBegin" | "turn.begin" | "turn.prompt" | "turn.started" => {
                scope.turn_no += 1;
                scope.step_no = 0;
                scope.has_step_begin = false;
                scope.last_unkeyed_usage = None;
                if let Some(m) = str_field(payload, &["model"]) {
                    scope.last_model = m.to_string();
                }
                if let Some(eff) =
                    str_field(payload, &["effort", "reasoningEffort", "reasoning_effort"])
                        .and_then(canonical_effort)
                {
                    scope.last_reasoning = eff.to_string();
                }
                if scope_key.is_empty() && first_user_title.is_empty() {
                    let is_user_origin = payload
                        .pointer("/origin/kind")
                        .and_then(Value::as_str)
                        .map_or(true, |k| k.eq_ignore_ascii_case("user"));
                    if is_user_origin {
                        for key in [
                            "user_input",
                            "userInput",
                            "prompt",
                            "input",
                            "text",
                            "content",
                            "message",
                        ] {
                            if let Some(v) = payload.get(key) {
                                let cleaned = clean_title(&extract_text_from_value(v));
                                if !cleaned.is_empty() {
                                    first_user_title = cleaned;
                                    break;
                                }
                            }
                        }
                    }
                }
            }
            "StepBegin" | "step.begin" | "step.started" => {
                scope.step_no = payload
                    .get("n")
                    .or_else(|| payload.get("step"))
                    .and_then(Value::as_u64)
                    .unwrap_or(scope.step_no + 1);
                scope.has_step_begin = true;
                scope.last_unkeyed_usage = None;
                if let Some(m) = str_field(payload, &["model"]) {
                    scope.last_model = m.to_string();
                }
            }
            "llm.request" | "model.request" | "model.change" | "config.update" => {
                let req_obj = payload
                    .get("request")
                    .filter(|v| v.is_object())
                    .unwrap_or(payload);
                if let Some(m) = str_field(req_obj, &["model", "modelId", "model_id"])
                    .or_else(|| str_field(payload, &["model", "modelId", "model_id"]))
                {
                    scope.step_llm_model = m.to_string();
                    scope.last_model = m.to_string();
                }
                if let Some(p) = str_field(payload, &["provider", "providerId", "provider_id"]) {
                    scope.last_provider = p.to_string();
                }
                if let Some(proto) = str_field(payload, &["protocol", "apiType", "api_type"]) {
                    scope.last_protocol = proto.to_string();
                }
                if let Some(eff) =
                    str_field(req_obj, &["reasoning_effort", "reasoningEffort", "effort"])
                        .or_else(|| {
                            str_field(payload, &["reasoning_effort", "reasoningEffort", "effort"])
                        })
                        .and_then(canonical_effort)
                {
                    scope.last_reasoning = eff.to_string();
                } else if req_obj.pointer("/thinking/type").and_then(Value::as_str)
                    == Some("enabled")
                    && scope.last_reasoning.is_empty()
                {
                    scope.last_reasoning = "high".to_string();
                }
            }
            "context.append_message" | "message.append" => {
                if scope_key.is_empty() && first_user_title.is_empty() {
                    let msg = payload
                        .get("message")
                        .filter(|v| v.is_object())
                        .unwrap_or(payload);
                    if msg.get("role").and_then(Value::as_str) == Some("user") {
                        if let Some(c) = msg.get("content") {
                            let cleaned = clean_title(&extract_text_from_value(c));
                            if !cleaned.is_empty() {
                                first_user_title = cleaned;
                            }
                        }
                    }
                }
            }
            "StatusUpdate" | "status.update" | "usage.record" | "usage" | "token_usage" => {
                let ts = extract_row_timestamp(&row, event_obj, payload, ctx.fallback_ts_ms);
                let duration_ms = non_neg_i64(payload, &["durationMs", "duration_ms"])
                    .or_else(|| non_neg_i64(event_obj, &["durationMs", "duration_ms"]))
                    .unwrap_or(0);

                let total_obj = payload
                    .get("total_token_usage")
                    .or_else(|| payload.get("totalUsage"))
                    .filter(|v| v.is_object());
                let last_obj = payload
                    .get("last_token_usage")
                    .or_else(|| payload.get("lastUsage"))
                    .filter(|v| v.is_object());

                let (usage_opt, is_session_cum) = if let Some(tot_val) = total_obj {
                    let Some(cur) = parse_usage_object(tot_val) else {
                        continue;
                    };
                    if scope.prev_total == Some(cur) {
                        continue;
                    }
                    let delta = if let Some(prev) = scope.prev_total {
                        if cur.prompt_tokens >= prev.prompt_tokens
                            && cur.completion_tokens >= prev.completion_tokens
                        {
                            cur.delta_from(prev)
                        } else if let Some(last_u) = last_obj.and_then(parse_usage_object) {
                            last_u
                        } else {
                            cur
                        }
                    } else if let Some(last_u) = last_obj.and_then(parse_usage_object) {
                        last_u
                    } else {
                        cur
                    };
                    scope.prev_total = Some(cur);
                    (if delta.is_zero() { None } else { Some(delta) }, false)
                } else {
                    let usage_val = payload
                        .get("token_usage")
                        .or_else(|| payload.get("tokenUsage"))
                        .or_else(|| payload.get("usage"))
                        .or_else(|| event_obj.get("usage"))
                        .or_else(|| event_obj.get("token_usage"))
                        .filter(|v| v.is_object());
                    let Some(parsed) = usage_val.and_then(parse_usage_object) else {
                        continue;
                    };
                    let cum = is_session_cumulative_scope(payload)
                        || is_session_cumulative_scope(event_obj);
                    (Some(parsed), cum)
                };

                let Some(raw_usage) = usage_opt else {
                    continue;
                };

                let event_model = str_field(payload, &["model", "modelId", "model_id"])
                    .or_else(|| str_field(event_obj, &["model", "modelId", "model_id"]));
                let llm_model = if is_session_cum {
                    scope.step_llm_model.clone()
                } else {
                    std::mem::take(&mut scope.step_llm_model)
                };
                let chosen_raw_model = if !llm_model.is_empty() {
                    Some(llm_model.as_str())
                } else if let Some(em) = event_model {
                    if !is_session_cum {
                        scope.last_model = em.to_string();
                    }
                    Some(em)
                } else if !scope.last_model.is_empty() {
                    Some(scope.last_model.as_str())
                } else if !ctx.session_meta.model.is_empty() {
                    Some(ctx.session_meta.model.as_str())
                } else {
                    None
                };

                let provider_hint = str_field(payload, &["provider", "providerId"])
                    .or_else(|| str_field(event_obj, &["provider", "providerId"]))
                    .or_else(|| (!scope.last_provider.is_empty()).then_some(scope.last_provider.as_str()));
                let protocol_hint = str_field(payload, &["protocol", "apiType", "api_type"])
                    .or_else(|| str_field(event_obj, &["protocol", "apiType", "api_type"]))
                    .or_else(|| (!scope.last_protocol.is_empty()).then_some(scope.last_protocol.as_str()))
                    .or_else(|| {
                        (!ctx.session_meta.protocol.is_empty())
                            .then_some(ctx.session_meta.protocol.as_str())
                    });

                let mut resolved = ctx.root_meta.config.resolve_model(
                    chosen_raw_model,
                    provider_hint,
                    protocol_hint,
                    fallback_model,
                );
                if let Some(em) = event_model {
                    if !llm_model.is_empty() && em != resolved.model {
                        resolved.client_model = em.to_string();
                    }
                }

                let reasoning =
                    str_field(payload, &["effort", "reasoningEffort", "reasoning_effort"])
                        .and_then(canonical_effort)
                        .map(ToString::to_string)
                        .unwrap_or_else(|| scope.last_reasoning.clone());

                let msg_id = str_field(
                    payload,
                    &[
                        "message_id",
                        "messageId",
                        "requestId",
                        "request_id",
                        "responseId",
                        "response_id",
                    ],
                )
                .or_else(|| {
                    str_field(
                        event_obj,
                        &[
                            "message_id",
                            "messageId",
                            "requestId",
                            "request_id",
                            "responseId",
                            "response_id",
                        ],
                    )
                })
                .unwrap_or("")
                .to_string();

                if is_session_cum {
                    let delta = if let Some(prev) = scope.prev_cumulative_session {
                        if prev == raw_usage {
                            continue;
                        }
                        raw_usage.delta_from(prev)
                    } else {
                        raw_usage
                    };
                    scope.prev_cumulative_session = Some(raw_usage);
                    if delta.is_zero() {
                        continue;
                    }
                    session_fallback_records.push(CollapsedTurn {
                        dedup_key: format!("sess:{scope_key}:l:{line_no}"),
                        response_id: msg_id,
                        step_index: line_no,
                        model: resolved.model,
                        client_model: resolved.client_model,
                        provider: resolved.provider,
                        protocol: resolved.protocol,
                        reasoning,
                        ts,
                        duration_ms,
                        usage: delta,
                    });
                    continue;
                }

                let is_status_update = matches!(ev_type, "StatusUpdate" | "status.update");
                let dedup_key = if !msg_id.is_empty() {
                    format!("msg:{scope_key}:{msg_id}")
                } else if is_status_update && scope.has_step_begin {
                    format!("step:{scope_key}:t{}:s{}", scope.turn_no, scope.step_no)
                } else {
                    if is_status_update && scope.last_unkeyed_usage == Some(raw_usage) {
                        continue;
                    }
                    scope.last_unkeyed_usage = Some(raw_usage);
                    format!("line:{scope_key}:{line_no}")
                };

                push_or_collapse(
                    &mut turn_records,
                    &mut turn_key_pos,
                    CollapsedTurn {
                        dedup_key,
                        response_id: msg_id,
                        step_index: line_no,
                        model: resolved.model,
                        client_model: resolved.client_model,
                        provider: resolved.provider,
                        protocol: resolved.protocol,
                        reasoning,
                        ts,
                        duration_ms,
                        usage: raw_usage,
                    },
                );
            }
            _ => {}
        }
    }

    let chosen = if !turn_records.is_empty() {
        turn_records
    } else {
        session_fallback_records
    };

    build_scan_records(chosen, session_id, first_user_title, cwd, ctx)
}

/// 仅当同会话目录没有 `wire.jsonl` 时作为兜底解析 `context.jsonl`。
pub fn parse_context_jsonl(text: &str, ctx: &FileParseContext<'_>) -> ParsedFileResult {
    let mut explicit_turns: Vec<CollapsedTurn> = Vec::new();
    let mut key_pos: HashMap<String, usize> = HashMap::new();
    let mut legacy_usage_turns: Vec<CollapsedTurn> = Vec::new();

    let session_id = if !ctx.session_meta.session_id.is_empty() {
        ctx.session_meta.session_id.clone()
    } else {
        ctx.path_info.session_id.clone()
    };
    let mut first_user_title = String::new();
    let mut prev_context_tokens: i64 = 0;

    let fallback_model = if ctx.root_kind == "kimi_code" || ctx.root_kind == "kimi_data" {
        "kimi-code"
    } else {
        "kimi-cli"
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
        let role = row.get("role").and_then(Value::as_str).unwrap_or("");
        match role {
            "user" => {
                if first_user_title.is_empty() {
                    if let Some(c) = row.get("content") {
                        let cleaned = clean_title(&extract_text_from_value(c));
                        if !cleaned.is_empty() {
                            first_user_title = cleaned;
                        }
                    }
                }
            }
            "assistant" => {
                let usage_val = row
                    .get("usage")
                    .or_else(|| row.get("token_usage"))
                    .or_else(|| row.get("tokenUsage"));
                let Some(usage) = usage_val.and_then(parse_usage_object) else {
                    continue;
                };
                let ts = extract_row_timestamp(&row, &row, &row, ctx.fallback_ts_ms);
                let raw_model = str_field(&row, &["model", "modelId", "model_id"]).or_else(|| {
                    (!ctx.session_meta.model.is_empty()).then_some(ctx.session_meta.model.as_str())
                });
                let resolved = ctx.root_meta.config.resolve_model(
                    raw_model,
                    str_field(&row, &["provider"]),
                    (!ctx.session_meta.protocol.is_empty())
                        .then_some(ctx.session_meta.protocol.as_str()),
                    fallback_model,
                );
                let msg_id = str_field(&row, &["id", "message_id", "messageId", "requestId"])
                    .unwrap_or("")
                    .to_string();
                let dedup_key = if !msg_id.is_empty() {
                    format!("ctx:msg:{msg_id}")
                } else {
                    format!("ctx:line:{line_no}")
                };
                push_or_collapse(
                    &mut explicit_turns,
                    &mut key_pos,
                    CollapsedTurn {
                        dedup_key,
                        response_id: msg_id,
                        step_index: line_no,
                        model: resolved.model,
                        client_model: resolved.client_model,
                        provider: resolved.provider,
                        protocol: resolved.protocol,
                        reasoning: String::new(),
                        ts,
                        duration_ms: 0,
                        usage,
                    },
                );
            }
            "_usage" => {
                let count = non_neg_i64(&row, &["token_count", "tokenCount"]).unwrap_or(0);
                if count <= 0 {
                    continue;
                }
                let delta = if count > prev_context_tokens {
                    count - prev_context_tokens
                } else if count < prev_context_tokens {
                    prev_context_tokens = count;
                    continue;
                } else {
                    continue;
                };
                prev_context_tokens = count;
                let ts = extract_row_timestamp(&row, &row, &row, ctx.fallback_ts_ms);
                let resolved = ctx.root_meta.config.resolve_model(
                    (!ctx.session_meta.model.is_empty()).then_some(ctx.session_meta.model.as_str()),
                    None,
                    (!ctx.session_meta.protocol.is_empty())
                        .then_some(ctx.session_meta.protocol.as_str()),
                    fallback_model,
                );
                legacy_usage_turns.push(CollapsedTurn {
                    dedup_key: format!("ctx:usage:{line_no}"),
                    response_id: String::new(),
                    step_index: line_no,
                    model: resolved.model,
                    client_model: resolved.client_model,
                    provider: resolved.provider,
                    protocol: resolved.protocol,
                    reasoning: String::new(),
                    ts,
                    duration_ms: 0,
                    usage: UsageMetrics {
                        prompt_tokens: delta,
                        completion_tokens: 0,
                        cache_read_tokens: 0,
                        cache_creation_tokens: 0,
                    },
                });
            }
            _ => {}
        }
    }

    let chosen = if !explicit_turns.is_empty() {
        explicit_turns
    } else {
        legacy_usage_turns
    };

    build_scan_records(chosen, session_id, first_user_title, String::new(), ctx)
}

fn build_scan_records(
    turns: Vec<CollapsedTurn>,
    session_id: String,
    first_user_title: String,
    event_cwd: String,
    ctx: &FileParseContext<'_>,
) -> ParsedFileResult {
    let index_entry = ctx.root_meta.session_index.get(&session_id);

    let title = [
        ctx.session_meta.title.as_str(),
        index_entry.map(|e| e.title.as_str()).unwrap_or(""),
        first_user_title.as_str(),
        ctx.session_meta.last_prompt.as_str(),
        index_entry.map(|e| e.last_prompt.as_str()).unwrap_or(""),
    ]
    .into_iter()
    .find(|s| !s.trim().is_empty())
    .unwrap_or("")
    .to_string();

    let workspace_uri = if !event_cwd.is_empty() {
        event_cwd
    } else if !ctx.session_meta.work_dir.is_empty() {
        ctx.session_meta.work_dir.clone()
    } else if let Some(w) = index_entry.filter(|e| !e.work_dir.is_empty()) {
        w.work_dir.clone()
    } else if let Some(w) = ctx
        .root_meta
        .work_dir_by_key
        .get(&ctx.path_info.work_dir_key)
    {
        w.clone()
    } else {
        String::new()
    };

    let kind_slug = if ctx.root_kind.trim().is_empty() {
        "cli"
    } else {
        ctx.root_kind.trim()
    };
    let session_slug = if session_id.is_empty() {
        "unknown"
    } else {
        session_id.as_str()
    };
    let agent_slug = if ctx.path_info.agent_id.is_empty() {
        "main"
    } else {
        ctx.path_info.agent_id.as_str()
    };

    let mut new_last = ctx.last_done;
    let mut items = Vec::new();
    for turn in turns {
        if !ctx.force_rescan && ctx.last_done >= 0 && turn.step_index <= ctx.last_done {
            continue;
        }
        if turn.step_index > new_last {
            new_last = turn.step_index;
        }
        let source_key = if ctx.path_info.work_dir_key.is_empty() {
            format!(
                "kimi-cli:{}:{}:{}:{}",
                kind_slug, session_slug, agent_slug, turn.dedup_key
            )
        } else {
            format!(
                "kimi-cli:{}:{}:{}:{}:{}",
                kind_slug,
                ctx.path_info.work_dir_key,
                session_slug,
                agent_slug,
                turn.dedup_key
            )
        };
        items.push(ScanRecord {
            source_key,
            request_id: String::new(),
            provider: turn.provider.clone(),
            client: "Kimi CLI".to_string(),
            root_kind: ctx.root_kind.to_string(),
            account_id: format!("local-direct:{}:{}", turn.provider, kind_slug),
            account_name: account_label(kind_slug).to_string(),
            account_email_hint: None,
            model: turn.model,
            client_model: turn.client_model,
            reasoning: turn.reasoning,
            protocol: turn.protocol,
            ts: turn.ts,
            duration_ms: turn.duration_ms,
            first_response_ms: None,
            prompt_tokens: turn.usage.prompt_tokens,
            completion_tokens: turn.usage.completion_tokens,
            cache_read_tokens: turn.usage.cache_read_tokens,
            cache_creation_tokens: turn.usage.cache_creation_tokens,
            conversation_id: session_id.clone(),
            conversation_title: title.clone(),
            workspace_uri: workspace_uri.clone(),
            db_path: String::new(),
            transcript_path: ctx.file_path.to_string(),
            step_index: turn.step_index,
            response_id: turn.response_id,
        });
    }

    ParsedFileResult { items, new_last }
}
