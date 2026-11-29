//! Codex 按需对话原文实时预览（还原 user_message / agent_message / tool_calls / reasoning，不落库）。

use agent2api_collector_sdk::{
    fs,
    types::{PreviewInput, PreviewOutput},
    Error, Result,
};
use serde_json::{json, Value};

const MAX_PREVIEW_BYTES: u64 = 16 * 1024 * 1024;

fn extract_content_text(content: Option<&Value>) -> String {
    let Some(v) = content else {
        return String::new();
    };
    if let Some(s) = v.as_str() {
        return s.to_string();
    }
    let Some(arr) = v.as_array() else {
        return String::new();
    };
    let mut parts = Vec::new();
    for item in arr {
        if let Some(s) = item.as_str() {
            parts.push(s.to_string());
        } else if let Some(t) = item.get("text").and_then(Value::as_str) {
            if !t.trim().is_empty() {
                parts.push(t.to_string());
            }
        }
    }
    parts.join("\n")
}

pub fn preview(input: PreviewInput) -> Result<PreviewOutput> {
    let path = input.reference.transcript_path.trim().to_string();
    if path.is_empty() {
        return Err(Error::new("该记录缺少本机对话文件路径"));
    }
    let stat = fs::stat(&path).map_err(|_| Error::new("无法访问 Codex 会话文件"))?;
    if !stat.exists || !stat.is_file {
        return Err(Error::new("本机 Codex 会话文件已被清理或移动"));
    }
    if stat.size_bytes as u64 > MAX_PREVIEW_BYTES {
        return Err(Error::new("本机对话原文超过 16 MB 预览保护上限"));
    }
    let content = fs::read_text(&path, MAX_PREVIEW_BYTES)
        .map_err(|_| Error::new("读取本机对话原文失败"))?;

    let target_line = input.reference.step_index;
    let mut messages: Vec<Value> = Vec::new();
    let mut pending_reasoning: Vec<String> = Vec::new();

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
        let row_type = row.get("type").and_then(Value::as_str).unwrap_or("");
        let payload = row.get("payload").unwrap_or(&Value::Null);

        match row_type {
            "event_msg" => {
                let ev = payload.get("type").and_then(Value::as_str).unwrap_or("");
                match ev {
                    "user_message" => {
                        let text = payload
                            .get("message")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .trim();
                        if !text.is_empty() {
                            messages.push(json!({ "role": "user", "content": text }));
                        }
                    }
                    "agent_reasoning" => {
                        if let Some(t) = payload
                            .get("text")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            pending_reasoning.push(t.to_string());
                        }
                    }
                    "agent_message" => {
                        let text = payload
                            .get("message")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        let mut msg = json!({ "role": "assistant", "content": text });
                        if !pending_reasoning.is_empty() {
                            msg["reasoning_content"] =
                                json!(std::mem::take(&mut pending_reasoning).join("\n"));
                        }
                        messages.push(msg);
                    }
                    _ => {}
                }
            }
            "response_item" => {
                let ptype = payload.get("type").and_then(Value::as_str).unwrap_or("");
                match ptype {
                    "reasoning" => {
                        if let Some(arr) = payload.get("summary").and_then(Value::as_array) {
                            for item in arr {
                                if let Some(t) = item
                                    .get("text")
                                    .and_then(Value::as_str)
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                {
                                    pending_reasoning.push(t.to_string());
                                }
                            }
                        }
                    }
                    "function_call" | "custom_tool_call" => {
                        let call_id = payload
                            .get("call_id")
                            .and_then(Value::as_str)
                            .unwrap_or("call");
                        let name = payload
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or("tool");
                        let args = match payload.get("arguments").or_else(|| payload.get("input")) {
                            Some(Value::String(s)) => s.clone(),
                            Some(other) if !other.is_null() => other.to_string(),
                            _ => "{}".to_string(),
                        };
                        let mut msg = json!({
                            "role": "assistant",
                            "content": "",
                            "tool_calls": [{
                                "id": call_id,
                                "type": "function",
                                "function": { "name": name, "arguments": args }
                            }]
                        });
                        if !pending_reasoning.is_empty() {
                            msg["reasoning_content"] =
                                json!(std::mem::take(&mut pending_reasoning).join("\n"));
                        }
                        messages.push(msg);
                    }
                    "function_call_output" | "custom_tool_call_output" => {
                        let call_id = payload
                            .get("call_id")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        let out = match payload.get("output") {
                            Some(Value::String(s)) => s.clone(),
                            Some(other) if !other.is_null() => other.to_string(),
                            _ => String::new(),
                        };
                        let mut msg = json!({ "role": "tool", "content": out });
                        if !call_id.is_empty() {
                            msg["tool_call_id"] = json!(call_id);
                        }
                        messages.push(msg);
                    }
                    "message" => {
                        // 仅当 event_msg 未记录过同文本时兜底 assistant 回复（避免与 agent_message 重复）
                        let role = payload.get("role").and_then(Value::as_str).unwrap_or("");
                        if role == "assistant" {
                            let text = extract_content_text(payload.get("content"));
                            let already = messages.last().is_some_and(|m| {
                                m["role"].as_str() == Some("assistant")
                                    && m["content"].as_str() == Some(text.as_str())
                            });
                            if !text.trim().is_empty() && !already {
                                let mut msg = json!({ "role": "assistant", "content": text });
                                if !pending_reasoning.is_empty() {
                                    msg["reasoning_content"] =
                                        json!(std::mem::take(&mut pending_reasoning).join("\n"));
                                }
                                messages.push(msg);
                            }
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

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

    Ok(PreviewOutput {
        request_body: req_json.to_string(),
        response_body: resp_json.to_string(),
        truncated: false,
        source_file: path,
    })
}
