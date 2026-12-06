use std::collections::HashMap;

use agent2api_collector_sdk::types::DiscoveredRoot;
use serde_json::{json, Value};

use crate::model::{
    build_scan_record, extract_tokens, infer_protocol, normalize_epoch_ms, parse_message_json,
    parse_session_json, MessageParseOutcome, SessionMeta,
};
use crate::preview::{assemble_preview, PreviewMessageRaw};

fn sample_root(kind: &str) -> DiscoveredRoot {
    DiscoveredRoot {
        path: "/home/dev/.local/share/opencode".to_string(),
        kind: kind.to_string(),
        kind_label: "OpenCode".to_string(),
        custom: false,
        exists: true,
    }
}

#[test]
fn parses_sqlite_assistant_message_with_cache_and_reasoning() {
    let data = json!({
        "role": "assistant",
        "providerID": "anthropic",
        "modelID": "claude-sonnet-4-20250514",
        "variant": "high",
        "path": { "cwd": "/work/repo", "root": "/work/repo" },
        "time": { "created": 1767036058000_i64, "completed": 1767036062500_i64 },
        "tokens": {
            "input": 420,
            "output": 310,
            "reasoning": 190,
            "cache": { "read": 12000, "write": 1500 }
        },
        "finish": "stop"
    });

    let outcome = parse_message_json(
        &data,
        Some("msg_01abc"),
        Some("ses_01xyz"),
        Some(1767036058000),
        1767036090000,
    );
    let MessageParseOutcome::Ready(msg) = outcome else {
        panic!("expected Ready, got {outcome:?}");
    };
    assert_eq!(msg.id, "msg_01abc");
    assert_eq!(msg.session_id, "ses_01xyz");
    assert_eq!(msg.provider_id, "anthropic");
    assert_eq!(msg.model_norm, "claude-sonnet-4-20250514");
    assert_eq!(msg.protocol, "anthropic");
    assert_eq!(msg.reasoning, "high");
    assert_eq!(msg.ts_ms, 1767036062500);
    assert_eq!(msg.duration_ms, 4500);
    // prompt_tokens = 420 + 12000 + 1500 = 13920; completion = 310 + 190 = 500
    assert_eq!(msg.tokens.prompt_tokens, 13920);
    assert_eq!(msg.tokens.completion_tokens, 500);
    assert_eq!(msg.tokens.cache_read_tokens, 12000);
    assert_eq!(msg.tokens.cache_creation_tokens, 1500);

    let meta = SessionMeta {
        title: "修复登录状态".to_string(),
        directory: "/work/repo".to_string(),
    };
    let rec = build_scan_record(
        &sample_root("cli"),
        msg,
        Some(&meta),
        "/home/dev/.local/share/opencode/opencode.db",
        "",
        42,
    );
    assert_eq!(rec.source_key, "opencode:cli:ses_01xyz:msg_01abc");
    assert_eq!(rec.conversation_title, "修复登录状态");
    assert_eq!(rec.workspace_uri, "/work/repo");
    assert_eq!(rec.step_index, 42);
    assert_eq!(rec.client, "OpenCode");
}

#[test]
fn parses_legacy_json_nested_model_and_matches_sqlite_source_key() {
    let legacy = json!({
        "id": "msg_01abc",
        "sessionID": "ses_01xyz",
        "role": "assistant",
        "timestamp": 1767036062,
        "model": {
            "providerID": "openai",
            "modelID": "openai/gpt-5.2"
        },
        "tokens": {
            "input": 200,
            "output": 100,
            "reasoning": 50,
            "cache": { "read": 800, "write": 0 }
        },
        "finish": "stop"
    });

    let MessageParseOutcome::Ready(msg) =
        parse_message_json(&legacy, None, None, None, 1767036090000)
    else {
        panic!("expected Ready");
    };
    assert_eq!(msg.provider_id, "openai");
    assert_eq!(msg.model_raw, "openai/gpt-5.2");
    assert_eq!(msg.model_norm, "gpt-5.2");
    assert_eq!(msg.protocol, "responses");
    assert_eq!(msg.ts_ms, 1767036062000);
    assert_eq!(msg.tokens.prompt_tokens, 1000);
    assert_eq!(msg.tokens.completion_tokens, 150);
    assert_eq!(msg.tokens.cache_read_tokens, 800);

    let rec = build_scan_record(
        &sample_root("cli"),
        msg,
        None,
        "",
        "/home/dev/.local/share/opencode/storage/message/ses_01xyz/msg_01abc.json",
        0,
    );
    assert_eq!(rec.source_key, "opencode:cli:ses_01xyz:msg_01abc");
}

