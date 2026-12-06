//! Kimi CLI / Kimi Code CLI 会话元数据、路径与通用时间/文本解析辅助。

use std::collections::HashMap;

use agent2api_collector_sdk::{file_name, fs, join_path, parent_path, parse_rfc3339_ms};
use serde_json::Value;

use crate::config::{md5_hex, parse_config_toml, KimiConfig};

const MAX_CONFIG_BYTES: u64 = 2 * 1024 * 1024;
const MAX_INDEX_BYTES: u64 = 8 * 1024 * 1024;
const MAX_META_BYTES: u64 = 1024 * 1024;

#[derive(Clone, Debug, Default)]
pub struct SessionIndexEntry {
    pub work_dir: String,
    pub title: String,
    pub last_prompt: String,
}

#[derive(Clone, Debug, Default)]
pub struct RootMetadata {
    pub config: KimiConfig,
    /// work_dir_key / md5(work_dir) -> workspace path
    pub work_dir_by_key: HashMap<String, String>,
    /// session_id -> index metadata
    pub session_index: HashMap<String, SessionIndexEntry>,
}

#[derive(Clone, Debug, Default)]
pub struct SessionMeta {
    pub session_id: String,
    pub title: String,
    pub last_prompt: String,
    pub work_dir: String,
    pub model: String,
    pub protocol: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SessionPathInfo {
    pub session_dir: String,
    pub session_id: String,
    pub work_dir_key: String,
    pub agent_id: String,
}

pub fn read_small_text(path: &str, max_bytes: u64) -> Option<String> {
    let stat = fs::stat(path).ok()?;
    if !stat.exists || !stat.is_file || stat.size_bytes <= 0 || stat.size_bytes as u64 > max_bytes {
        return None;
    }
    fs::read_text(path, max_bytes).ok()
}

pub fn load_root_metadata(root_path: &str) -> RootMetadata {
    let mut meta = RootMetadata::default();

    if let Some(raw) = read_small_text(&join_path(root_path, "config.toml"), MAX_CONFIG_BYTES) {
        meta.config = parse_config_toml(&raw);
    }

    if let Some(raw) = read_small_text(&join_path(root_path, "kimi.json"), MAX_INDEX_BYTES) {
        parse_kimi_json(&raw, &mut meta);
    }

    if let Some(raw) = read_small_text(
        &join_path(root_path, "session_index.jsonl"),
        MAX_INDEX_BYTES,
    ) {
        parse_session_index_jsonl(&raw, &mut meta);
    }

    meta
}

pub fn load_session_meta(session_dir: &str) -> SessionMeta {
    let mut meta = SessionMeta::default();
    if session_dir.is_empty() {
        return meta;
    }
    for filename in ["state.json", "metadata.json", "session.json"] {
        if let Some(raw) = read_small_text(&join_path(session_dir, filename), MAX_META_BYTES) {
            if let Ok(val) = serde_json::from_str::<Value>(&raw) {
                merge_session_meta_value(&val, &mut meta);
            }
        }
    }
    meta
}

fn first_non_empty_str<'a>(val: &'a Value, keys: &[&str]) -> Option<&'a str> {
    for key in keys {
        if let Some(s) = val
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

pub fn merge_session_meta_value(val: &Value, meta: &mut SessionMeta) {
    if meta.session_id.is_empty() {
        if let Some(s) = first_non_empty_str(val, &["sessionId", "session_id", "id"]) {
            meta.session_id = s.to_string();
        }
    }
    if meta.title.is_empty() {
        if let Some(s) = first_non_empty_str(val, &["title", "name", "customTitle", "custom_title"])
        {
            let cleaned = clean_title(s);
            if !cleaned.is_empty() {
                meta.title = cleaned;
            }
        }
    }
    if meta.last_prompt.is_empty() {
        if let Some(s) = first_non_empty_str(val, &["lastPrompt", "last_prompt", "firstPrompt"]) {
            let cleaned = clean_title(s);
            if !cleaned.is_empty() {
                meta.last_prompt = cleaned;
            }
        }
    }
    if meta.work_dir.is_empty() {
        if let Some(s) =
            first_non_empty_str(val, &["workDir", "work_dir", "cwd", "workspace", "projectPath"])
        {
            meta.work_dir = s.to_string();
        }
    }
    if meta.model.is_empty() {
        if let Some(s) = first_non_empty_str(val, &["model", "defaultModel", "default_model"]) {
            meta.model = s.to_string();
        }
    }
    if meta.protocol.is_empty() {
        if let Some(s) = first_non_empty_str(val, &["protocol", "apiType", "api_type"]) {
            meta.protocol = s.to_string();
        }
    }
}

pub fn parse_kimi_json(raw: &str, meta: &mut RootMetadata) {
    let Ok(val) = serde_json::from_str::<Value>(raw) else {
        return;
    };
    let Some(work_dirs) = val.get("work_dirs").and_then(Value::as_array) else {
        return;
    };
    for entry in work_dirs {
        let Some(path) = first_non_empty_str(entry, &["path", "work_dir", "cwd"]) else {
            continue;
        };
        let hash = md5_hex(path.as_bytes());
        meta.work_dir_by_key
            .entry(hash)
            .or_insert_with(|| path.to_string());
        if let Some(key) = first_non_empty_str(entry, &["key", "hash", "work_dir_key"]) {
            meta.work_dir_by_key
                .entry(key.to_string())
                .or_insert_with(|| path.to_string());
        }
        if let Some(sid) = first_non_empty_str(entry, &["last_session_id", "lastSessionId"]) {
            let rec = meta.session_index.entry(sid.to_string()).or_default();
            if rec.work_dir.is_empty() {
                rec.work_dir = path.to_string();
            }
        }
    }
}

pub fn parse_session_index_jsonl(raw: &str, meta: &mut RootMetadata) {
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(row) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let work_dir =
            first_non_empty_str(&row, &["workDir", "work_dir", "cwd", "workspace"]).unwrap_or("");
        if !work_dir.is_empty() {
            if let Some(wkey) =
                first_non_empty_str(&row, &["workDirKey", "work_dir_key", "workspaceId"])
            {
                meta.work_dir_by_key
                    .entry(wkey.to_string())
                    .or_insert_with(|| work_dir.to_string());
            }
            meta.work_dir_by_key
                .entry(md5_hex(work_dir.as_bytes()))
                .or_insert_with(|| work_dir.to_string());
        }
        if let Some(sid) = first_non_empty_str(&row, &["sessionId", "session_id", "id"]) {
            let entry = meta.session_index.entry(sid.to_string()).or_default();
            if !work_dir.is_empty() {
                entry.work_dir = work_dir.to_string();
            }
            if let Some(t) = first_non_empty_str(&row, &["title", "name"]) {
                let cleaned = clean_title(t);
                if !cleaned.is_empty() {
                    entry.title = cleaned;
                }
            }
            if let Some(lp) = first_non_empty_str(&row, &["lastPrompt", "last_prompt"]) {
                let cleaned = clean_title(lp);
                if !cleaned.is_empty() {
                    entry.last_prompt = cleaned;
                }
            }
        }
    }
}

