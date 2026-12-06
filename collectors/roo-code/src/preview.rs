//! Roo Code 按需对话原文实时预览（优先读 `api_conversation_history.json`，缺失时回退 `ui_messages.json`，不落库）。

use agent2api_collector_sdk::{
    fs, join_path, parent_path,
    types::{PreviewInput, PreviewOutput},
    Error, Result,
};
use serde_json::{json, Value};

use crate::parser::parse_ts_ms;

const MAX_PREVIEW_FILE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_SINGLE_TEXT_CHARS: usize = 64 * 1024;
const MAX_TOTAL_PREVIEW_BYTES: usize = 2 * 1024 * 1024;

fn truncate_chars(text: &str, max_chars: usize, truncated: &mut bool) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    *truncated = true;
    let mut out: String = text.chars().take(max_chars).collect();
    out.push_str("\n…（内容过长已截断）");
    out
}

fn extract_tool_result_text(val: Option<&Value>, truncated: &mut bool) -> String {
    let Some(v) = val else {
        return String::new();
    };
    if let Some(s) = v.as_str() {
        return truncate_chars(s, MAX_SINGLE_TEXT_CHARS, truncated);
    }
    if let Some(arr) = v.as_array() {
        let mut parts = Vec::new();
        for item in arr {
            let kind = item.get("type").and_then(Value::as_str).unwrap_or("");
            if kind == "image" {
                parts.push("[image]".to_string());
            } else if let Some(t) = item.get("text").and_then(Value::as_str) {
                if !t.trim().is_empty() {
                    parts.push(truncate_chars(t, MAX_SINGLE_TEXT_CHARS, truncated));
                }
            } else if let Some(s) = item.as_str() {
                if !s.trim().is_empty() {
                    parts.push(truncate_chars(s, MAX_SINGLE_TEXT_CHARS, truncated));
                }
            }
        }
        return parts.join("\n");
    }
    truncate_chars(&v.to_string(), MAX_SINGLE_TEXT_CHARS, truncated)
}

fn extract_reasoning_details(val: Option<&Value>, out: &mut Vec<String>, truncated: &mut bool) {
    let Some(v) = val else {
        return;
    };
    if let Some(s) = v.as_str() {
        let trimmed = s.trim();
        if !trimmed.is_empty() {
            out.push(truncate_chars(trimmed, MAX_SINGLE_TEXT_CHARS, truncated));
        }
        return;
    }
    if let Some(arr) = v.as_array() {
        for item in arr {
            if let Some(s) = item.as_str() {
                let trimmed = s.trim();
                if !trimmed.is_empty() {
                    out.push(truncate_chars(trimmed, MAX_SINGLE_TEXT_CHARS, truncated));
                }
            } else if let Some(t) = item
                .get("text")
                .or_else(|| item.get("thinking"))
                .or_else(|| item.get("summary"))
                .and_then(Value::as_str)
            {
                let trimmed = t.trim();
                if !trimmed.is_empty() {
                    out.push(truncate_chars(trimmed, MAX_SINGLE_TEXT_CHARS, truncated));
                }
            }
        }
    }
}

