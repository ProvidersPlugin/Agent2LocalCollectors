//! Kimi CLI / Kimi Code CLI 按需对话原文实时预览（支持 wire.jsonl / context.jsonl，还原思考与工具调用，不落库）。

use agent2api_collector_sdk::{
    file_name, fs, join_path, parent_path,
    types::{PreviewInput, PreviewOutput},
    Error, Result,
};
use serde_json::{json, Value};

use crate::metadata::extract_text_from_value;
use crate::usage::{str_field, unwrap_wire_event};

const MAX_PREVIEW_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Default)]
struct ToolCallAcc {
    id: String,
    name: String,
    arguments: String,
}

#[derive(Default)]
struct AssistantAcc {
    text: String,
    thinking: String,
    tool_calls: Vec<ToolCallAcc>,
}

impl AssistantAcc {
    fn is_empty(&self) -> bool {
        self.text.trim().is_empty()
            && self.thinking.trim().is_empty()
            && self.tool_calls.is_empty()
    }

    fn flush(&mut self, out: &mut Vec<Value>) {
        if self.is_empty() {
            self.text.clear();
            self.thinking.clear();
            self.tool_calls.clear();
            return;
        }
        let mut msg = json!({
            "role": "assistant",
            "content": std::mem::take(&mut self.text),
        });
        if let Some(obj) = msg.as_object_mut() {
            let think = std::mem::take(&mut self.thinking);
            if !think.trim().is_empty() {
                obj.insert("reasoning_content".to_string(), json!(think));
            }
            let calls = std::mem::take(&mut self.tool_calls);
            if !calls.is_empty() {
                let arr: Vec<Value> = calls
                    .into_iter()
                    .map(|c| {
                        let args = if c.arguments.trim().is_empty() {
                            "{}".to_string()
                        } else {
                            c.arguments
                        };
                        json!({
                            "id": c.id,
                            "type": "function",
                            "function": { "name": c.name, "arguments": args }
                        })
                    })
                    .collect();
                obj.insert("tool_calls".to_string(), Value::Array(arr));
            }
        }
        out.push(msg);
    }
}

fn detect_target_scope(content: &str, target_line: i64) -> String {
    if target_line <= 0 {
        return String::new();
    }
    let Some(line) = content.lines().nth((target_line - 1) as usize) else {
        return String::new();
    };
    let Ok(row) = serde_json::from_str::<Value>(line.trim()) else {
        return String::new();
    };
    let mut scope = String::new();
    let _ = unwrap_wire_event(&row, 0, &mut scope);
    scope
}

fn push_content_part(acc: &mut AssistantAcc, part: &Value) {
    let kind = part
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    match kind.as_str() {
        "think" | "thinking" | "reasoning" => {
            if let Some(t) = part
                .get("think")
                .or_else(|| part.get("thinking"))
                .or_else(|| part.get("text"))
                .or_else(|| part.get("content"))
                .and_then(Value::as_str)
            {
                acc.thinking.push_str(t);
            }
        }
        "text" | "" => {
            if let Some(t) = part
                .get("text")
                .or_else(|| part.get("content"))
                .and_then(Value::as_str)
            {
                acc.text.push_str(t);
            }
        }
        _ => {}
    }
}

fn extract_tool_result_content(payload: &Value) -> String {
    if let Some(rv) = payload
        .get("return_value")
        .or_else(|| payload.get("returnValue"))
    {
        if let Some(out) = rv.get("output") {
            let text = extract_text_from_value(out);
            if !text.trim().is_empty() {
                return text;
            }
            if !out.is_null() && !out.is_string() {
                return out.to_string();
            }
        }
        if let Some(msg) = rv.get("message").and_then(Value::as_str) {
            if !msg.trim().is_empty() {
                return msg.to_string();
            }
        }
    }
    for key in ["output", "result", "content", "text", "message"] {
        if let Some(v) = payload.get(key) {
            let text = extract_text_from_value(v);
            if !text.trim().is_empty() {
                return text;
            }
            if !v.is_null() && !v.is_string() {
                return v.to_string();
            }
        }
    }
    String::new()
}

