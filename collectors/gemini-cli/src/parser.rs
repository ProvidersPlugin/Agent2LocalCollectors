//! Gemini CLI 本地会话解析器（纯逻辑、零宿主 I/O，支持完整单元测试）。
//!
//! 兼容两种官方存储形态：
//! 1. 经典单对象 JSON：`~/.gemini/tmp/<project>/chats/session-*.json`
//! 2. 新版追加式 JSONL：`~/.gemini/tmp/<project>/chats/session-*.jsonl`（含子代理会话、
//!    `session_metadata` 头、`$set`/`$patch` 增量补丁、`message_update`/`tokens` 更新行）。

use std::collections::HashMap;

use serde_json::{Map, Value};

use crate::model::{
    first_str, merge_message, parse_message_object, parse_timestamp_ms, parse_tokens_value,
};
pub use crate::model::{MessageRole, ParsedMessage, ParsedSession};

struct SessionBuilder {
    session: ParsedSession,
    id_index: HashMap<String, usize>,
}

impl SessionBuilder {
    fn new(fallback_session_id: &str) -> Self {
        Self {
            session: ParsedSession {
                session_id: fallback_session_id.to_string(),
                ..ParsedSession::default()
            },
            id_index: HashMap::new(),
        }
    }

    fn apply_metadata(&mut self, obj: &Map<String, Value>, is_message_row: bool) {
        if let Some(sid) = first_str(obj, &["sessionId", "session_id"]) {
            self.session.session_id = sid.to_string();
        }
        if let Some(ph) = first_str(obj, &["projectHash", "project_hash"]) {
            self.session.project_hash = ph.to_string();
        }
        if let Some(st) = parse_timestamp_ms(obj.get("startTime").or_else(|| obj.get("start_time")))
        {
            self.session.start_time_ms = Some(st);
        }
        if let Some(lu) =
            parse_timestamp_ms(obj.get("lastUpdated").or_else(|| obj.get("last_updated")))
        {
            self.session.last_updated_ms =
                Some(self.session.last_updated_ms.map_or(lu, |old| old.max(lu)));
        }
        if let Some(sum) = first_str(obj, &["summary", "title"]) {
            self.session.summary = sum.to_string();
        }
        if !is_message_row {
            if let Some(m) = first_str(obj, &["model", "defaultModel", "default_model"]) {
                self.session.default_model = m.to_string();
            }
        }
        if self.session.workspace.is_empty() {
            if let Some(ws) = first_str(obj, &["workspace", "cwd", "projectRoot", "project_root"]) {
                self.session.workspace = ws.to_string();
            } else if let Some(first_dir) = obj
                .get("directories")
                .and_then(Value::as_array)
                .and_then(|arr| arr.first())
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                self.session.workspace = first_dir.to_string();
            }
        }
    }

    fn upsert_message(&mut self, msg: ParsedMessage) {
        if !msg.id.is_empty() {
            if let Some(&pos) = self.id_index.get(&msg.id) {
                merge_message(&mut self.session.messages[pos], msg);
                return;
            }
            let pos = self.session.messages.len();
            self.id_index.insert(msg.id.clone(), pos);
            self.session.messages.push(msg);
        } else {
            // 无 id 消息在 `$set.messages` 重复快照中可能再次出现，按 (role, timestamp_ms, content) 合并去重
            if let Some(existing) = self.session.messages.iter_mut().find(|m| {
                m.id.is_empty()
                    && m.role == msg.role
                    && m.timestamp_ms == msg.timestamp_ms
                    && m.content == msg.content
            }) {
                merge_message(existing, msg);
            } else {
                self.session.messages.push(msg);
            }
        }
    }

    fn apply_messages_array(&mut self, arr: &[Value]) {
        for item in arr {
            if let Some(obj) = item.as_object() {
                self.upsert_message(parse_message_object(obj));
            }
        }
    }

    fn apply_message_patch(&mut self, target_id: Option<&str>, patch_obj: &Map<String, Value>) {
        let mut msg = parse_message_object(patch_obj);
        if msg.tokens.is_none() {
            msg.tokens = parse_tokens_value(&Value::Object(patch_obj.clone()));
        }
        if let Some(tid) = target_id.filter(|s| !s.trim().is_empty()) {
            msg.id = tid.trim().to_string();
            if let Some(&pos) = self.id_index.get(&msg.id) {
                merge_message(&mut self.session.messages[pos], msg);
                return;
            }
            if msg.role == MessageRole::Other && msg.tokens.is_some() {
                msg.role = MessageRole::Gemini;
            }
            self.upsert_message(msg);
            return;
        }
        // 未提供消息 ID 时，若包含 token 更新则合并到最近一条 Gemini 消息
        if msg.tokens.is_some() {
            if let Some(last_gemini) = self
                .session
                .messages
                .iter_mut()
                .rev()
                .find(|m| m.role == MessageRole::Gemini)
            {
                merge_message(last_gemini, msg);
            } else {
                msg.role = MessageRole::Gemini;
                self.session.messages.push(msg);
            }
        }
    }

    fn apply_jsonl_row(&mut self, obj: &Map<String, Value>) {
        let row_type = first_str(obj, &["type"]).unwrap_or("");
        let row_type_lower = row_type.to_ascii_lowercase();

        // 跳过撤销标记行（历史已发送的 API 消耗不因 rewind 退款）
        if obj.contains_key("$rewindTo") || row_type_lower == "rewind" {
            self.apply_metadata(obj, false);
            return;
        }

        // 处理 MongoDB 风格增量补丁 `$set` / `$patch`
        for op_key in ["$set", "$patch"] {
            if let Some(set_obj) = obj.get(op_key).and_then(Value::as_object) {
                self.apply_metadata(obj, false);
                self.apply_metadata(set_obj, false);
                if let Some(arr) = set_obj.get("messages").and_then(Value::as_array) {
                    self.apply_messages_array(arr);
                }
                let target_id = first_str(obj, &["id", "messageId", "message_id", "targetId"])
                    .or_else(|| {
                        first_str(set_obj, &["id", "messageId", "message_id", "targetId"])
                    });
                let has_msg_fields = set_obj.contains_key("tokens")
                    || set_obj.contains_key("usageMetadata")
                    || set_obj.contains_key("content")
                    || set_obj.contains_key("thoughts")
                    || set_obj.contains_key("toolCalls")
                    || target_id.is_some();
                if has_msg_fields && !set_obj.contains_key("messages") {
                    self.apply_message_patch(target_id, set_obj);
                }
                return;
            }
        }

        // 显式消息增量更新事件（message_update / update_message / tokens / token_update）
        if matches!(
            row_type_lower.as_str(),
            "message_update" | "update_message" | "update" | "tokens" | "token_update" | "usage"
        ) {
            self.apply_metadata(obj, false);
            let patch_obj = obj
                .get("patch")
                .or_else(|| obj.get("update"))
                .or_else(|| obj.get("payload"))
                .or_else(|| obj.get("data"))
                .and_then(Value::as_object)
                .unwrap_or(obj);
            let target_id = first_str(obj, &["id", "messageId", "message_id", "targetId"])
                .or_else(|| first_str(patch_obj, &["id", "messageId", "message_id", "targetId"]));
            self.apply_message_patch(target_id, patch_obj);
            return;
        }

        // 会话元信息头行
        if matches!(
            row_type_lower.as_str(),
            "session_metadata" | "metadata" | "session_start" | "header" | "session"
        ) {
            self.apply_metadata(obj, false);
            if let Some(arr) = obj.get("messages").and_then(Value::as_array) {
                self.apply_messages_array(arr);
            }
            return;
        }

        // 无 type 且无 role 的首行元数据（如 `{"sessionId":"...","kind":"main"}`）
        let has_role_or_type = obj.contains_key("type") || obj.contains_key("role");
        if !has_role_or_type && (obj.contains_key("sessionId") || obj.contains_key("projectHash")) {
            self.apply_metadata(obj, false);
            if let Some(arr) = obj.get("messages").and_then(Value::as_array) {
                self.apply_messages_array(arr);
            }
            return;
        }

        // 标准消息行（user / gemini / model / assistant / info / error / warning）
        self.apply_metadata(obj, true);
        let msg = parse_message_object(obj);
        if msg.role != MessageRole::Other || msg.tokens.is_some() || !msg.content.is_empty() {
            self.upsert_message(msg);
        }
    }
}

