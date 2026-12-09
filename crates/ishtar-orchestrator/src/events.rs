//! OpenCode → ISHTAR event mapping for agent executions (AGT-03,
//! architecture §8 catalogue).
//!
//! Pure mapping: [`map_event`] turns one normalized [`GatewayEvent`]
//! into zero or more ISHTAR events (type + payload). The runner owns
//! side effects (status transitions, sinks, budgets); this module
//! owns only translation, so the mapping is exhaustively testable.
//!
//! | OpenCode | ISHTAR |
//! |---|---|
//! | `session.execution.started` | `execution.started` |
//! | `session.text.started` | `message.started` (part_type text) |
//! | `session.text.delta` | `message.delta` (part_type text) |
//! | `session.text.ended` | `message.completed` (part_type text) |
//! | `session.reasoning.*` | `message.*` (part_type reasoning) |
//! | `session.tool.input.started` | `tool_call.started` |
//! | `session.tool.called` | `tool_call.started` (args update; runner dedupes) |
//! | `session.tool.success` | `tool_call.completed` |
//! | `session.tool.failed` | `tool_call.failed` |
//! | `permission.asked` | `approval.requested` |
//! | `permission.replied` | `approval.decided` |
//! | `session.execution.succeeded` | `execution.completed` |
//! | `session.execution.failed` | `execution.failed` |
//! | `session.execution.interrupted` | `execution.event` {kind: interrupted} |
//! | `session.usage.updated` | `usage.recorded` (internal) |
//! | unknown | — (tolerated, no event) |
//!
//! Payloads carry execution/task/agent ids and the mapped content
//! (deltas, tool args/results, permission payload) for the local,
//! authenticated event log; the execution token never appears here.

use ishtar_core::ports::{EventStore, GatewayEvent, GatewayEventKind, NewEvent};
use ishtar_protocol::AggregateRef;
use serde_json::{Value, json};
use uuid::Uuid;

/// Identity context stamped onto every mapped event.
#[derive(Clone, Copy, Debug)]
pub struct EventContext {
    pub execution_id: Uuid,
    pub task_id: Uuid,
    pub agent_id: Uuid,
    pub project_id: Option<Uuid>,
}

/// One ISHTAR event produced by the mapping.
#[derive(Clone, Debug, PartialEq)]
pub struct MappedEvent {
    pub r#type: String,
    pub data: Value,
}

