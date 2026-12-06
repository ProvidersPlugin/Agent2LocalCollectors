//! OpenCode 按需对话原文实时预览（不落库，兼容 SQLite `opencode.db` 与旧版 JSON 存储）。

use std::collections::HashMap;

use agent2api_collector_sdk::{
    file_name, file_stem, fs, join_path, parent_path, sqlite,
    types::{PreviewInput, PreviewOutput},
    Error, Result,
};
use serde_json::{json, Value};

use crate::model::{non_empty_str, parse_ts_value};
use crate::scanner::{detect_db_schema, detect_table_columns};

const MAX_PREVIEW_MESSAGES: usize = 200;
const MAX_PREVIEW_PARTS: usize = 2000;
const MAX_TARGET_PARTS: usize = 256;
const MAX_LEGACY_PART_FILES_PER_MSG: usize = 64;
const MAX_LEGACY_JSON_BYTES: u64 = 2 * 1024 * 1024;
const MAX_SINGLE_TEXT_BYTES: usize = 64 * 1024;
const MAX_TOTAL_PREVIEW_BYTES: usize = 2 * 1024 * 1024;

#[derive(Clone, Debug)]
pub(crate) struct PreviewMessageRaw {
    pub id: String,
    pub role: String,
    pub sort_ts: i64,
    pub inline_content: Option<Value>,
}

fn clamp_text(raw: &str, max_bytes: usize, remaining: &mut usize, truncated: &mut bool) -> String {
    let limit = max_bytes.min(*remaining);
    if limit == 0 {
        if !raw.is_empty() {
            *truncated = true;
        }
        return String::new();
    }
    if raw.len() <= limit {
        *remaining = remaining.saturating_sub(raw.len());
        return raw.to_string();
    }
    *truncated = true;
    let mut end = limit;
    while end > 0 && !raw.is_char_boundary(end) {
        end -= 1;
    }
    *remaining = remaining.saturating_sub(end);
    format!("{}…", &raw[..end])
}

fn extract_inline_text(content: Option<&Value>) -> String {
    let Some(v) = content else {
        return String::new();
    };
    if let Some(s) = v.as_str() {
        return s.to_string();
    }
    if let Some(arr) = v.as_array() {
        let mut out = Vec::new();
        for item in arr {
            if let Some(s) = item.as_str() {
                if !s.trim().is_empty() {
                    out.push(s.to_string());
                }
            } else if let Some(t) = non_empty_str(item.get("text")) {
                out.push(t.to_string());
            }
        }
        return out.join("\n");
    }
    String::new()
}

fn value_to_compact_string(val: Option<&Value>) -> String {
    match val {
        Some(Value::String(s)) => s.clone(),
        Some(other) if !other.is_null() => other.to_string(),
        _ => String::new(),
    }
}