/// 解析 Gemini CLI 会话文本（自动识别经典单对象 JSON 与新版追加式 JSONL）。
pub fn parse_session_text(text: &str, fallback_session_id: &str) -> Option<ParsedSession> {
    let cleaned = text.trim_start_matches('\u{feff}').trim();
    if cleaned.is_empty() {
        return None;
    }

    let mut builder = SessionBuilder::new(fallback_session_id);

    // 优先判断是否为单个完整 JSON 文档（例如经典 session-*.json）
    if let Ok(doc) = serde_json::from_str::<Value>(cleaned) {
        match doc {
            Value::Object(obj) => {
                if let Some(arr) = obj.get("messages").and_then(Value::as_array) {
                    builder.apply_metadata(&obj, false);
                    builder.apply_messages_array(arr);
                    return Some(builder.session);
                }
                // 单行 JSONL（如仅有 1 行元信息或 1 条消息）
                builder.apply_jsonl_row(&obj);
                return if builder.session.messages.is_empty() {
                    None
                } else {
                    Some(builder.session)
                };
            }
            Value::Array(arr) => {
                builder.apply_messages_array(&arr);
                return if builder.session.messages.is_empty() {
                    None
                } else {
                    Some(builder.session)
                };
            }
            _ => return None,
        }
    }

    // 多行 JSONL 逐行重放（跳过空行与损坏行）
    let mut parsed_any = false;
    for line in cleaned.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        parsed_any = true;
        builder.apply_jsonl_row(&obj);
    }

    if !parsed_any || builder.session.messages.is_empty() {
        return None;
    }
    Some(builder.session)
}

