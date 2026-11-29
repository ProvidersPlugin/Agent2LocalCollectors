use base64::Engine;
use serde_json::{json, Value};

use crate::{host, Error, Result};

#[derive(Clone, Debug)]
pub struct QueryResult {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Value>>,
}

pub fn query(path: &str, sql: &str, params: &[Value]) -> Result<QueryResult> {
    let val = host(
        "sqlite.query",
        json!({
            "path": path,
            "sql": sql,
            "params": params,
        }),
    )?;
    let columns = val
        .get("columns")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default();
    let rows = val
        .get("rows")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|r| r.as_array().cloned().unwrap_or_default())
                .collect()
        })
        .unwrap_or_default();
    Ok(QueryResult { columns, rows })
}

pub fn cell_i64(cell: &Value) -> Option<i64> {
    cell.as_i64()
        .or_else(|| cell.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
}

pub fn cell_str(cell: &Value) -> Option<String> {
    if let Some(s) = cell.as_str() {
        return Some(s.to_string());
    }
    if let Some(bytes) = cell_bytes(cell) {
        return Some(String::from_utf8_lossy(&bytes).into_owned());
    }
    None
}

pub fn cell_bytes(cell: &Value) -> Option<Vec<u8>> {
    let b64 = cell.get("__bytes_b64").and_then(Value::as_str)?;
    base64::engine::general_purpose::STANDARD
        .decode(b64)
        .ok()
}

pub fn query_ok(path: &str, sql: &str, params: &[Value]) -> Option<QueryResult> {
    query(path, sql, params).ok()
}

#[allow(dead_code)]
fn _keep_error(_: Error) {}