/// 将按时间排序的消息与对应 parts 列表组装为标准对话预览（request_body + response_body）。
pub(crate) fn assemble_preview(
    messages: Vec<PreviewMessageRaw>,
    parts_by_msg: &HashMap<String, Vec<Value>>,
    target_resp: &str,
    source_file: String,
    initially_truncated: bool,
) -> Result<PreviewOutput> {
    if messages.is_empty() {
        return Err(Error::new("该会话中暂无可展示的问答记录"));
    }

    let mut truncated = initially_truncated;
    let mut remaining_bytes = MAX_TOTAL_PREVIEW_BYTES;

    let target_pos = if !target_resp.is_empty() {
        messages
            .iter()
            .position(|m| m.id == target_resp)
            .or_else(|| {
                messages
                    .iter()
                    .rposition(|m| m.role.eq_ignore_ascii_case("assistant"))
            })
    } else {
        messages
            .iter()
            .rposition(|m| m.role.eq_ignore_ascii_case("assistant"))
    };

    let end_exclusive = target_pos.map(|p| p + 1).unwrap_or(messages.len());
    let mut req_messages: Vec<Value> = Vec::new();
    let mut response_msg: Option<Value> = None;

    for (idx, msg) in messages.into_iter().take(end_exclusive).enumerate() {
        let is_target = Some(idx) == target_pos;
        let parts = parts_by_msg
            .get(&msg.id)
            .map(Vec::as_slice)
            .unwrap_or(&[]);

        if msg.role.eq_ignore_ascii_case("user") {
            let mut texts: Vec<String> = Vec::new();
            for part in parts {
                match non_empty_str(part.get("type")).unwrap_or("") {
                    "text" => {
                        if let Some(t) = non_empty_str(part.get("text")) {
                            let c = clamp_text(
                                t,
                                MAX_SINGLE_TEXT_BYTES,
                                &mut remaining_bytes,
                                &mut truncated,
                            );
                            if !c.is_empty() {
                                texts.push(c);
                            }
                        }
                    }
                    "file" => {
                        let label = non_empty_str(part.get("filename"))
                            .or_else(|| non_empty_str(part.get("url")))
                            .unwrap_or("attachment");
                        texts.push(format!("[文件: {label}]"));
                    }
                    _ => {}
                }
            }
            if texts.is_empty() {
                let fallback = extract_inline_text(msg.inline_content.as_ref());
                if !fallback.trim().is_empty() {
                    let c = clamp_text(
                        fallback.trim(),
                        MAX_SINGLE_TEXT_BYTES,
                        &mut remaining_bytes,
                        &mut truncated,
                    );
                    if !c.is_empty() {
                        texts.push(c);
                    }
                }
            }
            if !texts.is_empty() {
                req_messages.push(json!({
                    "role": "user",
                    "content": texts.join("\n"),
                }));
            }
            continue;
        }

        if msg.role.eq_ignore_ascii_case("assistant") {
            let mut text_parts: Vec<String> = Vec::new();
            let mut reasoning_parts: Vec<String> = Vec::new();
            let mut tool_calls: Vec<Value> = Vec::new();
            let mut tool_results: Vec<Value> = Vec::new();

            for (pidx, part) in parts.iter().enumerate() {
                match non_empty_str(part.get("type")).unwrap_or("") {
                    "text" => {
                        if let Some(t) = non_empty_str(part.get("text")) {
                            let c = clamp_text(
                                t,
                                MAX_SINGLE_TEXT_BYTES,
                                &mut remaining_bytes,
                                &mut truncated,
                            );
                            if !c.is_empty() {
                                text_parts.push(c);
                            }
                        }
                    }
                    "reasoning" => {
                        if let Some(t) = non_empty_str(part.get("text"))
                            .or_else(|| non_empty_str(part.get("reasoning")))
                        {
                            let c = clamp_text(
                                t,
                                MAX_SINGLE_TEXT_BYTES,
                                &mut remaining_bytes,
                                &mut truncated,
                            );
                            if !c.is_empty() {
                                reasoning_parts.push(c);
                            }
                        }
                    }
                    "tool" => {
                        let call_id = non_empty_str(part.get("callID"))
                            .or_else(|| non_empty_str(part.get("call_id")))
                            .or_else(|| non_empty_str(part.get("id")))
                            .map(ToString::to_string)
                            .unwrap_or_else(|| format!("call_{pidx}"));
                        let tool_name = non_empty_str(part.get("tool"))
                            .or_else(|| non_empty_str(part.get("name")))
                            .unwrap_or("tool")
                            .to_string();
                        let state = part.get("state").filter(|v| v.is_object());
                        let input_raw = value_to_compact_string(
                            state
                                .and_then(|s| s.get("input"))
                                .or_else(|| part.get("input")),
                        );
                        let args = if input_raw.is_empty() {
                            "{}".to_string()
                        } else {
                            clamp_text(
                                &input_raw,
                                MAX_SINGLE_TEXT_BYTES,
                                &mut remaining_bytes,
                                &mut truncated,
                            )
                        };
                        tool_calls.push(json!({
                            "id": call_id,
                            "type": "function",
                            "function": { "name": tool_name, "arguments": args }
                        }));

                        let output_raw = value_to_compact_string(
                            state
                                .and_then(|s| s.get("output").or_else(|| s.get("error")))
                                .or_else(|| part.get("output")),
                        );
                        if !output_raw.is_empty() {
                            let out_text = clamp_text(
                                &output_raw,
                                MAX_SINGLE_TEXT_BYTES,
                                &mut remaining_bytes,
                                &mut truncated,
                            );
                            tool_results.push(json!({
                                "role": "tool",
                                "tool_call_id": call_id,
                                "content": out_text,
                            }));
                        }
                    }
                    _ => {}
                }
            }

            if text_parts.is_empty() && reasoning_parts.is_empty() && tool_calls.is_empty() {
                let fallback = extract_inline_text(msg.inline_content.as_ref());
                if !fallback.trim().is_empty() {
                    let c = clamp_text(
                        fallback.trim(),
                        MAX_SINGLE_TEXT_BYTES,
                        &mut remaining_bytes,
                        &mut truncated,
                    );
                    if !c.is_empty() {
                        text_parts.push(c);
                    }
                }
            }

            let mut assistant_val = json!({
                "role": "assistant",
                "content": text_parts.join("\n"),
            });
            if let Some(obj) = assistant_val.as_object_mut() {
                if !reasoning_parts.is_empty() {
                    obj.insert(
                        "reasoning_content".to_string(),
                        json!(reasoning_parts.join("\n")),
                    );
                }
                if !tool_calls.is_empty() {
                    obj.insert("tool_calls".to_string(), Value::Array(tool_calls));
                }
            }

            if is_target {
                response_msg = Some(assistant_val);
            } else {
                req_messages.push(assistant_val);
                req_messages.extend(tool_results);
            }
        }
    }

    if req_messages.is_empty() && response_msg.is_none() {
        return Err(Error::new("该会话中暂无可展示的问答记录"));
    }

    let req_json = json!({ "messages": req_messages });
    let resp_json = response_msg
        .map(|msg| json!({ "choices": [{ "index": 0, "message": msg }] }))
        .unwrap_or_else(|| json!({ "choices": [] }));

    Ok(PreviewOutput {
        request_body: req_json.to_string(),
        response_body: resp_json.to_string(),
        truncated,
        source_file,
    })
}