fn looks_like_abs_path(raw: &str) -> bool {
    let s = raw.trim();
    if s.starts_with('/') || s.starts_with(r"\\") {
        return true;
    }
    let bytes = s.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/')
}

/// 解析 `~/.gemini/projects.json`，返回 `project_slug_or_hash -> workspace_path` 映射。
pub fn parse_projects_map(text: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let Ok(Value::Object(root)) = serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}'))
    else {
        return out;
    };
    let map_obj = root
        .get("projects")
        .and_then(Value::as_object)
        .unwrap_or(&root);
    for (k, v) in map_obj {
        let Some(val_str) = v.as_str().map(str::trim).filter(|s| !s.is_empty()) else {
            continue;
        };
        let key_str = k.trim();
        if key_str.is_empty() {
            continue;
        }
        let (slug, path) = if looks_like_abs_path(key_str) && !looks_like_abs_path(val_str) {
            (val_str, key_str)
        } else if looks_like_abs_path(val_str) && !looks_like_abs_path(key_str) {
            (key_str, val_str)
        } else {
            (val_str, key_str)
        };
        out.insert(slug.to_string(), path.to_string());
        out.insert(slug.to_ascii_lowercase(), path.to_string());
    }
    out
}

/// 解析 `~/.gemini/google_accounts.json` 中的当前活跃邮箱（仅非密文邮箱提示）。
pub fn parse_active_account_email(text: &str) -> Option<String> {
    let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}'))
    else {
        return None;
    };
    let raw = first_str(&obj, &["active", "email", "activeAccount"])?;
    if is_plausible_email(raw) {
        Some(raw.to_string())
    } else {
        None
    }
}

