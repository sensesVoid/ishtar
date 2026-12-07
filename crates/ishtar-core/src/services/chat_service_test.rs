//! Unit tests for the chat service's payload extraction and gateway
//! message mirroring (COR-03). Included from `services/mod.rs` under
//! `#[cfg(test)]`; the database-backed behaviour tests live in
//! `crates/ishtar-api/tests/chat.rs`.

use ishtar_domain::message::{MessageRole, MessageStatus, OutputMode, PartType};
use serde_json::json;

use super::chat_service::{
    assistant_message_id, parse_mirrored_message, payload_delta, payload_model, tool_call_id,
};
use crate::ports::GatewayMessage;

#[test]
fn assistant_id_comes_from_assistant_fields_not_tool_id() {
    let payload = json!({"sessionID": "ses_1", "assistantMessageID": "msg_a", "id": "toolu_1"});
    assert_eq!(assistant_message_id(&payload), Some("msg_a"));

    // Tool events carry the tool call id in `id` â€” that is not a message id.
    let tool_only = json!({"sessionID": "ses_1", "id": "toolu_1", "name": "read"});
    assert_eq!(assistant_message_id(&tool_only), None);

    let snake = json!({"assistant_message_id": "msg_snake"});
    assert_eq!(assistant_message_id(&snake), Some("msg_snake"));
}

#[test]
fn tool_call_id_reads_id_and_aliases() {
    assert_eq!(tool_call_id(&json!({"id": "toolu_1"})), Some("toolu_1"));
    assert_eq!(
        tool_call_id(&json!({"toolCallID": "call_9"})),
        Some("call_9")
    );
    assert_eq!(tool_call_id(&json!({"name": "read"})), None);
}

#[test]
fn delta_prefers_delta_field_then_text() {
    assert_eq!(
        payload_delta(&json!({"delta": "Hel", "ordinal": 0})),
        Some("Hel")
    );
    assert_eq!(payload_delta(&json!({"text": "full"})), Some("full"));
    assert_eq!(payload_delta(&json!({"ordinal": 0})), None);
}

#[test]
fn model_reads_nested_object_and_flat_fields() {
    let nested = json!({"model": {"id": "m1", "providerID": "opencode"}});
    assert_eq!(
        payload_model(&nested),
        Some(("opencode".to_owned(), "m1".to_owned()))
    );
    let flat = json!({"providerID": "anthropic", "modelID": "claude-x"});
    assert_eq!(
        payload_model(&flat),
        Some(("anthropic".to_owned(), "claude-x".to_owned()))
    );
    assert_eq!(payload_model(&json!({"model": {"id": "only-id"}})), None);
}

#[test]
fn mirrored_user_message_reads_payload_or_top_level_text() {
    let from_payload = parse_mirrored_message(
        &GatewayMessage {
            id: "msg_u1".to_owned(),
            role: "user".to_owned(),
            raw: json!({"id": "msg_u1", "type": "user", "payload": {"text": "hello"}}),
        },
        OutputMode::Text,
    )
    .expect("user message mirrors");
    assert_eq!(from_payload.role, MessageRole::User);
    assert_eq!(from_payload.status, MessageStatus::Completed);
    assert_eq!(from_payload.parts.len(), 1);
    assert_eq!(from_payload.parts[0].part_type, PartType::Text);
    assert_eq!(from_payload.parts[0].content["text"], "hello");

    let from_top_level = parse_mirrored_message(
        &GatewayMessage {
            id: "msg_u2".to_owned(),
            role: "user".to_owned(),
            raw: json!({"id": "msg_u2", "type": "user", "text": "again"}),
        },
        OutputMode::Text,
    )
    .expect("user message mirrors");
    assert_eq!(from_top_level.parts[0].content["text"], "again");
}

#[test]
fn mirrored_assistant_parts_map_text_reasoning_and_tool() {
    let mirrored = parse_mirrored_message(
        &GatewayMessage {
            id: "msg_a1".to_owned(),
            role: "assistant".to_owned(),
            raw: json!({
                "id": "msg_a1",
                "type": "assistant",
                "model": {"id": "deepseek-v4.1-flash-free", "providerID": "opencode"},
                "content": [
                    {"type": "reasoning", "text": "thinking"},
                    {"type": "tool", "id": "call_1", "name": "read",
                     "state": {"status": "completed", "input": {"path": "a.md"},
                               "content": [{"type": "text", "text": "file"}]}},
                    {"type": "text", "text": "done"}
                ]
            }),
        },
        OutputMode::Text,
    )
    .expect("assistant message mirrors");

    assert_eq!(mirrored.role, MessageRole::Assistant);
    assert_eq!(mirrored.status, MessageStatus::Completed);
    assert_eq!(mirrored.model_provider.as_deref(), Some("opencode"));
    assert_eq!(
        mirrored.model_id.as_deref(),
        Some("deepseek-v4.1-flash-free")
    );
    assert_eq!(mirrored.parts.len(), 3);
    assert_eq!(mirrored.parts[0].part_type, PartType::Reasoning);
    assert_eq!(mirrored.parts[0].content["source_ordinal"], 0);
    assert_eq!(mirrored.parts[1].part_type, PartType::Tool);
    assert_eq!(mirrored.parts[1].content["tool_call_id"], "call_1");
    assert_eq!(mirrored.parts[1].content["name"], "read");
    assert_eq!(mirrored.parts[1].content["status"], "completed");
    assert_eq!(mirrored.parts[1].content["input"]["path"], "a.md");
    assert_eq!(mirrored.parts[2].part_type, PartType::Text);
    assert_eq!(mirrored.parts[2].content["text"], "done");
    assert_eq!(mirrored.parts[2].content["source_ordinal"], 0);
    assert_eq!(mirrored.content["text"], "done");
}

#[test]
fn mirrored_openui_assistant_parts_map_to_openui_parts() {
    let mirrored = parse_mirrored_message(
        &GatewayMessage {
            id: "msg_o1".to_owned(),
            role: "assistant".to_owned(),
            raw: json!({
                "id": "msg_o1",
                "type": "assistant",
                "content": [{"type": "text", "text": "root = Stack([])"}]
            }),
        },
        OutputMode::Openui,
    )
    .expect("openui assistant mirrors");
    assert_eq!(mirrored.output_mode, OutputMode::Openui);
    assert_eq!(mirrored.parts.len(), 1);
    assert_eq!(mirrored.parts[0].part_type, PartType::Openui);
    assert_eq!(mirrored.parts[0].content["text"], "root = Stack([])");
    assert_eq!(mirrored.parts[0].content["source_ordinal"], 0);
    assert_eq!(mirrored.content["text"], "root = Stack([])");
}

#[test]
fn mirrored_non_turn_messages_are_skipped() {
    for raw in [
        json!({"id": "msg_i", "type": "idle", "outcome": "succeeded"}),
        json!({"id": "msg_s", "type": "system"}),
    ] {
        let role = raw["type"].as_str().unwrap().to_owned();
        let skipped = parse_mirrored_message(
            &GatewayMessage {
                id: raw["id"].as_str().unwrap().to_owned(),
                role,
                raw,
            },
            OutputMode::Text,
        );
        assert!(skipped.is_none());
    }
}