fn normalize_message_object(msg: &Value) -> Option<Value> {
    let role = msg.get("role").and_then(Value::as_str).unwrap_or("").trim();
    if role.is_empty() || role.starts_with('_') {
        return None;
    }
    match role {
        "user" | "system" => {
            let text = msg
                .get("content")
                .map(extract_text_from_value)
                .unwrap_or_default();
            if text.trim().is_empty() {
                return None;
            }
            Some(json!({ "role": role, "content": text }))
        }
        "tool" => {
            let text = msg
                .get("content")
                .map(extract_text_from_value)
                .unwrap_or_default();
            let mut out = json!({ "role": "tool", "content": text });
            if let Some(cid) = str_field(msg, &["tool_call_id", "toolCallId", "call_id"]) {
                out["tool_call_id"] = json!(cid);
            }
            Some(out)
        }
        "assistant" => {
            let mut acc = AssistantAcc::default();
            if let Some(r) = msg
                .get("reasoning_content")
                .or_else(|| msg.get("reasoningContent"))
                .and_then(Value::as_str)
            {
                acc.thinking.push_str(r);
            }
            if let Some(c) = msg.get("content") {
                if let Some(s) = c.as_str() {
                    acc.text.push_str(s);
                } else if let Some(arr) = c.as_array() {
                    for part in arr {
                        push_content_part(&mut acc, part);
                    }
                }
            }
            if let Some(calls) = msg
                .get("tool_calls")
                .or_else(|| msg.get("toolCalls"))
                .and_then(Value::as_array)
            {
                for call in calls {
                    let id = str_field(call, &["id", "call_id"]).unwrap_or("call").to_string();
                    let func = call.get("function").unwrap_or(call);
                    let name = str_field(func, &["name"]).unwrap_or("tool").to_string();
                    let args = match func.get("arguments").or_else(|| call.get("input")) {
                        Some(Value::String(s)) => s.clone(),
                        Some(other) if !other.is_null() => other.to_string(),
                        _ => "{}".to_string(),
                    };
                    acc.tool_calls.push(ToolCallAcc {
                        id,
                        name,
                        arguments: args,
                    });
                }
            }
            let mut tmp = Vec::new();
            acc.flush(&mut tmp);
            tmp.into_iter().next()
        }
        _ => None,
    }
}

pub fn parse_wire_preview(content: &str, target_line: i64) -> Vec<Value> {
    let target_scope = detect_target_scope(content, target_line);
    let mut messages: Vec<Value> = Vec::new();
    let mut acc = AssistantAcc::default();

    for (idx, line) in content.lines().enumerate() {
        let line_no = (idx + 1) as i64;
        if target_line > 0 && line_no > target_line {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(row) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };

        let mut scope = String::new();
        let Some((ev_type, _event_obj, payload)) = unwrap_wire_event(&row, 0, &mut scope) else {
            continue;
        };
        if scope != target_scope {
            continue;
        }

        match ev_type {
            "TurnBegin" | "turn.begin" | "turn.prompt" | "turn.started" => {
                acc.flush(&mut messages);
                let is_user_origin = payload
                    .pointer("/origin/kind")
                    .and_then(Value::as_str)
                    .map_or(true, |k| k.eq_ignore_ascii_case("user"));
                if is_user_origin {
                    for key in ["user_input", "userInput", "prompt", "input", "text", "content", "message"] {
                        if let Some(v) = payload.get(key) {
                            let text = extract_text_from_value(v);
                            if !text.trim().is_empty() {
                                messages.push(json!({ "role": "user", "content": text }));
                                break;
                            }
                        }
                    }
                }
            }
            "StepBegin" | "step.begin" | "step.started" => {
                acc.flush(&mut messages);
            }
            "ContentPart" | "content.part" => {
                let part = payload.get("part").filter(|v| v.is_object()).unwrap_or(payload);
                push_content_part(&mut acc, part);
            }
            "ToolCall" | "tool.call" => {
                let id = str_field(payload, &["id", "call_id", "tool_call_id", "toolCallId"])
                    .unwrap_or("call")
                    .to_string();
                let func = payload.get("function").unwrap_or(payload);
                let name = str_field(func, &["name", "toolName", "tool_name"])
                    .unwrap_or("tool")
                    .to_string();
                let args = match func
                    .get("arguments")
                    .or_else(|| payload.get("arguments"))
                    .or_else(|| payload.get("input"))
                {
                    Some(Value::String(s)) => s.clone(),
                    Some(other) if !other.is_null() => other.to_string(),
                    _ => String::new(),
                };
                acc.tool_calls.push(ToolCallAcc {
                    id,
                    name,
                    arguments: args,
                });
            }
            "ToolCallPart" | "tool.call.part" => {
                if let Some(delta) = payload
                    .get("arguments_part")
                    .or_else(|| payload.get("argumentsPart"))
                    .or_else(|| payload.get("delta"))
                    .and_then(Value::as_str)
                {
                    if let Some(last) = acc.tool_calls.last_mut() {
                        last.arguments.push_str(delta);
                    }
                }
            }
            "ToolResult" | "tool.result" => {
                acc.flush(&mut messages);
                let call_id = str_field(payload, &["tool_call_id", "toolCallId", "call_id"])
                    .unwrap_or("");
                let out = extract_tool_result_content(payload);
                let mut msg = json!({ "role": "tool", "content": out });
                if !call_id.is_empty() {
                    msg["tool_call_id"] = json!(call_id);
                }
                messages.push(msg);
            }
            "context.append_message" | "message.append" | "assistant.message" => {
                acc.flush(&mut messages);
                let target = payload
                    .get("message")
                    .filter(|v| v.is_object())
                    .unwrap_or(payload);
                if let Some(norm) = normalize_message_object(target) {
                    let is_dup = messages.last().is_some_and(|prev| prev == &norm);
                    if !is_dup {
                        messages.push(norm);
                    }
                }
            }
            _ => {}
        }
    }

    acc.flush(&mut messages);
    messages
}