/// Map one normalized gateway event into ISHTAR events.
pub fn map_event(event: &GatewayEvent, ctx: &EventContext) -> Vec<MappedEvent> {
    let base = |extra: Value| -> Value {
        let mut data = json!({
            "execution_id": ctx.execution_id,
            "task_id": ctx.task_id,
            "agent_id": ctx.agent_id,
        });
        if let Some(project_id) = ctx.project_id {
            data["project_id"] = json!(project_id);
        }
        if let Some(session_id) = &event.session_id {
            data["opencode_session_id"] = json!(session_id);
        }
        if let Some(event_id) = &event.event_id {
            data["gateway_event_id"] = json!(event_id);
        }
        if let (Some(target), Some(source)) = (data.as_object_mut(), extra.as_object()) {
            for (key, value) in source {
                target.insert(key.clone(), value.clone());
            }
        }
        data
    };
    let one = |r#type: &str, extra: Value| {
        vec![MappedEvent {
            r#type: r#type.to_owned(),
            data: base(extra),
        }]
    };
    let payload = &event.payload;

    match &event.kind {
        GatewayEventKind::SessionCreated => Vec::new(),
        GatewayEventKind::ExecutionStarted => one("execution.started", json!({})),
        GatewayEventKind::TextStarted => one(
            "message.started",
            json!({ "part_type": "text", "message_id": message_id(payload) }),
        ),
        GatewayEventKind::TextDelta => one(
            "message.delta",
            json!({
                "part_type": "text",
                "message_id": message_id(payload),
                "delta": payload_delta(payload).unwrap_or_default(),
            }),
        ),
        GatewayEventKind::TextEnded => one(
            "message.completed",
            json!({
                "part_type": "text",
                "message_id": message_id(payload),
                "text": payload_final_text(payload),
            }),
        ),
        GatewayEventKind::ReasoningStarted => one(
            "message.started",
            json!({ "part_type": "reasoning", "message_id": message_id(payload) }),
        ),
        GatewayEventKind::ReasoningDelta => one(
            "message.delta",
            json!({
                "part_type": "reasoning",
                "message_id": message_id(payload),
                "delta": payload_delta(payload).unwrap_or_default(),
            }),
        ),
        GatewayEventKind::ReasoningEnded => one(
            "message.completed",
            json!({
                "part_type": "reasoning",
                "message_id": message_id(payload),
                "text": payload_final_text(payload),
            }),
        ),
        GatewayEventKind::ToolInputStarted | GatewayEventKind::ToolCalled => one(
            "tool_call.started",
            json!({
                "tool_call_id": tool_call_id(payload),
                "tool_key": tool_key(payload),
                "args": payload_tool_input(payload),
            }),
        ),
        GatewayEventKind::ToolSucceeded => one(
            "tool_call.completed",
            json!({
                "tool_call_id": tool_call_id(payload),
                "tool_key": tool_key(payload),
                "args": payload_tool_input(payload),
                "result": payload_tool_output(payload),
            }),
        ),
        GatewayEventKind::ToolFailed => one(
            "tool_call.failed",
            json!({
                "tool_call_id": tool_call_id(payload),
                "tool_key": tool_key(payload),
                "args": payload_tool_input(payload),
                "error": error_text(payload),
            }),
        ),
        GatewayEventKind::PermissionAsked => {
            let request = permission_request(payload);
            one(
                "approval.requested",
                json!({
                    "request_id": request.request_id,
                    "action": request.action,
                    "tool_key": request.tool_key,
                    "target": request.target,
                    "payload": payload.clone(),
                }),
            )
        }
        GatewayEventKind::PermissionReplied => one(
            "approval.decided",
            json!({
                "request_id": permission_request_id(payload),
                "decision": permission_reply(payload),
                "payload": payload.clone(),
            }),
        ),
        GatewayEventKind::ExecutionSucceeded => one("execution.completed", json!({})),
        GatewayEventKind::ExecutionFailed => one(
            "execution.failed",
            json!({ "error": error_text(payload).or_else(|| Some(payload.to_string())) }),
        ),
        GatewayEventKind::ExecutionInterrupted => {
            one("execution.event", json!({ "kind": "interrupted" }))
        }
        GatewayEventKind::UsageRecorded => {
            one("usage.recorded", json!({ "usage": payload_usage(payload) }))
        }
        GatewayEventKind::Unknown(_) => Vec::new(),
    }
}

/// Aggregate for execution-family events in the durable log.
pub const EXECUTION_AGGREGATE: &str = "execution";
/// Aggregate for task-family events (memory/approval receipts).
pub const TASK_AGGREGATE: &str = "task";

/// [`ExecutionEventSink`] backed by the durable [`EventStore`]:
/// persist-before-broadcast is the store's contract (ADR-006).
#[derive(Clone)]
pub struct EventStoreEventSink {
    events: std::sync::Arc<dyn EventStore>,
}

impl EventStoreEventSink {
    pub fn new(events: std::sync::Arc<dyn EventStore>) -> Self {
        Self { events }
    }
}

#[async_trait::async_trait]
impl crate::runner::ExecutionEventSink for EventStoreEventSink {
    async fn emit(&self, event: NewExecutionEvent) {
        let draft = NewEvent::new(
            event.r#type,
            AggregateRef {
                r#type: event.aggregate_type,
                id: event.aggregate_id,
            },
            scrub_execution_token(event.data),
        );
        if let Err(error) = self.events.append(draft).await {
            tracing::warn!(error = %error, "failed to persist execution event");
        }
    }
}

/// One event handed to an [`ExecutionEventSink`](crate::runner::ExecutionEventSink).
#[derive(Clone, Debug)]
pub struct NewExecutionEvent {
    pub r#type: String,
    pub aggregate_type: String,
    pub aggregate_id: Uuid,
    pub data: Value,
}

/// Permission request extracted from a `permission.asked` payload.
///
/// Live OpenCode names vary by version (verified tolerant aliases in
/// `ishtar-models`); the extraction prefers, in order:
/// request id — `requestID`/`requestId`/`id`/`permissionID`;
/// action — `permission`/`action`/`tool`/`name`;
/// target — `pattern`/`target`/`resource`(s).
#[derive(Clone, Debug, PartialEq)]
pub struct PermissionRequestInfo {
    pub request_id: Option<String>,
    pub action: Option<String>,
    pub tool_key: Option<String>,
    pub target: Option<String>,
}

