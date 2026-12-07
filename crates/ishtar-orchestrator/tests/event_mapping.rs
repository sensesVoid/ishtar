//! AGT-03 event-mapping tests: every gateway kind maps to the
//! architecture catalogue; permission payloads extract tolerantly;
//! unknown events produce nothing (tolerated).

use ishtar_core::ports::{GatewayEvent, GatewayEventKind};
use ishtar_orchestrator::events::{EventContext, map_event, permission_request};
use serde_json::json;
use uuid::Uuid;

fn ctx() -> EventContext {
    EventContext {
        execution_id: Uuid::now_v7(),
        task_id: Uuid::now_v7(),
        agent_id: Uuid::now_v7(),
        project_id: Some(Uuid::now_v7()),
    }
}

fn event(kind: GatewayEventKind, payload: serde_json::Value) -> GatewayEvent {
    GatewayEvent {
        event_id: Some("evt_1".to_owned()),
        session_id: Some("ses_1".to_owned()),
        kind,
        payload,
    }
}

fn types(events: &[ishtar_orchestrator::MappedEvent]) -> Vec<&str> {
    events.iter().map(|e| e.r#type.as_str()).collect()
}

#[test]
fn full_gateway_sequence_maps_to_ishtar_catalogue() {
    let ctx = ctx();
    let cases: Vec<(GatewayEventKind, serde_json::Value, Vec<&str>)> = vec![
        (
            GatewayEventKind::ExecutionStarted,
            json!({}),
            vec!["execution.started"],
        ),
        (
            GatewayEventKind::TextStarted,
            json!({"messageID":"msg_1"}),
            vec!["message.started"],
        ),
        (
            GatewayEventKind::TextDelta,
            json!({"messageID":"msg_1","delta":"Hel"}),
            vec!["message.delta"],
        ),
        (
            GatewayEventKind::TextEnded,
            json!({"messageID":"msg_1","text":"Hello"}),
            vec!["message.completed"],
        ),
        (
            GatewayEventKind::ReasoningStarted,
            json!({}),
            vec!["message.started"],
        ),
        (
            GatewayEventKind::ReasoningDelta,
            json!({"delta":"thinking"}),
            vec!["message.delta"],
        ),
        (
            GatewayEventKind::ReasoningEnded,
            json!({"text":"thought"}),
            vec!["message.completed"],
        ),
        (
            GatewayEventKind::ToolInputStarted,
            json!({"id":"call_1","name":"artifact.create"}),
            vec!["tool_call.started"],
        ),
        (
            GatewayEventKind::ToolCalled,
            json!({"id":"call_1","name":"artifact.create","input":{"name":"r"}}),
            vec!["tool_call.started"],
        ),
        (
            GatewayEventKind::ToolSucceeded,
            json!({"id":"call_1","name":"artifact.create","output":{"ok":true}}),
            vec!["tool_call.completed"],
        ),
        (
            GatewayEventKind::ToolFailed,
            json!({"id":"call_1","name":"artifact.create","error":{"message":"nope"}}),
            vec!["tool_call.failed"],
        ),
        (
            GatewayEventKind::ExecutionSucceeded,
            json!({}),
            vec!["execution.completed"],
        ),
        (
            GatewayEventKind::ExecutionFailed,
            json!({"error":"boom"}),
            vec!["execution.failed"],
        ),
        (
            GatewayEventKind::ExecutionInterrupted,
            json!({}),
            vec!["execution.event"],
        ),
        (
            GatewayEventKind::UsageRecorded,
            json!({"usage":{"input_tokens":3}}),
            vec!["usage.recorded"],
        ),
        (GatewayEventKind::SessionCreated, json!({}), vec![]),
        (
            GatewayEventKind::Unknown("server.connected".to_owned()),
            json!({}),
            vec![],
        ),
    ];
    for (kind, payload, expected) in cases {
        let mapped = map_event(&event(kind, payload), &ctx);
        assert_eq!(types(&mapped), expected);
        for mapped_event in &mapped {
            assert_eq!(
                mapped_event.data["execution_id"],
                json!(ctx.execution_id.to_string())
            );
            assert_eq!(mapped_event.data["task_id"], json!(ctx.task_id.to_string()));
            assert_eq!(mapped_event.data["gateway_event_id"], "evt_1");
        }
    }
}

#[test]
fn reasoning_and_text_deltas_carry_part_type() {
    let ctx = ctx();
    let text = map_event(
        &event(GatewayEventKind::TextDelta, json!({"delta":"hi"})),
        &ctx,
    );
    assert_eq!(text[0].data["part_type"], "text");
    assert_eq!(text[0].data["delta"], "hi");
    let reasoning = map_event(
        &event(GatewayEventKind::ReasoningDelta, json!({"delta":"hmm"})),
        &ctx,
    );
    assert_eq!(reasoning[0].data["part_type"], "reasoning");
}

#[test]
fn permission_asked_extracts_request_action_target_and_keeps_payload() {
    let ctx = ctx();
    let payload = json!({
        "requestID": "per_1",
        "sessionID": "ses_1",
        "permission": "filesystem.write",
        "pattern": "/ws/report.md",
        "args": { "path": "report.md" },
    });
    let info = permission_request(&payload);
    assert_eq!(info.request_id.as_deref(), Some("per_1"));
    assert_eq!(info.action.as_deref(), Some("filesystem.write"));
    assert_eq!(info.target.as_deref(), Some("/ws/report.md"));

    let mapped = map_event(
        &event(GatewayEventKind::PermissionAsked, payload.clone()),
        &ctx,
    );
    assert_eq!(types(&mapped), vec!["approval.requested"]);
    assert_eq!(mapped[0].data["request_id"], "per_1");
    assert_eq!(mapped[0].data["action"], "filesystem.write");
    assert_eq!(mapped[0].data["payload"], payload);

    // Alternate live spellings.
    let alt =
        permission_request(&json!({ "id": "per_2", "action": "shell.exec", "tool": "shell.exec" }));
    assert_eq!(alt.request_id.as_deref(), Some("per_2"));
    assert_eq!(alt.action.as_deref(), Some("shell.exec"));
    assert_eq!(alt.tool_key.as_deref(), Some("shell.exec"));
}

#[test]
fn permission_replied_maps_to_approval_decided() {
    let ctx = ctx();
    let mapped = map_event(
        &event(
            GatewayEventKind::PermissionReplied,
            json!({ "requestID": "per_1", "decision": "reject" }),
        ),
        &ctx,
    );
    assert_eq!(types(&mapped), vec!["approval.decided"]);
    assert_eq!(mapped[0].data["decision"], "reject");
}