pub fn parse_context_preview(content: &str, target_line: i64) -> Vec<Value> {
    let mut messages = Vec::new();
    for (idx, line) in content.lines().enumerate() {
        let line_no = (idx + 1) as i64;
        if target_line > 0 && line_no > target_line {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(row) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        if let Some(norm) = normalize_message_object(&row) {
            messages.push(norm);
        }
    }
    messages
}

fn read_preview_file(path: &str) -> Result<(String, bool)> {
    let stat = fs::stat(path).map_err(|_| Error::new("无法访问 Kimi CLI 会话文件"))?;
    if !stat.exists || !stat.is_file {
        return Err(Error::new("本机 Kimi CLI 会话文件已被清理或移动"));
    }
    if stat.size_bytes as u64 > MAX_PREVIEW_BYTES {
        let (mut text, _, truncated) = fs::read_text_range(path, 0, MAX_PREVIEW_BYTES)
            .map_err(|_| Error::new("读取本机对话原文失败"))?;
        if truncated {
            if let Some(pos) = text.rfind('\n') {
                text.truncate(pos);
            }
        }
        Ok((text, true))
    } else {
        let text = fs::read_text(path, MAX_PREVIEW_BYTES)
            .map_err(|_| Error::new("读取本机对话原文失败"))?;
        Ok((text, false))
    }
}

fn split_preview_messages(messages: Vec<Value>) -> Result<(String, String)> {
    if messages.is_empty() {
        return Err(Error::new("该对话文件中暂无可展示的问答记录"));
    }
    let response_pos = messages
        .iter()
        .rposition(|m| m["role"].as_str() == Some("assistant"));
    let mut req_messages = Vec::new();
    let mut response_msg = None;
    for (idx, msg) in messages.into_iter().enumerate() {
        if Some(idx) == response_pos {
            response_msg = Some(msg);
            continue;
        }
        req_messages.push(msg);
    }
    let req_json = json!({ "messages": req_messages });
    let resp_json = response_msg
        .map(|msg| json!({ "choices": [{ "index": 0, "message": msg }] }))
        .unwrap_or_else(|| json!({ "choices": [] }));
    Ok((req_json.to_string(), resp_json.to_string()))
}

pub fn preview(input: PreviewInput) -> Result<PreviewOutput> {
    let path = input.reference.transcript_path.trim().to_string();
    if path.is_empty() {
        return Err(Error::new("该记录缺少本机对话文件路径"));
    }

    let (content, mut truncated) = read_preview_file(&path)?;
    let target_line = input.reference.step_index;
    let is_context = file_name(&path).eq_ignore_ascii_case("context.jsonl");

    let mut source_file = path.clone();
    let mut messages = if is_context {
        parse_context_preview(&content, target_line)
    } else {
        parse_wire_preview(&content, target_line)
    };

    // 若 wire.jsonl 未记录正文（如精简遥测日志），尝试回落到同目录 context.jsonl
    if messages.is_empty() && !is_context {
        if let Some(parent) = parent_path(&path) {
            let companion = join_path(&parent, "context.jsonl");
            if let Ok((ctx_text, ctx_trunc)) = read_preview_file(&companion) {
                let ctx_msgs = parse_context_preview(&ctx_text, 0);
                if !ctx_msgs.is_empty() {
                    messages = ctx_msgs;
                    truncated = ctx_trunc;
                    source_file = companion;
                }
            }
        }
    }

    let (request_body, response_body) = split_preview_messages(messages)?;
    Ok(PreviewOutput {
        request_body,
        response_body,
        truncated,
        source_file,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn previews_kimi_cli_wire_with_streaming_parts_and_tool_calls() {
        let wire = r#"{"type":"metadata","protocol_version":"1.3"}
{"timestamp":1770983420.1,"message":{"type":"TurnBegin","payload":{"user_input":"查看当前目录文件"}}}
{"timestamp":1770983420.2,"message":{"type":"StepBegin","payload":{"n":1}}}
{"timestamp":1770983420.5,"message":{"type":"ContentPart","payload":{"type":"think","think":"先运行 "}}}
{"timestamp":1770983420.6,"message":{"type":"ContentPart","payload":{"type":"think","think":"ls 命令"}}}
{"timestamp":1770983421.0,"message":{"type":"ToolCall","payload":{"id":"call_1","type":"function","function":{"name":"shell","arguments":"{\"cmd\":"}}}}
{"timestamp":1770983421.1,"message":{"type":"ToolCallPart","payload":{"arguments_part":"\"ls\"}"}}}
{"timestamp":1770983421.5,"message":{"type":"StatusUpdate","payload":{"token_usage":{"input_other":100,"output":30},"message_id":"m1"}}}
{"timestamp":1770983422.0,"message":{"type":"ToolResult","payload":{"tool_call_id":"call_1","return_value":{"is_error":false,"output":"Cargo.toml\nsrc"}}}}
{"timestamp":1770983422.1,"message":{"type":"StepBegin","payload":{"n":2}}}
{"timestamp":1770983422.5,"message":{"type":"ContentPart","payload":{"type":"text","text":"目录包含 "}}}
{"timestamp":1770983422.6,"message":{"type":"ContentPart","payload":{"type":"text","text":"Cargo.toml 和 src。"}}}
{"timestamp":1770983423.0,"message":{"type":"StatusUpdate","payload":{"token_usage":{"input_other":150,"output":20},"message_id":"m2"}}}
"#;

        // 预览第 1 步（行 8）
        let msgs_step1 = parse_wire_preview(wire, 8);
        assert_eq!(msgs_step1.len(), 2);
        let (req1, resp1) = split_preview_messages(msgs_step1).unwrap();
        let req1_v: Value = serde_json::from_str(&req1).unwrap();
        let resp1_v: Value = serde_json::from_str(&resp1).unwrap();
        assert_eq!(req1_v["messages"][0]["content"], "查看当前目录文件");
        assert_eq!(
            resp1_v["choices"][0]["message"]["reasoning_content"],
            "先运行 ls 命令"
        );
        assert_eq!(
            resp1_v["choices"][0]["message"]["tool_calls"][0]["function"]["arguments"],
            "{\"cmd\":\"ls\"}"
        );

        // 预览第 2 步（行 13）
        let msgs_step2 = parse_wire_preview(wire, 13);
        assert_eq!(msgs_step2.len(), 4);
        let (req2, resp2) = split_preview_messages(msgs_step2).unwrap();
        let req2_v: Value = serde_json::from_str(&req2).unwrap();
        let resp2_v: Value = serde_json::from_str(&resp2).unwrap();
        assert_eq!(req2_v["messages"].as_array().unwrap().len(), 3);
        assert_eq!(req2_v["messages"][2]["role"], "tool");
        assert_eq!(req2_v["messages"][2]["content"], "Cargo.toml\nsrc");
        assert_eq!(
            resp2_v["choices"][0]["message"]["content"],
            "目录包含 Cargo.toml 和 src。"
        );
    }

    #[test]
    fn previews_modern_kimi_code_loop_events() {
        let wire = r#"{"type":"turn.begin","timestamp":"2026-03-15T10:00:00Z","origin":{"kind":"user"},"prompt":"你好"}
{"type":"context.append_loop_event","event":{"type":"content.part","part":{"type":"think","think":"打招呼"}}}
{"type":"context.append_loop_event","event":{"type":"content.part","part":{"type":"text","text":"你好！有什么可以帮你？"}}}
{"type":"usage.record","model":"kimi-code/kimi-for-coding","usage":{"inputOther":10,"output":12},"usageScope":"turn"}
"#;
        let msgs = parse_wire_preview(wire, 4);
        let (req, resp) = split_preview_messages(msgs).unwrap();
        let req_v: Value = serde_json::from_str(&req).unwrap();
        let resp_v: Value = serde_json::from_str(&resp).unwrap();
        assert_eq!(req_v["messages"][0]["content"], "你好");
        assert_eq!(resp_v["choices"][0]["message"]["reasoning_content"], "打招呼");
        assert_eq!(
            resp_v["choices"][0]["message"]["content"],
            "你好！有什么可以帮你？"
        );
    }

    #[test]
    fn previews_context_jsonl_ignoring_internal_markers() {
        let ctx = r#"{"role":"user","content":"1+1=?"}
{"role":"assistant","content":[{"type":"think","think":"简单加法"},{"type":"text","text":"等于 2"}]}
{"role":"_usage","token_count":100}
{"role":"_checkpoint","id":0}
"#;
        let msgs = parse_context_preview(ctx, 3);
        let (req, resp) = split_preview_messages(msgs).unwrap();
        let req_v: Value = serde_json::from_str(&req).unwrap();
        let resp_v: Value = serde_json::from_str(&resp).unwrap();
        assert_eq!(req_v["messages"][0]["content"], "1+1=?");
        assert_eq!(resp_v["choices"][0]["message"]["reasoning_content"], "简单加法");
        assert_eq!(resp_v["choices"][0]["message"]["content"], "等于 2");
    }
}
