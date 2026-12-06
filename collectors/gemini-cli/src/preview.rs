//! Gemini CLI 按需对话原文实时预览（还原 user / assistant / reasoning_content / tool_calls / tool 结果，不落库）。

use agent2api_collector_sdk::{
    file_stem, fs,
    types::{PreviewInput, PreviewOutput},
    Error, Result,
};
use serde_json::{json, Value};

use crate::parser::{parse_session_text, MessageRole, ParsedMessage};

const MAX_PREVIEW_BYTES: u64 = 16 * 1024 * 1024;
const MAX_PREVIEW_BODY_BYTES: usize = 2 * 1024 * 1024;

fn build_assistant_value(msg: &ParsedMessage) -> Value {
    let mut obj = json!({
        "role": "assistant",
        "content": msg.content,
    });
    if let Some(map) = obj.as_object_mut() {
        if !msg.thoughts.is_empty() {
            map.insert(
                "reasoning_content".to_string(),
                json!(msg.thoughts.join("\n\n")),
            );
        }
        if !msg.tool_calls.is_empty() {
            let calls: Vec<Value> = msg
                .tool_calls
                .iter()
                .map(|c| {
                    json!({
                        "id": c.id,
                        "type": "function",
                        "function": {
                            "name": c.name,
                            "arguments": c.args,
                        }
                    })
                })
                .collect();
            map.insert("tool_calls".to_string(), Value::Array(calls));
        }
    }
    obj
}

fn locate_target_index(
    messages: &[ParsedMessage],
    target_step: i64,
    target_resp: &str,
) -> Option<usize> {
    if !target_resp.is_empty() {
        if let Some(pos) = messages
            .iter()
            .rposition(|m| m.role == MessageRole::Gemini && m.id == target_resp)
        {
            return Some(pos);
        }
        if let Some(pos) = messages.iter().rposition(|m| m.id == target_resp) {
            return Some(pos);
        }
    }
    if target_step > 0 {
        let idx = (target_step - 1) as usize;
        if let Some(msg) = messages.get(idx) {
            if msg.role == MessageRole::Gemini {
                return Some(idx);
            }
            if let Some(pos) = messages[..=idx]
                .iter()
                .rposition(|m| m.role == MessageRole::Gemini)
            {
                return Some(pos);
            }
        }
    }
    messages
        .iter()
        .rposition(|m| m.role == MessageRole::Gemini)
}

/// 纯逻辑预览构建（可供单元测试直接验证，无宿主依赖）。
pub fn build_preview_from_text(
    content: &str,
    source_path: &str,
    target_step: i64,
    target_resp: &str,
) -> Result<PreviewOutput> {
    let fallback_sid = file_stem(source_path);
    let session = parse_session_text(content, fallback_sid)
        .ok_or_else(|| Error::new("该对话文件中暂无可展示的问答记录"))?;

    let target_pos = locate_target_index(&session.messages, target_step, target_resp.trim());
    let slice_end = match target_pos {
        Some(pos) => pos + 1,
        None => session.messages.len(),
    };

    let mut req_messages: Vec<Value> = Vec::new();
    let mut response_msg: Option<Value> = None;

    for (idx, msg) in session.messages[..slice_end].iter().enumerate() {
        if Some(idx) == target_pos {
            response_msg = Some(build_assistant_value(msg));
            continue;
        }
        match msg.role {
            MessageRole::User => {
                if !msg.content.trim().is_empty() {
                    req_messages.push(json!({
                        "role": "user",
                        "content": msg.content,
                    }));
                }
            }
            MessageRole::Gemini => {
                if msg.content.trim().is_empty()
                    && msg.thoughts.is_empty()
                    && msg.tool_calls.is_empty()
                {
                    continue;
                }
                req_messages.push(build_assistant_value(msg));
                for call in &msg.tool_calls {
                    if !call.result.trim().is_empty() {
                        let mut tmsg = json!({
                            "role": "tool",
                            "content": call.result,
                        });
                        if !call.id.is_empty() {
                            tmsg["tool_call_id"] = json!(call.id);
                        }
                        req_messages.push(tmsg);
                    }
                }
            }
            MessageRole::Other => {}
        }
    }

    if req_messages.is_empty() && response_msg.is_none() {
        return Err(Error::new("该对话文件中暂无可展示的问答记录"));
    }

    // 若历史上下文过长，按 O(N) 从最新消息往前保留窗口，防止预览 JSON 超大
    let mut truncated = false;
    let total_bytes: usize = req_messages.iter().map(|m| m.to_string().len() + 1).sum();
    if total_bytes > MAX_PREVIEW_BODY_BYTES && req_messages.len() > 2 {
        let mut kept_rev: Vec<Value> = Vec::new();
        let mut used = 16usize;
        for msg in req_messages.into_iter().rev() {
            let cost = msg.to_string().len() + 1;
            if !kept_rev.is_empty() && used.saturating_add(cost) > MAX_PREVIEW_BODY_BYTES {
                truncated = true;
                break;
            }
            used = used.saturating_add(cost);
            kept_rev.push(msg);
        }
        kept_rev.reverse();
        req_messages = kept_rev;
    }

    let req_json = json!({ "messages": req_messages });
    let resp_json = response_msg
        .map(|msg| json!({ "choices": [{ "index": 0, "message": msg }] }))
        .unwrap_or_else(|| json!({ "choices": [] }));

    Ok(PreviewOutput {
        request_body: req_json.to_string(),
        response_body: resp_json.to_string(),
        truncated,
        source_file: source_path.to_string(),
    })
}