#[test]
fn prevents_double_counting_when_total_proves_overlap() {
    let overlap_reasoning = json!({
        "tokens": {
            "input": 100,
            "output": 300,
            "reasoning": 120,
            "cache": { "read": 500, "write": 0 },
            "total": 900
        }
    });
    let tb = extract_tokens(&overlap_reasoning);
    assert_eq!(tb.prompt_tokens, 600);
    assert_eq!(tb.completion_tokens, 300);
    assert_eq!(tb.cache_read_tokens, 500);

    let separate = json!({
        "tokens": {
            "input": 100,
            "output": 300,
            "reasoning": 120,
            "cache": { "read": 500, "write": 80 },
            "total": 1100
        }
    });
    let tb2 = extract_tokens(&separate);
    assert_eq!(tb2.prompt_tokens, 680);
    assert_eq!(tb2.completion_tokens, 420);
    assert_eq!(tb2.cache_read_tokens, 500);
    assert_eq!(tb2.cache_creation_tokens, 80);

    let overlap_input = json!({
        "tokens": {
            "input": 1000,
            "output": 200,
            "reasoning": 0,
            "cache": { "read": 700, "write": 0 },
            "total": 1200
        }
    });
    let tb3 = extract_tokens(&overlap_input);
    assert_eq!(tb3.prompt_tokens, 1000);
    assert_eq!(tb3.completion_tokens, 200);
    assert_eq!(tb3.cache_read_tokens, 700);
}

#[test]
fn handles_in_progress_user_and_zero_token_edge_cases() {
    let now = 1_767_036_100_000_i64;

    let user_msg = json!({ "id": "msg_u1", "sessionID": "ses_1", "role": "user" });
    assert_eq!(
        parse_message_json(&user_msg, None, None, None, now),
        MessageParseOutcome::Ignore
    );

    let streaming = json!({
        "id": "msg_s1",
        "sessionID": "ses_1",
        "role": "assistant",
        "time": { "created": now - 5_000 },
        "tokens": { "input": 0, "output": 0, "cache": { "read": 0, "write": 0 } }
    });
    assert_eq!(
        parse_message_json(&streaming, None, None, None, now),
        MessageParseOutcome::InProgress
    );

    let empty_done = json!({
        "id": "msg_e1",
        "sessionID": "ses_1",
        "role": "assistant",
        "time": { "created": now - 10_000, "completed": now - 8_000 },
        "tokens": { "input": 0, "output": 0, "cache": { "read": 0, "write": 0 } },
        "error": { "name": "Aborted" }
    });
    assert_eq!(
        parse_message_json(&empty_done, None, None, None, now),
        MessageParseOutcome::Ignore
    );

    let old_incomplete = json!({
        "id": "msg_old1",
        "sessionID": "ses_1",
        "role": "assistant",
        "providerID": "google",
        "modelID": "gemini-2.5-pro",
        "time": { "created": now - 600_000 },
        "tokens": { "input": 500, "output": 120, "cache": { "read": 300, "write": 0 } }
    });
    let MessageParseOutcome::Ready(old_msg) =
        parse_message_json(&old_incomplete, None, None, None, now)
    else {
        panic!("expected Ready for aged message with tokens");
    };
    assert_eq!(old_msg.protocol, "gemini");
    assert_eq!(old_msg.tokens.prompt_tokens, 800);
    assert_eq!(old_msg.tokens.completion_tokens, 120);

    let negative = json!({
        "tokens": { "input": -10, "output": -5, "reasoning": -1, "cache": { "read": -3, "write": -2 } }
    });
    assert!(extract_tokens(&negative).is_empty());

    assert_eq!(normalize_epoch_ms(1_767_036_058), Some(1_767_036_058_000));
    assert_eq!(normalize_epoch_ms(1_767_036_058_000), Some(1_767_036_058_000));
    assert_eq!(
        normalize_epoch_ms(1_767_036_058_000_000),
        Some(1_767_036_058_000)
    );
    assert_eq!(normalize_epoch_ms(0), None);
}