/// 从 `wire.jsonl` / `context.jsonl` 的路径中提取 `session_dir`、`session_id`、`work_dir_key` 与 `agent_id`。
pub fn parse_session_path(file_path: &str) -> SessionPathInfo {
    let Some(parent) = parent_path(file_path) else {
        return SessionPathInfo {
            agent_id: "main".to_string(),
            ..Default::default()
        };
    };
    let parent_name = file_name(&parent).to_string();

    if let Some(grandparent) = parent_path(&parent) {
        let gp_name = file_name(&grandparent);
        if gp_name.eq_ignore_ascii_case("agents") || gp_name.eq_ignore_ascii_case("subagents") {
            if let Some(session_dir) = parent_path(&grandparent) {
                let agent_id = if parent_name.is_empty() {
                    "main".to_string()
                } else {
                    parent_name
                };
                let session_id = file_name(&session_dir).to_string();
                let work_dir_key = extract_work_dir_key(&session_dir);
                return SessionPathInfo {
                    session_dir,
                    session_id,
                    work_dir_key,
                    agent_id,
                };
            }
        }
    }

    let work_dir_key = extract_work_dir_key(&parent);
    SessionPathInfo {
        session_dir: parent,
        session_id: parent_name,
        work_dir_key,
        agent_id: "main".to_string(),
    }
}

fn extract_work_dir_key(session_dir: &str) -> String {
    let Some(up) = parent_path(session_dir) else {
        return String::new();
    };
    let name = file_name(&up);
    if name.is_empty()
        || name.eq_ignore_ascii_case("sessions")
        || name.eq_ignore_ascii_case(".kimi")
        || name.eq_ignore_ascii_case(".kimi-code")
    {
        return String::new();
    }
    name.to_string()
}

