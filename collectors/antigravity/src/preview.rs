//! Antigravity 按需对话原文实时预览（不落库）。

use agent2api_collector_sdk::{
    fs, parent_path,
    types::{LocalDirectRef, PreviewInput, PreviewOutput},
    Error, Result,
};
use serde_json::{json, Value};

use crate::scanner::find_transcript_path;

const MAX_PREVIEW_BYTES: u64 = 16 * 1024 * 1024;

fn resolve_transcript_path(reference: &LocalDirectRef) -> Option<String> {
    if !reference.transcript_path.trim().is_empty() {
        if fs::stat(&reference.transcript_path)
            .ok()
            .is_some_and(|s| s.exists && s.is_file)
        {
            return Some(reference.transcript_path.clone());
        }
    }
    if !reference.db_path.trim().is_empty() && !reference.conversation_id.trim().is_empty() {
        if let Some(conv_dir) = parent_path(&reference.db_path) {
            if let Some(root) = parent_path(&conv_dir) {
                if let Some(found) = find_transcript_path(&root, &reference.conversation_id) {
                    return Some(found);
                }
            }
        }
    }
    None
}

fn extract_text(val: Option<&Value>) -> String {
    let Some(v) = val else {
        return String::new();
    };
    if let Some(s) = v.as_str() {
        return s.to_string();
    }
    if let Some(arr) = v.as_array() {
        let mut parts = Vec::new();
        for item in arr {
            if let Some(text) = item.as_str() {
                parts.push(text.to_string());
            } else if let Some(text) = item.get("text").and_then(Value::as_str) {
                parts.push(text.to_string());
            } else if let Some(text) = item.get("content").and_then(Value::as_str) {
                parts.push(text.to_string());
            }
        }
        return parts.join("\n");
    }
    String::new()
}

fn normalize_tool_calls(raw: Option<&Value>) -> Option<Vec<Value>> {
    let arr = raw?.as_array()?;
    if arr.is_empty() {
        return None;
    }
    let mut out = Vec::with_capacity(arr.len());
    for (idx, item) in arr.iter().enumerate() {
        let id = item
            .get("id")
            .or_else(|| item.get("call_id"))
            .and_then(Value::as_str)
            .map(ToString::to_string)
            .unwrap_or_else(|| format!("call_{idx}"));

        let (name, args_val) = if let Some(func) = item.get("function") {
            let name = func
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("tool")
                .to_string();
            (name, func.get("arguments"))
        } else {
            let name = item
                .get("name")
                .or_else(|| item.get("tool_name"))
                .and_then(Value::as_str)
                .unwrap_or("tool")
                .to_string();
            let args = item
                .get("arguments")
                .or_else(|| item.get("args_json"))
                .or_else(|| item.get("input"));
            (name, args)
        };

        let arguments = match args_val {
            Some(Value::String(s)) => s.clone(),
            Some(other) if !other.is_null() => other.to_string(),
            _ => "{}".to_string(),
        };

        out.push(json!({
            "id": id,
            "type": "function",
            "function": { "name": name, "arguments": arguments }
        }));
    }
    (!out.is_empty()).then_some(out)
}

fn build_assistant_message(row: &Value) -> Value {
    let content = extract_text(row.get("content"));
    let reasoning = extract_text(row.get("thinking").or_else(|| row.get("reasoning")));
    let tool_calls = normalize_tool_calls(row.get("tool_calls"));
    let mut msg = json!({ "role": "assistant", "content": content });
    if let Some(obj) = msg.as_object_mut() {
        if !reasoning.trim().is_empty() {
            obj.insert("reasoning_content".to_string(), json!(reasoning));
        }
        if let Some(calls) = tool_calls {
            obj.insert("tool_calls".to_string(), Value::Array(calls));
        }
    }
    msg
}

pub fn preview(input: PreviewInput) -> Result<PreviewOutput> {
    let path = resolve_transcript_path(&input.reference).ok_or_else(|| {
        Error::new("未找到本机对话原文文件（可能已被清理、移动或该版本未生成明文记录）")
    })?;
    let stat = fs::stat(&path).map_err(|_| Error::new("无法访问本机对话原文文件"))?;
    if !stat.exists || !stat.is_file {
        return Err(Error::new("本机对话原文文件不存在"));
    }
    if stat.size_bytes as u64 > MAX_PREVIEW_BYTES {
        return Err(Error::new("本机对话原文超过 16 MB 预览保护上限"));
    }
    let content = fs::read_text(&path, MAX_PREVIEW_BYTES)
        .map_err(|_| Error::new("读取本机对话原文失败"))?;

    struct ParsedRow {
        step_index: Option<i64>,
        role_kind: &'static str,
        raw: Value,
    }

    let mut rows = Vec::new();
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(raw) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let step_index = raw.get("step_index").and_then(Value::as_i64);
        let kind = raw.get("type").and_then(Value::as_str).unwrap_or("");
        let source = raw.get("source").and_then(Value::as_str).unwrap_or("");
        let role_kind = if kind.contains("USER_INPUT") || source == "user" {
            "user"
        } else if kind.contains("PLANNER_RESPONSE") || source == "assistant" {
            "assistant"
        } else if kind.contains("TOOL_RESULT") || source == "tool" {
            "tool"
        } else {
            continue;
        };
        rows.push(ParsedRow {
            step_index,
            role_kind,
            raw,
        });
    }
    if rows.is_empty() {
        return Err(Error::new("该对话文件中暂无可展示的问答记录"));
    }

    let target_step = input.reference.step_index;
    let has_step_numbers = rows.iter().any(|r| r.step_index.is_some());
    let mut selected: Vec<&ParsedRow> = if has_step_numbers && target_step >= 0 {
        rows.iter()
            .filter(|r| r.step_index.unwrap_or(i64::MAX) <= target_step)
            .collect()
    } else {
        rows.iter().collect()
    };
    if selected.is_empty() {
        selected = rows.iter().collect();
    }

    let response_pos = selected.iter().rposition(|r| r.role_kind == "assistant");
    let mut req_messages = Vec::new();
    let mut response_msg = None;

    for (idx, item) in selected.iter().enumerate() {
        if Some(idx) == response_pos {
            response_msg = Some(build_assistant_message(&item.raw));
            continue;
        }
        match item.role_kind {
            "user" => {
                let text = extract_text(item.raw.get("content"));
                if !text.trim().is_empty() {
                    req_messages.push(json!({ "role": "user", "content": text }));
                }
            }
            "assistant" => req_messages.push(build_assistant_message(&item.raw)),
            "tool" => {
                let text = extract_text(item.raw.get("content"));
                let tool_call_id = item
                    .raw
                    .get("tool_call_id")
                    .or_else(|| item.raw.get("call_id"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let mut msg = json!({ "role": "tool", "content": text });
                if !tool_call_id.is_empty() {
                    if let Some(obj) = msg.as_object_mut() {
                        obj.insert("tool_call_id".to_string(), json!(tool_call_id));
                    }
                }
                req_messages.push(msg);
            }
            _ => {}
        }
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