#[test]
fn infers_protocols_and_parses_session_metadata() {
    assert_eq!(infer_protocol("anthropic", "claude-opus-4-6"), "anthropic");
    assert_eq!(infer_protocol("openai", "gpt-5"), "responses");
    assert_eq!(infer_protocol("google", "gemini-2.5-pro"), "gemini");
    assert_eq!(
        infer_protocol("google-vertex", "claude-sonnet-4"),
        "anthropic"
    );
    assert_eq!(
        infer_protocol("openrouter", "anthropic/claude-3.5-sonnet"),
        "chat_completions"
    );
    assert_eq!(infer_protocol("deepseek", "deepseek-chat"), "chat_completions");
    assert_eq!(infer_protocol("opencode", "claude-sonnet-4"), "anthropic");
    assert_eq!(infer_protocol("opencode", "gpt-5-codex"), "responses");
    assert_eq!(infer_protocol("opencode", "gemini-2.5-flash"), "gemini");

    let ses = json!({
        "id": "ses_4947",
        "directory": "/Users/dev/project",
        "title": "重构路由"
    });
    let (sid, meta) = parse_session_json(&ses).expect("valid session json");
    assert_eq!(sid, "ses_4947");
    assert_eq!(meta.title, "重构路由");
    assert_eq!(meta.directory, "/Users/dev/project");
}

#[test]
fn assembles_multiturn_preview_with_reasoning_and_tool_parts() {
    let messages = vec![
        PreviewMessageRaw {
            id: "msg_1".to_string(),
            role: "user".to_string(),
            sort_ts: 1000,
            inline_content: None,
        },
        PreviewMessageRaw {
            id: "msg_2".to_string(),
            role: "assistant".to_string(),
            sort_ts: 2000,
            inline_content: None,
        },
        PreviewMessageRaw {
            id: "msg_3".to_string(),
            role: "assistant".to_string(),
            sort_ts: 3000,
            inline_content: None,
        },
    ];

    let mut parts: HashMap<String, Vec<Value>> = HashMap::new();
    parts.insert(
        "msg_1".to_string(),
        vec![json!({ "type": "text", "text": "检查 README" })],
    );
    parts.insert(
        "msg_2".to_string(),
        vec![
            json!({ "type": "reasoning", "text": "先读取目录" }),
            json!({
                "type": "tool",
                "callID": "call_read_1",
                "tool": "read",
                "state": {
                    "status": "completed",
                    "input": { "path": "README.md" },
                    "output": "# OpenCode"
                }
            }),
        ],
    );
    parts.insert(
        "msg_3".to_string(),
        vec![
            json!({ "type": "reasoning", "text": "总结内容" }),
            json!({ "type": "text", "text": "README 已核对完毕。" }),
        ],
    );

    let out = assemble_preview(
        messages,
        &parts,
        "msg_3",
        "/tmp/opencode.db".to_string(),
        false,
    )
    .expect("preview should succeed");

    assert!(!out.truncated);
    assert_eq!(out.source_file, "/tmp/opencode.db");

    let req: Value = serde_json::from_str(&out.request_body).unwrap();
    let req_msgs = req["messages"].as_array().unwrap();
    assert_eq!(req_msgs.len(), 3);
    assert_eq!(req_msgs[0]["role"], "user");
    assert_eq!(req_msgs[0]["content"], "检查 README");
    assert_eq!(req_msgs[1]["role"], "assistant");
    assert_eq!(req_msgs[1]["reasoning_content"], "先读取目录");
    assert_eq!(req_msgs[1]["tool_calls"][0]["id"], "call_read_1");
    assert_eq!(req_msgs[2]["role"], "tool");
    assert_eq!(req_msgs[2]["tool_call_id"], "call_read_1");
    assert_eq!(req_msgs[2]["content"], "# OpenCode");

    let resp: Value = serde_json::from_str(&out.response_body).unwrap();
    let target_msg = &resp["choices"][0]["message"];
    assert_eq!(target_msg["role"], "assistant");
    assert_eq!(target_msg["content"], "README 已核对完毕。");
    assert_eq!(target_msg["reasoning_content"], "总结内容");
}