fn preview_from_sqlite(
    db_path: &str,
    session_id: &str,
    target_resp: &str,
) -> Result<PreviewOutput> {
    let stat = fs::stat(db_path).map_err(|_| Error::new("无法访问本机 OpenCode 数据库"))?;
    if !stat.exists || !stat.is_file {
        return Err(Error::new("本机 OpenCode 数据库已被清理或移动"));
    }
    if session_id.trim().is_empty() {
        return Err(Error::new("该记录缺少会话标识，无法预览对话原文"));
    }

    let schema = detect_db_schema(db_path);
    let msg_table = schema
        .message_table
        .ok_or_else(|| Error::new("OpenCode 数据库中缺少 message 表"))?;
    let msg_cols = detect_table_columns(db_path, msg_table);
    if !msg_cols.contains("data") || !msg_cols.contains("session_id") {
        return Err(Error::new("OpenCode message 表结构不兼容，无法预览"));
    }

    let has_id = msg_cols.contains("id");
    let id_expr = if has_id { "id" } else { "''" };
    let created_expr = if msg_cols.contains("time_created") {
        "time_created"
    } else {
        "0"
    };
    let msg_limit = MAX_PREVIEW_MESSAGES + 1;

    // 长会话超过 200 条消息时，先按 target_resp 定位 rowid 再倒序取最近窗口并翻转，确保目标轮次必在窗口内
    let target_rowid = if has_id && !target_resp.is_empty() {
        let find_sql = format!(
            "SELECT rowid FROM {msg_table} WHERE session_id = ?1 AND id = ?2 LIMIT 1"
        );
        sqlite::query_ok(db_path, &find_sql, &[json!(session_id), json!(target_resp)])
            .and_then(|q| q.rows.first().and_then(|r| r.first()).and_then(sqlite::cell_i64))
    } else {
        None
    };

    let (qr, reversed) = if let Some(rid) = target_rowid {
        let sql = format!(
            "SELECT {id_expr}, {created_expr}, data FROM {msg_table} \
             WHERE session_id = ?1 AND rowid <= ?2 ORDER BY rowid DESC LIMIT {msg_limit}"
        );
        let q = sqlite::query(db_path, &sql, &[json!(session_id), json!(rid)])
            .map_err(|_| Error::new("读取 OpenCode 会话消息失败"))?;
        (q, true)
    } else {
        let order_expr = if msg_cols.contains("time_created") {
            "time_created ASC, rowid ASC"
        } else {
            "rowid ASC"
        };
        let sql = format!(
            "SELECT {id_expr}, {created_expr}, data FROM {msg_table} \
             WHERE session_id = ?1 ORDER BY {order_expr} LIMIT {msg_limit}"
        );
        let q = sqlite::query(db_path, &sql, &[json!(session_id)])
            .map_err(|_| Error::new("读取 OpenCode 会话消息失败"))?;
        (q, false)
    };

    let mut truncated = qr.rows.len() > MAX_PREVIEW_MESSAGES;
    let mut messages = Vec::new();
    for row in qr.rows.into_iter().take(MAX_PREVIEW_MESSAGES) {
        let col_id = row.first().and_then(sqlite::cell_str).unwrap_or_default();
        let col_created = row.get(1).and_then(sqlite::cell_i64).unwrap_or(0);
        let Some(raw) = row.get(2).and_then(sqlite::cell_str) else {
            continue;
        };
        let Ok(val) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        let role = non_empty_str(val.get("role")).unwrap_or("").to_string();
        if role.is_empty() {
            continue;
        }
        let id = non_empty_str(val.get("id"))
            .map(ToString::to_string)
            .unwrap_or(col_id);
        let sort_ts = parse_ts_value(val.pointer("/time/created")).unwrap_or(col_created);
        messages.push(PreviewMessageRaw {
            id,
            role,
            sort_ts,
            inline_content: val.get("content").cloned(),
        });
    }
    if reversed {
        messages.reverse();
    }

    let mut parts_by_msg: HashMap<String, Vec<Value>> = HashMap::new();
    if let Some(part_table) = schema.part_table {
        let part_cols = detect_table_columns(db_path, part_table);
        if part_cols.contains("message_id")
            && part_cols.contains("session_id")
            && part_cols.contains("data")
        {
            let part_order = if part_cols.contains("time_created") {
                "time_created ASC, rowid ASC"
            } else {
                "rowid ASC"
            };
            let part_limit = MAX_PREVIEW_PARTS + 1;
            let part_sql = format!(
                "SELECT message_id, data FROM {part_table} \
                 WHERE session_id = ?1 ORDER BY {part_order} LIMIT {part_limit}"
            );
            if let Some(pqr) = sqlite::query_ok(db_path, &part_sql, &[json!(session_id)]) {
                if pqr.rows.len() > MAX_PREVIEW_PARTS {
                    truncated = true;
                }
                for row in pqr.rows.into_iter().take(MAX_PREVIEW_PARTS) {
                    let mid = row.first().and_then(sqlite::cell_str).unwrap_or_default();
                    if mid.is_empty() {
                        continue;
                    }
                    if let Some(raw) = row.get(1).and_then(sqlite::cell_str) {
                        if let Ok(val) = serde_json::from_str::<Value>(&raw) {
                            parts_by_msg.entry(mid).or_default().push(val);
                        }
                    }
                }
            }
            // 超长会话中若目标消息的 parts 落在 2000 条截断之外，定点补查目标消息 parts
            if !target_resp.is_empty() && !parts_by_msg.contains_key(target_resp) {
                let target_sql = format!(
                    "SELECT message_id, data FROM {part_table} \
                     WHERE message_id = ?1 ORDER BY rowid ASC LIMIT {MAX_TARGET_PARTS}"
                );
                if let Some(tqr) = sqlite::query_ok(db_path, &target_sql, &[json!(target_resp)]) {
                    for row in tqr.rows {
                        if let Some(raw) = row.get(1).and_then(sqlite::cell_str) {
                            if let Ok(val) = serde_json::from_str::<Value>(&raw) {
                                parts_by_msg
                                    .entry(target_resp.to_string())
                                    .or_default()
                                    .push(val);
                            }
                        }
                    }
                }
            }
        }
    }

    assemble_preview(
        messages,
        &parts_by_msg,
        target_resp,
        db_path.to_string(),
        truncated,
    )
}