pub fn parse_timestamp_ms(val: &Value) -> Option<i64> {
    if let Some(num) = val.as_f64() {
        return normalize_epoch_number(num);
    }
    if let Some(s) = val.as_str() {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            return None;
        }
        if let Some(ms) = parse_rfc3339_ms(trimmed) {
            return Some(ms);
        }
        if let Ok(num) = trimmed.parse::<f64>() {
            return normalize_epoch_number(num);
        }
    }
    None
}

fn normalize_epoch_number(num: f64) -> Option<i64> {
    if !num.is_finite() || num <= 0.0 {
        return None;
    }
    if num >= 1e14 {
        Some((num / 1000.0).round() as i64)
    } else if num >= 1e11 {
        Some(num.round() as i64)
    } else if num >= 1e8 {
        Some((num * 1000.0).round() as i64)
    } else {
        None
    }
}

pub fn canonical_effort(raw: &str) -> Option<&'static str> {
    let norm: String = raw
        .trim()
        .chars()
        .filter(|c| !matches!(c, ' ' | '-' | '_' | '\t'))
        .map(|c| c.to_ascii_lowercase())
        .collect();
    match norm.as_str() {
        "off" => Some("off"),
        "none" => Some("none"),
        "minimal" => Some("minimal"),
        "xlow" | "extralow" => Some("xlow"),
        "low" => Some("low"),
        "medium" | "med" => Some("medium"),
        "high" => Some("high"),
        "xhigh" | "extrahigh" => Some("xhigh"),
        "max" => Some("max"),
        "ultra" => Some("ultra"),
        _ => None,
    }
}

pub fn clean_title(raw: &str) -> String {
    let collapsed: String = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let trimmed = collapsed.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("untitled") {
        return String::new();
    }
    trimmed.chars().take(80).collect()
}

/// 从字符串或 `ContentPart` 数组提取可读文本。
pub fn extract_text_from_value(val: &Value) -> String {
    if let Some(s) = val.as_str() {
        return s.to_string();
    }
    if let Some(arr) = val.as_array() {
        let mut out = String::new();
        for item in arr {
            if let Some(s) = item.as_str() {
                if !out.is_empty() && !s.is_empty() {
                    out.push('\n');
                }
                out.push_str(s);
                continue;
            }
            let kind = item.get("type").and_then(Value::as_str).unwrap_or("");
            if kind == "think" || kind == "thinking" {
                continue;
            }
            if let Some(t) = item
                .get("text")
                .or_else(|| item.get("content"))
                .and_then(Value::as_str)
            {
                if !out.is_empty() && !t.is_empty() {
                    out.push('\n');
                }
                out.push_str(t);
            }
        }
        return out;
    }
    if let Some(obj) = val.as_object() {
        if let Some(t) = obj
            .get("text")
            .or_else(|| obj.get("content"))
            .and_then(Value::as_str)
        {
            return t.to_string();
        }
    }
    String::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_session_paths_for_both_generations() {
        let modern = parse_session_path(
            "/home/alice/.kimi-code/sessions/proj-abc/sess-001/agents/main/wire.jsonl",
        );
        assert_eq!(modern.session_id, "sess-001");
        assert_eq!(modern.work_dir_key, "proj-abc");
        assert_eq!(modern.agent_id, "main");
        assert_eq!(
            modern.session_dir,
            "/home/alice/.kimi-code/sessions/proj-abc/sess-001"
        );

        let sub = parse_session_path(
            r"C:\Users\Alice\.kimi-code\sessions\wk1\s2\agents\explore-7\wire.jsonl",
        );
        assert_eq!(sub.session_id, "s2");
        assert_eq!(sub.work_dir_key, "wk1");
        assert_eq!(sub.agent_id, "explore-7");

        let legacy = parse_session_path(
            "/home/alice/.kimi/sessions/d41d8cd98f00b204e9800998ecf8427e/sess-99/wire.jsonl",
        );
        assert_eq!(legacy.session_id, "sess-99");
        assert_eq!(legacy.work_dir_key, "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(legacy.agent_id, "main");
    }

    #[test]
    fn parses_various_timestamp_formats() {
        assert_eq!(
            parse_timestamp_ms(&serde_json::json!(1770983426.420942)),
            Some(1770983426421)
        );
        assert_eq!(
            parse_timestamp_ms(&serde_json::json!(1770983426420i64)),
            Some(1770983426420)
        );
        assert_eq!(
            parse_timestamp_ms(&serde_json::json!("2026-03-15T10:20:30.123Z")),
            Some(1773570030123)
        );
    }
}
