use std::collections::HashMap;

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscoveredRoot {
    pub path: String,
    pub kind: String,
    pub kind_label: String,
    #[serde(default)]
    pub custom: bool,
    #[serde(default)]
    pub exists: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileState {
    pub file_path: String,
    #[serde(default)]
    pub agent_id: String,
    #[serde(default)]
    pub mtime_ms: i64,
    #[serde(default)]
    pub size_bytes: i64,
    #[serde(default = "default_neg_one")]
    pub last_step_idx: i64,
    #[serde(default)]
    pub updated_at: i64,
}

fn default_neg_one() -> i64 {
    -1
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScanInput {
    #[serde(default)]
    pub roots: Vec<DiscoveredRoot>,
    #[serde(default)]
    pub auxiliary_roots: Vec<DiscoveredRoot>,
    #[serde(default)]
    pub file_states: HashMap<String, FileState>,
    #[serde(default)]
    pub force_rescan: bool,
    #[serde(default)]
    pub now_ms: i64,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ScanRecord {
    pub source_key: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub request_id: String,
    pub provider: String,
    pub client: String,
    pub root_kind: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub account_id: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub account_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account_email_hint: Option<String>,
    pub model: String,
    pub client_model: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub reasoning: String,
    /// 可选：该客户端直连上游时使用的原生协议标识（如 `gemini`、`anthropic`、`responses`、`chat_completions`）。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub protocol: String,
    pub ts: i64,
    pub duration_ms: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_response_ms: Option<i64>,
    pub prompt_tokens: i64,
    pub completion_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_creation_tokens: i64,
    pub conversation_id: String,
    pub conversation_title: String,
    pub workspace_uri: String,
    pub db_path: String,
    pub transcript_path: String,
    pub step_index: i64,
    pub response_id: String,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FileUpdate {
    pub file_path: String,
    pub mtime_ms: i64,
    pub size_bytes: i64,
    pub last_step_idx: i64,
}

#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ScanOutput {
    pub items: Vec<ScanRecord>,
    pub file_updates: Vec<FileUpdate>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub has_more: bool,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalDirectRef {
    pub request_id: String,
    pub agent_id: String,
    #[serde(default)]
    pub root_kind: String,
    #[serde(default)]
    pub source_key: String,
    #[serde(default)]
    pub conversation_id: String,
    #[serde(default)]
    pub conversation_title: String,
    #[serde(default)]
    pub workspace_uri: String,
    #[serde(default)]
    pub db_path: String,
    #[serde(default)]
    pub transcript_path: String,
    #[serde(default)]
    pub step_index: i64,
    #[serde(default)]
    pub response_id: String,
    #[serde(default)]
    pub ts: i64,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PreviewInput {
    pub reference: LocalDirectRef,
    #[serde(default)]
    pub roots: Vec<DiscoveredRoot>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PreviewOutput {
    pub request_body: String,
    pub response_body: String,
    pub truncated: bool,
    pub source_file: String,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackfillCandidate {
    pub row_id: i64,
    #[serde(default)]
    pub db_path: String,
    #[serde(default)]
    pub transcript_path: String,
    #[serde(default)]
    pub step_index: i64,
    #[serde(default)]
    pub response_id: String,
    #[serde(default)]
    pub model: String,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackfillInput {
    #[serde(default)]
    pub candidates: Vec<BackfillCandidate>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BackfillUpdate {
    pub row_id: i64,
    pub reasoning: String,
}

#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BackfillOutput {
    pub updates: Vec<BackfillUpdate>,
}