/// Extract the permission-request fields from an event payload.
pub fn permission_request(payload: &Value) -> PermissionRequestInfo {
    let action = payload_str(payload, &["permission", "action"]).or_else(|| {
        payload
            .get("payload")
            .and_then(|nested| payload_str(nested, &["permission", "action"]))
    });
    let tool_key = payload_str(payload, &["tool", "toolName", "tool_name", "name"])
        .or_else(|| {
            payload
                .get("payload")
                .and_then(|nested| payload_str(nested, &["tool", "toolName", "tool_name", "name"]))
        })
        .or_else(|| {
            payload
                .get("metadata")
                .and_then(|nested| payload_str(nested, &["tool", "toolName", "tool_name", "name"]))
        });
    let nested_payload = payload.get("payload");
    PermissionRequestInfo {
        request_id: permission_request_id(payload),
        action: action.map(str::to_owned),
        tool_key: tool_key.map(str::to_owned),
        target: payload_str(payload, &["pattern", "target", "resource"])
            .or_else(|| {
                nested_payload
                    .and_then(|nested| payload_str(nested, &["pattern", "target", "resource"]))
            })
            .or_else(|| {
                payload_str(
                    payload.get("metadata").unwrap_or(&Value::Null),
                    &["pattern", "target", "resource", "path", "url"],
                )
            })
            .or_else(|| {
                payload
                    .get("patterns")
                    .and_then(Value::as_array)
                    .and_then(|items| items.first().and_then(Value::as_str))
            })
            .or_else(|| {
                payload
                    .get("resources")
                    .and_then(Value::as_array)
                    .and_then(|items| items.first().and_then(Value::as_str))
            })
            .map(str::to_owned),
    }
}

/// Exact args for a native permission event, when present; `{}`
/// otherwise. Conservative aliases (`input`, `args`, `arguments`,
/// `metadata.input`, `metadata.args`, `metadata.arguments`,
/// `payload.input`, `payload.args`, `payload.arguments`); recursively
/// scrub `_execution_token`. Nothing is invented.
pub fn permission_args(payload: &Value) -> Value {
    fn extract(container: &Value) -> Option<Value> {
        for key in ["input", "args", "arguments"] {
            if let Some(value) = container.get(key) {
                return Some(value.clone());
            }
        }
        None
    }
    let found = extract(payload)
        .or_else(|| payload.get("metadata").and_then(extract))
        .or_else(|| payload.get("payload").and_then(extract))
        .unwrap_or_else(|| Value::Object(serde_json::Map::new()));
    scrub_execution_token(found)
}

/// OpenCode `tool_call_id` (when present) for a permission event.
pub fn permission_tool_call_id(payload: &Value) -> Option<String> {
    for container in [
        payload,
        payload.get("payload").unwrap_or(&Value::Null),
        payload.get("metadata").unwrap_or(&Value::Null),
    ] {
        for key in [
            "toolCallID",
            "toolCallId",
            "tool_call_id",
            "callID",
            "callId",
        ] {
            if let Some(text) = payload_str(container, &[key]) {
                return Some(text.to_owned());
            }
        }
    }
    None
}

/// OpenCode session id (top-level or nested `payload`).
pub fn permission_opencode_session_id(payload: &Value) -> Option<String> {
    ["sessionID", "sessionId", "session_id"]
        .iter()
        .find_map(|key| payload_str(payload, &[key]))
        .or_else(|| {
            let nested = payload.get("payload")?;
            ["sessionID", "sessionId", "session_id"]
                .iter()
                .find_map(|key| payload_str(nested, &[key]))
        })
        .map(str::to_owned)
}

pub fn permission_request_id(payload: &Value) -> Option<String> {
    permission_request_id_at(payload, 0)
}

fn permission_request_id_at(payload: &Value, depth: usize) -> Option<String> {
    if let Some(found) = payload_str(
        payload,
        &[
            "requestID",
            "requestId",
            "request_id",
            "permissionID",
            "permissionId",
            "id",
        ],
    ) {
        return Some(found.to_owned());
    }
    // `request_id` may be nested in `payload` (checkpoint); tolerate
    // `metadata` too.
    if depth < 2 {
        for key in ["payload", "metadata"] {
            if let Some(nested) = payload.get(key)
                && let Some(found) = permission_request_id_at(nested, depth + 1)
            {
                return Some(found);
            }
        }
    }
    None
}

fn permission_reply(payload: &Value) -> Option<String> {
    payload_str(payload, &["decision", "reply", "outcome", "status"]).map(str::to_owned)
}

