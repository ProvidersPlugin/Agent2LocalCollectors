//! Claude Code 按需对话原文实时预览（支持 thinking / tool_use / tool_result 还原，不落库）。

use std::collections::HashMap;

use agent2api_collector_sdk::{
    fs,
    types::{PreviewInput, PreviewOutput},
    Error, Result,
};
use serde_json::{json, Value};

const MAX_PREVIEW_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Default)]
struct AssistantAcc {
    text_parts: Vec<String>,
    thinking_parts: Vec<String>,
    tool_calls: Vec<Value>,
}

fn push_assistant_blocks(acc: &mut AssistantAcc, content: &Value) {
    if let Some(s) = content.as_str() {
        if !s.trim().is_empty() {
            acc.text_parts.push(s.to_string());
        }
        return;
    }
    let Some(arr) = content.as_array() else {
        return;
    };
    for block in arr {
        let kind = block.get("type").and_then(Value::as_str).unwrap_or("");
        match kind {
            "text" => {
                if let Some(t) = block.get("text").and_then(Value::as_str) {
                    if !t.trim().is_empty() {
                        acc.text_parts.push(t.to_string());
                    }
                }
            }
            "thinking" => {
                if let Some(t) = block.get("thinking").and_then(Value::as_str) {
                    if !t.trim().is_empty() {
                        acc.thinking_parts.push(t.to_string());
                    }
                }
            }
            "tool_use" => {
                let id = block
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("call")
                    .to_string();
                let name = block
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("tool")
                    .to_string();
                let args = match block.get("input") {
                    Some(Value::String(s)) => s.clone(),
                    Some(other) if !other.is_null() => other.to_string(),
                    _ => "{}".to_string(),
                };
                acc.tool_calls.push(json!({
                    "id": id,
                    "type": "function",
                    "function": { "name": name, "arguments": args }
                }));
            }
            _ => {}
        }
    }
}

fn finish_assistant(acc: &AssistantAcc) -> Value {
    let mut msg = json!({
        "role": "assistant",
        "content": acc.text_parts.join("\n"),
    });
    if let Some(obj) = msg.as_object_mut() {
        if !acc.thinking_parts.is_empty() {
            obj.insert(
                "reasoning_content".to_string(),
                json!(acc.thinking_parts.join("\n")),
            );
        }
        if !acc.tool_calls.is_empty() {
            obj.insert("tool_calls".to_string(), Value::Array(acc.tool_calls.clone()));
        }
    }
    msg
}

fn tool_result_text(val: Option<&Value>) -> String {
    let Some(v) = val else {
        return String::new();
    };
    if let Some(s) = v.as_str() {
        return s.to_string();
    }
    if let Some(arr) = v.as_array() {
        let mut out = Vec::new();
        for item in arr {
            if let Some(t) = item.get("text").and_then(Value::as_str) {
                out.push(t.to_string());
            } else if let Some(s) = item.as_str() {
                out.push(s.to_string());
            }
        }
        return out.join("\n");
    }
    v.to_string()
}

pub fn preview(input: PreviewInput) -> Result<PreviewOutput> {
    let path = input.reference.transcript_path.trim().to_string();
    if path.is_empty() {
        return Err(Error::new("该记录缺少本机对话文件路径"));
    }
    let stat = fs::stat(&path).map_err(|_| Error::new("无法访问 Claude Code 会话文件"))?;
    if !stat.exists || !stat.is_file {
        return Err(Error::new("本机 Claude Code 会话文件已被清理或移动"));
    }
    if stat.size_bytes as u64 > MAX_PREVIEW_BYTES {
        return Err(Error::new("本机对话原文超过 16 MB 预览保护上限"));
    }
    let content = fs::read_text(&path, MAX_PREVIEW_BYTES)
        .map_err(|_| Error::new("读取本机对话原文失败"))?;

    let target_line = input.reference.step_index;
    let target_resp = input.reference.response_id.trim();

    enum Item {
        Direct(Value),
        Assistant(usize),
    }

    let mut order: Vec<Item> = Vec::new();
    let mut assistants: Vec<(String, AssistantAcc)> = Vec::new();
    let mut assistant_idx: HashMap<String, usize> = HashMap::new();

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
        let kind = row.get("type").and_then(Value::as_str).unwrap_or("");
        match kind {
            "user" => {
                let Some(msg) = row.get("message") else {
                    continue;
                };
                if let Some(s) = msg.get("content").and_then(Value::as_str) {
                    if !s.trim().is_empty() {
                        order.push(Item::Direct(json!({ "role": "user", "content": s })));
                    }
                } else if let Some(arr) = msg.get("content").and_then(Value::as_array) {
                    let mut user_texts = Vec::new();
                    for block in arr {
                        match block.get("type").and_then(Value::as_str).unwrap_or("") {
                            "text" => {
                                if let Some(t) = block.get("text").and_then(Value::as_str) {
                                    if !t.trim().is_empty() {
                                        user_texts.push(t.to_string());
                                    }
                                }
                            }
                            "tool_result" => {
                                let tid = block
                                    .get("tool_use_id")
                                    .and_then(Value::as_str)
                                    .unwrap_or("");
                                let txt = tool_result_text(block.get("content"));
                                let mut tmsg = json!({ "role": "tool", "content": txt });
                                if !tid.is_empty() {
                                    tmsg["tool_call_id"] = json!(tid);
                                }
                                order.push(Item::Direct(tmsg));
                            }
                            _ => {}
                        }
                    }
                    if !user_texts.is_empty() {
                        order.push(Item::Direct(json!({
                            "role": "user",
                            "content": user_texts.join("\n")
                        })));
                    }
                }
            }
            "assistant" => {
                let Some(msg) = row.get("message") else {
                    continue;
                };
                let msg_id = msg
                    .get("id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string)
                    .unwrap_or_else(|| format!("line:{line_no}"));
                let pos = if let Some(&existing) = assistant_idx.get(&msg_id) {
                    existing
                } else {
                    let next = assistants.len();
                    assistant_idx.insert(msg_id.clone(), next);
                    assistants.push((msg_id.clone(), AssistantAcc::default()));
                    order.push(Item::Assistant(next));
                    next
                };
                if let Some(c) = msg.get("content") {
                    push_assistant_blocks(&mut assistants[pos].1, c);
                }
            }
            _ => {}
        }
    }

    let mut flat: Vec<(bool, String, Value)> = Vec::new();
    for item in order {
        match item {
            Item::Direct(v) => flat.push((false, String::new(), v)),
            Item::Assistant(i) => {
                let (ref id, ref acc) = assistants[i];
                flat.push((true, id.clone(), finish_assistant(acc)));
            }
        }
    }
    if flat.is_empty() {
        return Err(Error::new("该对话文件中暂无可展示的问答记录"));
    }

    let response_pos = if !target_resp.is_empty() {
        flat.iter()
            .rposition(|(is_asst, id, _)| *is_asst && id == target_resp)
            .or_else(|| flat.iter().rposition(|(is_asst, _, _)| *is_asst))
    } else {
        flat.iter().rposition(|(is_asst, _, _)| *is_asst)
    };

    let mut req_messages = Vec::new();
    let mut response_msg = None;
    for (idx, (_, _, val)) in flat.into_iter().enumerate() {
        if Some(idx) == response_pos {
            response_msg = Some(val);
            continue;
        }
        req_messages.push(val);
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