fn is_plausible_email(raw: &str) -> bool {
    let s = raw.trim();
    if s.len() < 5 || s.len() > 254 || s.chars().any(char::is_whitespace) {
        return false;
    }
    let Some((local, domain)) = s.split_once('@') else {
        return false;
    };
    !local.is_empty() && domain.contains('.') && !domain.starts_with('.') && !domain.ends_with('.')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_classic_session_json_with_thoughts_cached_and_tools() {
        let sample = r##"{
            "sessionId": "sess-1234",
            "projectHash": "my-project-hash",
            "startTime": "2026-06-06T10:00:00.000Z",
            "lastUpdated": "2026-06-06T10:01:30.000Z",
            "messages": [
                {
                    "id": "msg-1",
                    "timestamp": "2026-06-06T10:00:05.100Z",
                    "type": "user",
                    "content": [{"text": "Explain context caching in Gemini"}]
                },
                {
                    "id": "msg-2",
                    "timestamp": "2026-06-06T10:00:08.450Z",
                    "type": "gemini",
                    "model": "gemini-2.5-pro",
                    "content": "Context caching reuses prompt prefixes.",
                    "thoughts": [
                        {
                            "subject": "Analyzing prompt",
                            "description": "Highlight cached tokens and billing.",
                            "timestamp": "2026-06-06T10:00:06.000Z"
                        }
                    ],
                    "toolCalls": [
                        {
                            "id": "tc-1",
                            "name": "read_file",
                            "args": {"path": "README.md"},
                            "result": [{"functionResponse": {"response": {"output": "# Hello"}}}],
                            "status": "success"
                        }
                    ],
                    "tokens": {
                        "input": 1250,
                        "output": 185,
                        "cached": 1024,
                        "thoughts": 45,
                        "tool": 100,
                        "total": 1580
                    }
                }
            ]
        }"##;

        let sess = parse_session_text(sample, "fallback").expect("应成功解析经典 JSON");
        assert_eq!(sess.session_id, "sess-1234");
        assert_eq!(sess.project_hash, "my-project-hash");
        assert_eq!(sess.conversation_title(), "Explain context caching in Gemini");
        assert_eq!(sess.messages.len(), 2);

        let reply = &sess.messages[1];
        assert_eq!(reply.role, MessageRole::Gemini);
        assert_eq!(reply.model, "gemini-2.5-pro");
        assert_eq!(reply.thoughts.len(), 1);
        assert!(reply.thoughts[0].contains("Analyzing prompt"));
        assert_eq!(reply.tool_calls.len(), 1);
        assert_eq!(reply.tool_calls[0].result, "# Hello");

        let usage = reply.tokens.as_ref().expect("应存在 tokens").to_gateway_usage();
        assert_eq!(usage, (1350, 230, 1024));
    }

    #[test]
    fn parses_jsonl_with_set_updates_message_update_and_corrupted_lines() {
        let sample = "\n\
{\"type\":\"session_metadata\",\"sessionId\":\"sess-jsonl-1\",\"projectHash\":\"proj-a\",\"startTime\":\"2026-06-06T10:00:00.000Z\"}\n\
{broken json line\n\
{\"type\":\"user\",\"id\":\"u1\",\"timestamp\":\"2026-06-06T10:00:01.000Z\",\"content\":\"Hello Gemini\"}\n\
{\"type\":\"gemini\",\"id\":\"g1\",\"timestamp\":\"2026-06-06T10:00:02.000Z\",\"model\":\"gemini-2.5-flash\",\"content\":\"Hi there!\"}\n\
{\"type\":\"message_update\",\"id\":\"g1\",\"tokens\":{\"input\":500,\"output\":80,\"cached\":300,\"thoughts\":20,\"tool\":0,\"total\":600}}\n\
{\"$set\":{\"summary\":\"Quick Greeting\",\"lastUpdated\":\"2026-06-06T10:00:05.000Z\"}}\n\
{\"type\":\"user\",\"id\":\"u2\",\"timestamp\":\"2026-06-06T10:00:10.000Z\",\"content\":[{\"text\":\"Second turn\"}]}\n\
{\"type\":\"gemini\",\"id\":\"g2\",\"timestamp\":\"2026-06-06T10:00:12.000Z\",\"model\":\"gemini-2.5-pro\",\"content\":\"Done\",\"tokens\":{\"input\":900,\"output\":100,\"cached\":600,\"thoughts\":50,\"total\":1050}}\n\
{\"id\":\"g2\",\"$set\":{\"tokens\":{\"input\":900,\"output\":120,\"cached\":600,\"thoughts\":50,\"total\":1070}}}\n\
";

        let sess = parse_session_text(sample, "fallback").expect("应成功解析 JSONL");
        assert_eq!(sess.session_id, "sess-jsonl-1");
        assert_eq!(sess.conversation_title(), "Quick Greeting");
        assert_eq!(sess.messages.len(), 4);

        let g1_usage = sess.messages[1].tokens.as_ref().unwrap().to_gateway_usage();
        assert_eq!(g1_usage, (500, 100, 300));

        let g2_usage = sess.messages[3].tokens.as_ref().unwrap().to_gateway_usage();
        assert_eq!(g2_usage, (900, 170, 600));
    }

    #[test]
    fn parses_projects_and_google_accounts() {
        let projects_json = r#"{
            "projects": {
                "D:\\Code\\Agent2API": "agent2api-hash",
                "/home/alice/demo": "demo-slug"
            }
        }"#;
        let map = parse_projects_map(projects_json);
        assert_eq!(
            map.get("agent2api-hash").map(String::as_str),
            Some(r"D:\Code\Agent2API")
        );
        assert_eq!(
            map.get("demo-slug").map(String::as_str),
            Some("/home/alice/demo")
        );

        let accounts_json = r#"{"active":"alice@gmail.com","old":["bob@gmail.com"]}"#;
        assert_eq!(
            parse_active_account_email(accounts_json).as_deref(),
            Some("alice@gmail.com")
        );
        assert_eq!(parse_active_account_email(r#"{"active":"not-an-email"}"#), None);
    }

    #[test]
    fn empty_or_invalid_text_returns_none() {
        assert!(parse_session_text("", "x").is_none());
        assert!(parse_session_text("   \n\n  ", "x").is_none());
        assert!(parse_session_text("not json at all\n{broken", "x").is_none());
    }

    #[test]
    fn deduplicates_repeated_set_messages_and_derives_completion_from_total() {
        let sample = "\
{\"sessionId\":\"sess-dedup\",\"kind\":\"main\"}\n\
{\"$set\":{\"messages\":[\
{\"type\":\"user\",\"timestamp\":1780740000,\"content\":\"Q1\"},\
{\"type\":\"gemini\",\"timestamp\":1780740005,\"model\":\"gemini-2.5-pro\",\"content\":\"A1\",\"tokens\":{\"input\":1000,\"cached\":400,\"output\":0,\"thoughts\":0,\"total\":1150}}\
]}}\n\
{\"$set\":{\"messages\":[\
{\"type\":\"user\",\"timestamp\":1780740000,\"content\":\"Q1\"},\
{\"type\":\"gemini\",\"timestamp\":1780740005,\"model\":\"gemini-2.5-pro\",\"content\":\"A1\",\"tokens\":{\"input\":1000,\"cached\":400,\"output\":0,\"thoughts\":0,\"total\":1150}}\
]}}\n\
";
        let sess = parse_session_text(sample, "fallback").unwrap();
        assert_eq!(sess.messages.len(), 2);
        assert_eq!(sess.messages[0].timestamp_ms, Some(1_780_740_000_000));
        assert_eq!(sess.messages[1].timestamp_ms, Some(1_780_740_005_000));
        assert_eq!(
            sess.messages[1].tokens.as_ref().unwrap().to_gateway_usage(),
            (1000, 150, 400)
        );
    }
}