/// The OpenCode assistant message id in a payload (never the bare
/// `id`, which is the tool-call id on tool events — COR-03 rule).
pub fn message_id(payload: &Value) -> Option<String> {
    payload_str(
        payload,
        &[
            "assistantMessageID",
            "assistantMessageId",
            "assistant_message_id",
            "messageID",
            "messageId",
            "message_id",
        ],
    )
    .map(str::to_owned)
}

/// OpenCode part id in a text/reasoning payload, when present
/// (`partID`/`partId`/`part_id` aliases; never the bare `id`).
pub fn part_id(payload: &Value) -> Option<String> {
    payload_str(payload, &["partID", "partId", "part_id"]).map(str::to_owned)
}

/// AUT-06 duplicate-replay key for text/reasoning events: the
/// message/part identity plus, for deltas, the delta text. Returns
/// `None` for non-message kinds and for payloads carrying neither a
/// part id nor a message id (legacy events are never deduped).
pub fn message_part_event_key(kind: &GatewayEventKind, payload: &Value) -> Option<String> {
    let (part_type, phase): (&str, &str) = match kind {
        GatewayEventKind::TextStarted => ("text", "started"),
        GatewayEventKind::TextDelta => ("text", "delta"),
        GatewayEventKind::TextEnded => ("text", "ended"),
        GatewayEventKind::ReasoningStarted => ("reasoning", "started"),
        GatewayEventKind::ReasoningDelta => ("reasoning", "delta"),
        GatewayEventKind::ReasoningEnded => ("reasoning", "ended"),
        _ => return None,
    };
    let identity = part_id(payload).or_else(|| message_id(payload))?;
    let delta = if phase == "delta" {
        payload_delta(payload).unwrap_or_default()
    } else {
        ""
    };
    Some(format!("{part_type}:{phase}:{identity}:{delta}"))
}

pub fn tool_call_id(payload: &Value) -> Option<String> {
    payload_str(
        payload,
        &[
            "toolCallID",
            "toolCallId",
            "tool_call_id",
            "callID",
            "callId",
            "id",
        ],
    )
    .map(str::to_owned)
}

pub fn tool_key(payload: &Value) -> Option<String> {
    payload_str(payload, &["name", "tool", "toolName", "tool_name"]).map(str::to_owned)
}

pub fn payload_delta(payload: &Value) -> Option<&str> {
    payload_str(payload, &["delta", "text"])
}

pub fn payload_final_text(payload: &Value) -> Option<&str> {
    payload_str(payload, &["text", "fullText", "full_text"])
}

pub fn payload_tool_input(payload: &Value) -> Option<Value> {
    ["input", "args", "arguments"]
        .iter()
        .find_map(|key| payload.get(*key).cloned())
        .map(scrub_execution_token)
}

pub fn payload_tool_output(payload: &Value) -> Option<Value> {
    ["content", "output", "result"]
        .iter()
        .find_map(|key| payload.get(*key).cloned())
        .map(scrub_execution_token)
}

/// Never persist the per-execution MCP token (or any other injected
/// execution-token key); recursively scrub. Prompt text, transcripts,
/// and tool payloads are otherwise preserved as emitted.
pub fn scrub_execution_token(value: Value) -> Value {
    match value {
        Value::Object(mut map) => {
            map.remove("_execution_token");
            map.remove("execution_token");
            for (_key, entry) in map.iter_mut() {
                let taken = std::mem::take(entry);
                *entry = scrub_execution_token(taken);
            }
            Value::Object(map)
        }
        Value::Array(items) => Value::Array(items.into_iter().map(scrub_execution_token).collect()),
        other => other,
    }
}

pub fn payload_usage(payload: &Value) -> Value {
    payload
        .get("usage")
        .cloned()
        .unwrap_or_else(|| payload.clone())
}

pub fn error_text(payload: &Value) -> Option<String> {
    if let Some(error) = payload.get("error") {
        if let Some(text) = error.as_str() {
            if !text.is_empty() {
                return Some(text.to_owned());
            }
        } else if let Some(text) = payload_str(error, &["message", "error"]) {
            return Some(text.to_owned());
        }
    }
    payload_str(payload, &["message", "reason"])
        .filter(|text| !text.is_empty())
        .map(ToOwned::to_owned)
}

/// First non-empty string field among `keys`.
pub fn payload_str<'a>(payload: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .find_map(|key| payload.get(*key).and_then(Value::as_str))
        .filter(|value| !value.is_empty())
}