fn convert_history_entry(entry: &Value, truncated: &mut bool) -> Vec<(bool, Option<i64>, Value)> {
    let role = entry.get("role").and_then(Value::as_str).unwrap_or("");
    let ts = parse_ts_ms(entry.get("ts"));
    let mut out = Vec::new();

    match role {
        "user" => {
            if let Some(s) = entry.get("content").and_then(Value::as_str) {
                if !s.trim().is_empty() {
                    out.push((
                        false,
                        ts,
                        json!({
                            "role": "user",
                            "content": truncate_chars(s, MAX_SINGLE_TEXT_CHARS, truncated)
                        }),
                    ));
                }
            } else if let Some(arr) = entry.get("content").and_then(Value::as_array) {
                let mut user_texts = Vec::new();
                for block in arr {
                    let btype = block.get("type").and_then(Value::as_str).unwrap_or("");
                    match btype {
                        "text" => {
                            if let Some(t) = block.get("text").and_then(Value::as_str) {
                                if !t.trim().is_empty() {
                                    user_texts.push(truncate_chars(
                                        t,
                                        MAX_SINGLE_TEXT_CHARS,
                                        truncated,
                                    ));
                                }
                            }
                        }
                        "image" | "image_url" => {
                            user_texts.push("[image]".to_string());
                        }
                        "tool_result" => {
                            let tid = block
                                .get("tool_use_id")
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            let txt = extract_tool_result_text(block.get("content"), truncated);
                            let mut tmsg = json!({ "role": "tool", "content": txt });
                            if !tid.is_empty() {
                                tmsg["tool_call_id"] = json!(tid);
                            }
                            out.push((false, ts, tmsg));
                        }
                        _ => {}
                    }
                }
                if !user_texts.is_empty() {
                    out.push((
                        false,
                        ts,
                        json!({ "role": "user", "content": user_texts.join("\n") }),
                    ));
                }
            }
        }
        "assistant" => {
            let mut text_parts = Vec::new();
            let mut thinking_parts = Vec::new();
            let mut tool_calls = Vec::new();

            extract_reasoning_details(entry.get("reasoning"), &mut thinking_parts, truncated);
            extract_reasoning_details(
                entry.get("reasoning_content"),
                &mut thinking_parts,
                truncated,
            );
            extract_reasoning_details(
                entry.get("reasoning_details"),
                &mut thinking_parts,
                truncated,
            );

            if let Some(s) = entry.get("content").and_then(Value::as_str) {
                if !s.trim().is_empty() {
                    text_parts.push(truncate_chars(s, MAX_SINGLE_TEXT_CHARS, truncated));
                }
            } else if let Some(arr) = entry.get("content").and_then(Value::as_array) {
                for block in arr {
                    let btype = block.get("type").and_then(Value::as_str).unwrap_or("");
                    match btype {
                        "text" => {
                            if let Some(t) = block.get("text").and_then(Value::as_str) {
                                if !t.trim().is_empty() {
                                    text_parts.push(truncate_chars(
                                        t,
                                        MAX_SINGLE_TEXT_CHARS,
                                        truncated,
                                    ));
                                }
                            }
                        }
                        "thinking" | "reasoning" => {
                            if let Some(t) = block
                                .get("thinking")
                                .or_else(|| block.get("text"))
                                .and_then(Value::as_str)
                            {
                                if !t.trim().is_empty() {
                                    thinking_parts.push(truncate_chars(
                                        t,
                                        MAX_SINGLE_TEXT_CHARS,
                                        truncated,
                                    ));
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
                            let args_raw = match block.get("input") {
                                Some(Value::String(s)) => s.clone(),
                                Some(other) if !other.is_null() => other.to_string(),
                                _ => "{}".to_string(),
                            };
                            let args = truncate_chars(&args_raw, MAX_SINGLE_TEXT_CHARS, truncated);
                            tool_calls.push(json!({
                                "id": id,
                                "type": "function",
                                "function": { "name": name, "arguments": args }
                            }));
                        }
                        _ => {}
                    }
                }
            }

            if !text_parts.is_empty() || !thinking_parts.is_empty() || !tool_calls.is_empty() {
                let mut msg = json!({
                    "role": "assistant",
                    "content": text_parts.join("\n"),
                });
                if !thinking_parts.is_empty() {
                    msg["reasoning_content"] = json!(thinking_parts.join("\n"));
                }
                if !tool_calls.is_empty() {
                    msg["tool_calls"] = Value::Array(tool_calls);
                }
                out.push((true, ts, msg));
            }
        }
        "system" => {
            if let Some(s) = entry.get("content").and_then(Value::as_str) {
                if !s.trim().is_empty() {
                    out.push((
                        false,
                        ts,
                        json!({
                            "role": "system",
                            "content": truncate_chars(s, MAX_SINGLE_TEXT_CHARS, truncated)
                        }),
                    ));
                }
            }
        }
        _ => {}
    }

    out
}

fn parse_turn_ordinal(response_id: &str) -> Option<usize> {
    response_id
        .trim()
        .strip_prefix("turn:")
        .and_then(|s| s.parse::<usize>().ok())
        .filter(|&n| n > 0)
}

fn trim_request_messages(messages: &mut Vec<Value>, truncated: &mut bool) {
    let mut total_bytes = 0usize;
    let mut keep_from = messages.len();
    for (idx, msg) in messages.iter().enumerate().rev() {
        let len = msg.to_string().len();
        if total_bytes.saturating_add(len) > MAX_TOTAL_PREVIEW_BYTES && keep_from < messages.len() {
            *truncated = true;
            break;
        }
        total_bytes = total_bytes.saturating_add(len);
        keep_from = idx;
    }
    if keep_from > 0 {
        messages.drain(0..keep_from);
    }
}

pub fn build_preview_from_api_history(
    raw_json: &str,
    response_id: &str,
    target_ts: i64,
    source_file: String,
) -> Option<PreviewOutput> {
    let Value::Array(entries) = serde_json::from_str::<Value>(raw_json).ok()? else {
        return None;
    };
    let mut truncated = false;
    let mut flat: Vec<(bool, Option<i64>, Value)> = Vec::new();
    for entry in &entries {
        flat.extend(convert_history_entry(entry, &mut truncated));
    }
    if flat.is_empty() {
        return None;
    }

    let assistant_indices: Vec<usize> = flat
        .iter()
        .enumerate()
        .filter_map(|(i, (is_asst, _, _))| (*is_asst).then_some(i))
        .collect();

    let target_ord = parse_turn_ordinal(response_id);
    let response_pos = if target_ts > 0 {
        // Roo Code 的 api_conversation_history.json 通常记录每条消息的 ts，优先按时间对齐该轮回复
        assistant_indices
            .iter()
            .copied()
            .filter(|&i| flat[i].1.is_some_and(|t| t >= target_ts))
            .min_by_key(|&i| flat[i].1.unwrap_or(i64::MAX).saturating_sub(target_ts))
            .filter(|&i| {
                flat[i]
                    .1
                    .map(|t| t.saturating_sub(target_ts) <= 15 * 60 * 1000)
                    .unwrap_or(false)
            })
            .or_else(|| {
                target_ord
                    .and_then(|ord| assistant_indices.get(ord - 1).copied())
                    .or_else(|| assistant_indices.last().copied())
            })
    } else {
        target_ord
            .and_then(|ord| assistant_indices.get(ord - 1).copied())
            .or_else(|| assistant_indices.last().copied())
    };

    let cutoff = response_pos.unwrap_or(flat.len().saturating_sub(1));
    let mut req_messages = Vec::new();
    let mut response_msg = None;
    for (idx, (_, _, msg)) in flat.into_iter().enumerate() {
        if Some(idx) == response_pos {
            response_msg = Some(msg);
            break;
        }
        if idx > cutoff {
            break;
        }
        req_messages.push(msg);
    }

    trim_request_messages(&mut req_messages, &mut truncated);
    let req_json = json!({ "messages": req_messages });
    let resp_json = response_msg
        .map(|msg| json!({ "choices": [{ "index": 0, "message": msg }] }))
        .unwrap_or_else(|| json!({ "choices": [] }));

    Some(PreviewOutput {
        request_body: req_json.to_string(),
        response_body: resp_json.to_string(),
        truncated,
        source_file,
    })
}

pub fn build_preview_from_ui_messages(
    raw_json: &str,
    step_index: i64,
    source_file: String,
) -> Option<PreviewOutput> {
    let Value::Array(messages) = serde_json::from_str::<Value>(raw_json).ok()? else {
        return None;
    };
    if messages.is_empty() {
        return None;
    }

    let target_idx = if step_index > 0 {
        (step_index as usize).saturating_sub(1).min(messages.len() - 1)
    } else {
        messages
            .iter()
            .rposition(|m| m.get("say").and_then(Value::as_str) == Some("api_req_started"))
            .unwrap_or(messages.len() - 1)
    };

    let mut end_idx = messages.len();
    for (i, msg) in messages.iter().enumerate().skip(target_idx + 1) {
        if msg.get("type").and_then(Value::as_str) == Some("say")
            && msg.get("say").and_then(Value::as_str) == Some("api_req_started")
        {
            end_idx = i;
            break;
        }
    }

    let mut truncated = false;
    let mut req_messages: Vec<Value> = Vec::new();
    let mut asst_text: Vec<String> = Vec::new();
    let mut asst_reasoning: Vec<String> = Vec::new();
    let mut asst_tools: Vec<Value> = Vec::new();
    let mut seen_first_api = false;

    for (idx, msg) in messages[..end_idx].iter().enumerate() {
        let mtype = msg.get("type").and_then(Value::as_str).unwrap_or("");
        let say = msg.get("say").and_then(Value::as_str).unwrap_or("");
        let ask = msg.get("ask").and_then(Value::as_str).unwrap_or("");
        let text = msg.get("text").and_then(Value::as_str).unwrap_or("").trim();

        if idx < target_idx {
            if mtype == "say" && say == "api_req_started" {
                seen_first_api = true;
                continue;
            }
            match (mtype, say, ask) {
                ("say", "task" | "user_feedback", _) if !text.is_empty() => {
                    req_messages.push(json!({
                        "role": "user",
                        "content": truncate_chars(text, MAX_SINGLE_TEXT_CHARS, &mut truncated)
                    }));
                }
                ("say", "text", _) if !text.is_empty() && !seen_first_api => {
                    req_messages.push(json!({
                        "role": "user",
                        "content": truncate_chars(text, MAX_SINGLE_TEXT_CHARS, &mut truncated)
                    }));
                }
                ("say", "text" | "completion_result", _) if !text.is_empty() => {
                    req_messages.push(json!({
                        "role": "assistant",
                        "content": truncate_chars(text, MAX_SINGLE_TEXT_CHARS, &mut truncated)
                    }));
                }
                _ => {}
            }
        } else if idx == target_idx {
            if let Ok(info) = serde_json::from_str::<Value>(text) {
                if let Some(req) = info.get("request").and_then(Value::as_str) {
                    let clean_req = req.trim();
                    let last_same = req_messages
                        .last()
                        .and_then(|m| m.get("content").and_then(Value::as_str))
                        .is_some_and(|prev| prev == clean_req);
                    if !clean_req.is_empty() && !last_same {
                        req_messages.push(json!({
                            "role": "user",
                            "content": truncate_chars(clean_req, MAX_SINGLE_TEXT_CHARS, &mut truncated)
                        }));
                    }
                }
            }
        } else {
            match (mtype, say, ask) {
                ("say", "reasoning", _) if !text.is_empty() => {
                    asst_reasoning.push(truncate_chars(text, MAX_SINGLE_TEXT_CHARS, &mut truncated));
                }
                ("say", "text" | "completion_result", _)
                | ("ask", _, "completion_result" | "followup")
                    if !text.is_empty() =>
                {
                    asst_text.push(truncate_chars(text, MAX_SINGLE_TEXT_CHARS, &mut truncated));
                }
                ("ask", _, "tool") | ("say", "command", _) | ("ask", _, "command")
                    if !text.is_empty() =>
                {
                    let name = if ask == "command" || say == "command" {
                        "execute_command"
                    } else {
                        "tool"
                    };
                    asst_tools.push(json!({
                        "id": format!("ui-call-{}", idx + 1),
                        "type": "function",
                        "function": {
                            "name": name,
                            "arguments": truncate_chars(text, MAX_SINGLE_TEXT_CHARS, &mut truncated)
                        }
                    }));
                }
                _ => {}
            }
        }
    }

    if req_messages.is_empty() && asst_text.is_empty() && asst_reasoning.is_empty() && asst_tools.is_empty() {
        return None;
    }

    trim_request_messages(&mut req_messages, &mut truncated);
    let mut response_msg = None;
    if !asst_text.is_empty() || !asst_reasoning.is_empty() || !asst_tools.is_empty() {
        let mut msg = json!({
            "role": "assistant",
            "content": asst_text.join("\n"),
        });
        if !asst_reasoning.is_empty() {
            msg["reasoning_content"] = json!(asst_reasoning.join("\n"));
        }
        if !asst_tools.is_empty() {
            msg["tool_calls"] = Value::Array(asst_tools);
        }
        response_msg = Some(msg);
    }

    let req_json = json!({ "messages": req_messages });
    let resp_json = response_msg
        .map(|msg| json!({ "choices": [{ "index": 0, "message": msg }] }))
        .unwrap_or_else(|| json!({ "choices": [] }));

    Some(PreviewOutput {
        request_body: req_json.to_string(),
        response_body: resp_json.to_string(),
        truncated,
        source_file,
    })
}

pub fn preview(input: PreviewInput) -> Result<PreviewOutput> {
    let ui_path = input.reference.transcript_path.trim().to_string();
    if ui_path.is_empty() {
        return Err(Error::new("该记录缺少本机 Roo Code 对话文件路径"));
    }

    if let Some(task_dir) = parent_path(&ui_path) {
        let api_path = join_path(&task_dir, "api_conversation_history.json");
        if let Ok(stat) = fs::stat(&api_path) {
            if stat.exists && stat.is_file && stat.size_bytes > 0 && stat.size_bytes as u64 <= MAX_PREVIEW_FILE_BYTES {
                if let Ok(api_text) = fs::read_text(&api_path, MAX_PREVIEW_FILE_BYTES) {
                    if let Some(out) = build_preview_from_api_history(
                        &api_text,
                        &input.reference.response_id,
                        input.reference.ts,
                        api_path,
                    ) {
                        return Ok(out);
                    }
                }
            }
        }
    }

    let stat = fs::stat(&ui_path).map_err(|_| Error::new("无法访问 Roo Code 任务文件"))?;
    if !stat.exists || !stat.is_file {
        return Err(Error::new("本机 Roo Code 任务文件已被清理或移动"));
    }
    if stat.size_bytes as u64 > MAX_PREVIEW_FILE_BYTES {
        return Err(Error::new("本机对话原文超过 16 MB 预览保护上限"));
    }
    let ui_text = fs::read_text(&ui_path, MAX_PREVIEW_FILE_BYTES)
        .map_err(|_| Error::new("读取本机 Roo Code 对话原文失败"))?;

    build_preview_from_ui_messages(&ui_text, input.reference.step_index, ui_path)
        .ok_or_else(|| Error::new("该 Roo Code 任务中暂无可展示的问答记录"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn previews_roo_code_api_history_with_ts_and_top_level_reasoning() {
        let api_history = r#"[
            {
                "role": "user",
                "content": [
                    { "type": "text", "text": "<user_message>\nFix failing unit test\n</user_message>" }
                ],
                "ts": 1775726555085
            },
            {
                "role": "assistant",
                "content": [
                    { "type": "text", "text": "Running npm test to reproduce." },
                    { "type": "tool_use", "id": "tool_exec_1", "name": "execute_command", "input": { "command": "npm test" } }
                ],
                "reasoning": "Need to run the test suite first.",
                "ts": 1775726561154
            },
            {
                "role": "user",
                "content": [
                    { "type": "tool_result", "tool_use_id": "tool_exec_1", "content": "FAIL src/app.test.ts" }
                ],
                "ts": 1775726570120
            },
            {
                "role": "assistant",
                "content": [
                    { "type": "text", "text": "Updated the mock response and tests pass." }
                ],
                "reasoning_content": "Mock lacked status field.",
                "ts": 1775726582000
            }
        ]"#;

        let out = build_preview_from_api_history(
            api_history,
            "turn:1",
            1775726556000,
            "/tmp/tasks/roo-1/api_conversation_history.json".to_string(),
        )
        .expect("turn 1 preview");
        let req: Value = serde_json::from_str(&out.request_body).unwrap();
        let resp: Value = serde_json::from_str(&out.response_body).unwrap();

        assert_eq!(req["messages"].as_array().unwrap().len(), 1);
        assert_eq!(
            resp["choices"][0]["message"]["reasoning_content"],
            "Need to run the test suite first."
        );
        assert_eq!(
            resp["choices"][0]["message"]["tool_calls"][0]["function"]["name"],
            "execute_command"
        );

        let out2 = build_preview_from_api_history(
            api_history,
            "turn:2",
            1775726571000,
            "/tmp/tasks/roo-1/api_conversation_history.json".to_string(),
        )
        .expect("turn 2 preview");
        let resp2: Value = serde_json::from_str(&out2.response_body).unwrap();
        assert_eq!(
            resp2["choices"][0]["message"]["reasoning_content"],
            "Mock lacked status field."
        );
        assert_eq!(
            resp2["choices"][0]["message"]["content"],
            "Updated the mock response and tests pass."
        );
    }

    #[test]
    fn falls_back_to_roo_ui_messages_preview() {
        let ui_json = r#"[
            { "ts": 1765982691000, "type": "say", "say": "text", "text": "Add dark mode toggle" },
            { "ts": 1765982692274, "type": "say", "say": "api_req_started", "text": "{\"apiProtocol\":\"openai\",\"tokensIn\":233,\"tokensOut\":339}" },
            { "ts": 1765982693000, "type": "say", "say": "reasoning", "text": "Checking theme store." },
            { "ts": 1765982694000, "type": "say", "say": "completion_result", "text": "Dark mode toggle added." }
        ]"#;
        let out = build_preview_from_ui_messages(ui_json, 2, "/tmp/ui_messages.json".to_string())
            .expect("ui preview");
        let req: Value = serde_json::from_str(&out.request_body).unwrap();
        let resp: Value = serde_json::from_str(&out.response_body).unwrap();
        assert_eq!(req["messages"][0]["role"], "user");
        assert_eq!(req["messages"][0]["content"], "Add dark mode toggle");
        assert_eq!(
            resp["choices"][0]["message"]["reasoning_content"],
            "Checking theme store."
        );
        assert_eq!(
            resp["choices"][0]["message"]["content"],
            "Dark mode toggle added."
        );
    }
}
