use serde::Deserialize;
use serde_json::json;

use crate::{host, Error, Result};

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StatInfo {
    #[serde(default)]
    pub exists: bool,
    #[serde(default)]
    pub is_file: bool,
    #[serde(default)]
    pub is_dir: bool,
    #[serde(default)]
    pub mtime_ms: i64,
    #[serde(default)]
    pub size_bytes: i64,
    #[serde(default)]
    pub fingerprint_mtime_ms: i64,
    #[serde(default)]
    pub fingerprint_size_bytes: i64,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DirEntry {
    pub name: String,
    pub path: String,
    #[serde(default)]
    pub is_file: bool,
    #[serde(default)]
    pub is_dir: bool,
    #[serde(default)]
    pub mtime_ms: i64,
    #[serde(default)]
    pub size_bytes: i64,
}

pub fn stat(path: &str) -> Result<StatInfo> {
    let val = host("fs.stat", json!({ "path": path }))?;
    serde_json::from_value(val).map_err(|e| Error::new(format!("解析文件状态失败：{e}")))
}

pub fn list_dir(path: &str, recursive: bool, extension: Option<&str>) -> Result<Vec<DirEntry>> {
    let mut params = json!({
        "path": path,
        "recursive": recursive,
    });
    if let Some(ext) = extension {
        params["extension"] = json!(ext);
    }
    let val = host("fs.list_dir", params)?;
    let entries = val
        .get("entries")
        .cloned()
        .unwrap_or_else(|| json!([]));
    serde_json::from_value(entries).map_err(|e| Error::new(format!("解析目录列表失败：{e}")))
}

pub fn read_text(path: &str, max_bytes: u64) -> Result<String> {
    let val = host(
        "fs.read_file",
        json!({
            "path": path,
            "encoding": "utf8",
            "maxBytes": max_bytes,
        }),
    )?;
    val.get("text")
        .and_then(|v| v.as_str())
        .map(ToString::to_string)
        .ok_or_else(|| Error::new("读取文本内容失败"))
}

pub fn read_text_range(path: &str, offset: u64, max_bytes: u64) -> Result<(String, i64, bool)> {
    let val = host(
        "fs.read_file",
        json!({
            "path": path,
            "encoding": "utf8",
            "offset": offset,
            "maxBytes": max_bytes,
            "allowTruncate": true,
        }),
    )?;
    let text = val
        .get("text")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let size = val.get("sizeBytes").and_then(|v| v.as_i64()).unwrap_or(0);
    let truncated = val
        .get("truncated")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    Ok((text, size, truncated))
}
