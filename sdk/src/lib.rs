//! Agent2API 本机采集插件 WASM SDK（零 WASI、严格断网、仅调用受控只读宿主接口）。

pub mod abi;
pub mod fs;
pub mod sqlite;
pub mod types;

pub use abi::{allocate, dispatch, host};
pub use serde_json::{json, Value};

pub const ABI_VERSION: i32 = 1;
pub type Result<T> = std::result::Result<T, Error>;

#[derive(Clone, Debug, serde::Deserialize, serde::Serialize)]
pub struct Error {
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
}

impl Error {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            code: None,
        }
    }

    pub fn coded(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            code: Some(code.into()),
        }
    }

    pub fn unsupported() -> Self {
        Self::coded("unsupported", "插件不支持此操作")
    }
}

pub fn now_ms() -> i64 {
    host("clock.now", Value::Null)
        .ok()
        .and_then(|v| v.as_i64())
        .unwrap_or(0)
}

pub fn platform() -> String {
    host("runtime.platform", Value::Null)
        .ok()
        .and_then(|v| v.as_str().map(ToString::to_string))
        .unwrap_or_else(|| "other".to_string())
}

pub fn parse_rfc3339_ms(raw: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(raw.trim())
        .ok()
        .map(|dt| dt.timestamp_millis())
}

/// 拼接目录和子段，自动保持原始路径分隔风格（兼容 Windows / UNC / POSIX）。
pub fn join_path(base: &str, seg: &str) -> String {
    let sep = if base.contains('\\') { '\\' } else { '/' };
    let clean_base = base.trim_end_matches(['/', '\\']);
    let clean_seg = seg.trim_start_matches(['/', '\\']);
    if clean_base.is_empty() {
        return clean_seg.to_string();
    }
    if clean_seg.is_empty() {
        return clean_base.to_string();
    }
    format!("{clean_base}{sep}{clean_seg}")
}

pub fn join_segments(base: &str, segs: &[&str]) -> String {
    let mut out = base.to_string();
    for seg in segs {
        out = join_path(&out, seg);
    }
    out
}

pub fn parent_path(path: &str) -> Option<String> {
    let trimmed = path.trim_end_matches(['/', '\\']);
    let pos = trimmed.rfind(['/', '\\'])?;
    if pos == 0 {
        return None;
    }
    Some(trimmed[..pos].to_string())
}

pub fn file_name(path: &str) -> &str {
    let trimmed = path.trim_end_matches(['/', '\\']);
    match trimmed.rfind(['/', '\\']) {
        Some(pos) => &trimmed[pos + 1..],
        None => trimmed,
    }
}

pub fn file_stem(path: &str) -> &str {
    let name = file_name(path);
    match name.rfind('.') {
        Some(pos) if pos > 0 => &name[..pos],
        _ => name,
    }
}

#[macro_export]
macro_rules! export_collector {
    ($handler:path) => {
        #[no_mangle]
        pub extern "C" fn a2a_abi_version() -> i32 {
            $crate::ABI_VERSION
        }

        #[no_mangle]
        pub extern "C" fn a2a_alloc(length: i32) -> i32 {
            $crate::allocate(length)
        }

        #[no_mangle]
        pub unsafe extern "C" fn a2a_call(pointer: i32, length: i32) -> i64 {
            $crate::dispatch(pointer, length, $handler)
        }
    };
}