pub fn preview(input: PreviewInput) -> Result<PreviewOutput> {
    let path = input.reference.transcript_path.trim().to_string();
    if path.is_empty() {
        return Err(Error::new("该记录缺少本机对话文件路径"));
    }
    let stat = fs::stat(&path).map_err(|_| Error::new("无法访问 Gemini CLI 会话文件"))?;
    if !stat.exists || !stat.is_file {
        return Err(Error::new("本机 Gemini CLI 会话文件已被清理或移动"));
    }
    if stat.size_bytes as u64 > MAX_PREVIEW_BYTES {
        return Err(Error::new("本机对话原文超过 16 MB 预览保护上限"));
    }
    let content = fs::read_text(&path, MAX_PREVIEW_BYTES)
        .map_err(|_| Error::new("读取本机对话原文失败"))?;

    build_preview_from_text(
        &content,
        &path,
        input.reference.step_index,
        &input.reference.response_id,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn previews_specific_turn_with_prior_context_thoughts_and_tools() {
        let sample = r#"{
            "sessionId": "sess-prev",
            "messages": [
                {"id": "u1", "type": "user", "content": [{"text": "Read Cargo.toml"}]},
                {
                    "id": "g1",
                    "type": "gemini",
                    "model": "gemini-2.5-pro",
                    "content": "Checking Cargo.toml now.",
                    "thoughts": [{"subject": "Plan", "description": "Inspect package metadata"}],
                    "toolCalls": [
                        {
                            "id": "call-1",
                            "name": "read_file",
                            "args": {"path": "Cargo.toml"},
                            "result": [{"functionResponse": {"response": {"output": "[package]\nname = \"demo\""}}}]
                        }
                    ],
                    "tokens": {"input": 300, "output": 40, "cached": 0, "thoughts": 15, "total": 355}
                },
                {"id": "u2", "type": "user", "content": "What is the crate name?"},
                {
                    "id": "g2",
                    "type": "gemini",
                    "model": "gemini-2.5-pro",
                    "content": "The crate name is `demo`.",
                    "thoughts": ["Found name = \"demo\" in Cargo.toml."],
                    "tokens": {"input": 500, "output": 20, "cached": 300, "thoughts": 12, "total": 532}
                }
            ]
        }"#;

        // 预览第 1 轮（g1）：request 只包含 u1，response 为 g1（含 reasoning_content 与 tool_calls）
        let p1 = build_preview_from_text(sample, "session-prev.json", 2, "g1").unwrap();
        let req1: Value = serde_json::from_str(&p1.request_body).unwrap();
        let resp1: Value = serde_json::from_str(&p1.response_body).unwrap();
        assert_eq!(req1["messages"].as_array().unwrap().len(), 1);
        assert_eq!(req1["messages"][0]["role"], "user");
        assert_eq!(req1["messages"][0]["content"], "Read Cargo.toml");
        assert_eq!(resp1["choices"][0]["message"]["content"], "Checking Cargo.toml now.");
        assert!(resp1["choices"][0]["message"]["reasoning_content"]
            .as_str()
            .unwrap()
            .contains("Inspect package metadata"));
        assert_eq!(
            resp1["choices"][0]["message"]["tool_calls"][0]["function"]["name"],
            "read_file"
        );

        // 预览第 2 轮（g2）：request 包含 u1、g1、tool(call-1) 和 u2，response 为 g2
        let p2 = build_preview_from_text(sample, "session-prev.json", 4, "g2").unwrap();
        let req2: Value = serde_json::from_str(&p2.request_body).unwrap();
        let resp2: Value = serde_json::from_str(&p2.response_body).unwrap();
        let msgs2 = req2["messages"].as_array().unwrap();
        assert_eq!(msgs2.len(), 4);
        assert_eq!(msgs2[0]["role"], "user");
        assert_eq!(msgs2[1]["role"], "assistant");
        assert_eq!(msgs2[2]["role"], "tool");
        assert_eq!(msgs2[2]["tool_call_id"], "call-1");
        assert_eq!(msgs2[3]["role"], "user");
        assert_eq!(resp2["choices"][0]["message"]["content"], "The crate name is `demo`.");
        assert_eq!(
            resp2["choices"][0]["message"]["reasoning_content"],
            "Found name = \"demo\" in Cargo.toml."
        );
    }

    #[test]
    fn previews_jsonl_with_malformed_lines_and_handles_empty() {
        let jsonl = "\
{\"type\":\"session_metadata\",\"sessionId\":\"s-j\"}\n\
{bad line\n\
{\"type\":\"user\",\"id\":\"u1\",\"content\":\"Ping\"}\n\
{\"type\":\"gemini\",\"id\":\"g1\",\"content\":\"Pong\",\"tokens\":{\"input\":10,\"output\":5,\"total\":15}}\n";
        let out = build_preview_from_text(jsonl, "session-j.jsonl", 0, "g1").unwrap();
        let req: Value = serde_json::from_str(&out.request_body).unwrap();
        let resp: Value = serde_json::from_str(&out.response_body).unwrap();
        assert_eq!(req["messages"][0]["content"], "Ping");
        assert_eq!(resp["choices"][0]["message"]["content"], "Pong");

        assert!(build_preview_from_text("   \n", "empty.jsonl", 0, "").is_err());
    }
}