fn preview_from_legacy_json(transcript_path: &str, target_resp: &str) -> Result<PreviewOutput> {
    let stat = fs::stat(transcript_path).map_err(|_| Error::new("无法访问 OpenCode 会话文件"))?;
    if !stat.exists || !stat.is_file {
        return Err(Error::new("本机 OpenCode 会话文件已被清理或移动"));
    }

    let session_msg_dir = parent_path(transcript_path)
        .ok_or_else(|| Error::new("无效的 OpenCode 会话文件路径"))?;
    let storage_dir = parent_path(&session_msg_dir).and_then(|msg_root| {
        if file_name(&msg_root).eq_ignore_ascii_case("message") {
            parent_path(&msg_root)
        } else {
            None
        }
    });

    let effective_target = if !target_resp.is_empty() {
        target_resp.to_string()
    } else {
        file_stem(transcript_path).to_string()
    };

    let mut msg_files = fs::list_dir(&session_msg_dir, false, Some("json"))
        .unwrap_or_default()
        .into_iter()
        .filter(|e| e.is_file && e.size_bytes > 0 && e.size_bytes as u64 <= MAX_LEGACY_JSON_BYTES)
        .collect::<Vec<_>>();
    msg_files.sort_by(|a, b| a.name.cmp(&b.name));

    let end_idx = msg_files
        .iter()
        .position(|e| file_stem(&e.path) == effective_target)
        .map(|p| p + 1)
        .unwrap_or(msg_files.len());
    let start_idx = end_idx.saturating_sub(MAX_PREVIEW_MESSAGES);
    let truncated = start_idx > 0;

    let mut messages = Vec::new();
    for entry in msg_files.into_iter().take(end_idx).skip(start_idx) {
        let Ok(text) = fs::read_text(&entry.path, MAX_LEGACY_JSON_BYTES) else {
            continue;
        };
        let Ok(val) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        let role = non_empty_str(val.get("role")).unwrap_or("").to_string();
        if role.is_empty() {
            continue;
        }
        let id = non_empty_str(val.get("id"))
            .unwrap_or_else(|| file_stem(&entry.path))
            .to_string();
        let sort_ts = parse_ts_value(val.pointer("/time/created"))
            .or_else(|| parse_ts_value(val.get("timestamp")))
            .unwrap_or(entry.mtime_ms);
        messages.push(PreviewMessageRaw {
            id,
            role,
            sort_ts,
            inline_content: val.get("content").cloned(),
        });
    }
    messages.sort_by(|a, b| a.sort_ts.cmp(&b.sort_ts).then_with(|| a.id.cmp(&b.id)));

    let mut parts_by_msg: HashMap<String, Vec<Value>> = HashMap::new();
    if let Some(storage) = storage_dir {
        let part_root = join_path(&storage, "part");
        for msg in &messages {
            let msg_part_dir = join_path(&part_root, &msg.id);
            let Ok(mut pfiles) = fs::list_dir(&msg_part_dir, false, Some("json")) else {
                continue;
            };
            pfiles.sort_by(|a, b| a.name.cmp(&b.name));
            let mut list = Vec::new();
            for pf in pfiles.into_iter().take(MAX_LEGACY_PART_FILES_PER_MSG) {
                if !pf.is_file || pf.size_bytes <= 0 || pf.size_bytes as u64 > MAX_LEGACY_JSON_BYTES
                {
                    continue;
                }
                if let Ok(text) = fs::read_text(&pf.path, MAX_LEGACY_JSON_BYTES) {
                    if let Ok(val) = serde_json::from_str::<Value>(&text) {
                        list.push(val);
                    }
                }
            }
            if !list.is_empty() {
                parts_by_msg.insert(msg.id.clone(), list);
            }
            if msg.id == effective_target {
                break;
            }
        }
    }

    assemble_preview(
        messages,
        &parts_by_msg,
        &effective_target,
        transcript_path.to_string(),
        truncated,
    )
}

pub fn preview(input: PreviewInput) -> Result<PreviewOutput> {
    let db_path = input.reference.db_path.trim();
    let transcript_path = input.reference.transcript_path.trim();
    let target_resp = input.reference.response_id.trim();

    if !db_path.is_empty() {
        return preview_from_sqlite(db_path, &input.reference.conversation_id, target_resp);
    }
    if !transcript_path.is_empty() {
        return preview_from_legacy_json(transcript_path, target_resp);
    }
    Err(Error::new("该记录缺少本机数据库或对话文件路径"))
}
