//! OpenCode SSE event normalization.
//!
//! OpenCode streams `data: {"id": ..., "type": ..., "data": {...}}` frames.
//! [`normalize`] turns one frame's payload into a [`GatewayEvent`] with a
//! [`GatewayEventKind`], keeping the raw `data` object as the payload.
//! Unknown types are preserved as `Unknown(raw)` so new OpenCode events
//! surface instead of vanishing.

use ishtar_core::{GatewayEvent, GatewayEventKind};
use serde_json::Value;

/// Event types requested from `GET /api/event` as repeated `types=`
/// query parameters (one per type).
///
/// Live finding (OpenCode 2.4.3, probed 2026-12-07): the server rejects a
/// comma-joined single `types=a,b,c` parameter with `400
/// InvalidRequestError` (it validates the whole string as one enum
/// value), and it rejects `session.usage.recorded`, which does not exist
/// in its event enum — the usage event is `session.usage.updated`.
/// Repeated `types=` parameters with the names below are accepted (200).
/// The full server enum also includes e.g. `session.step.*`,
/// `session.inbox.*`, `session.usage.updated`, `mcp.*`, and `server.*`;
/// only the chat-relevant subset is requested here.
pub const EVENT_TYPES: &[&str] = &[
    "session.created",
    "session.execution.started",
    "session.execution.succeeded",
    "session.execution.failed",
    "session.execution.interrupted",
    "session.text.started",
    "session.text.delta",
    "session.text.ended",
    "session.reasoning.started",
    "session.reasoning.delta",
    "session.reasoning.ended",
    "session.tool.input.started",
    "session.tool.called",
    "session.tool.success",
    "session.tool.failed",
    "permission.asked",
    "permission.replied",
    "session.usage.updated",
];

/// Map a raw OpenCode event type to its normalized kind.
///
/// A few tolerant aliases (`session.tool.succeeded`, `session.interrupted`,
/// bare `reasoning.delta`, …) are accepted because the committed fixtures
/// only exercise a subset of the live type names.
pub fn kind_for(raw_type: &str) -> GatewayEventKind {
    match raw_type {
        "session.created" => GatewayEventKind::SessionCreated,
        "session.execution.started" => GatewayEventKind::ExecutionStarted,
        "session.text.started" => GatewayEventKind::TextStarted,
        "session.text.delta" => GatewayEventKind::TextDelta,
        "session.text.ended" | "session.text.completed" => GatewayEventKind::TextEnded,
        "session.reasoning.started" | "reasoning.started" => GatewayEventKind::ReasoningStarted,
        "session.reasoning.delta" | "reasoning.delta" => GatewayEventKind::ReasoningDelta,
        "session.reasoning.ended" | "reasoning.ended" => GatewayEventKind::ReasoningEnded,
        "session.tool.input.started" => GatewayEventKind::ToolInputStarted,
        "session.tool.called" => GatewayEventKind::ToolCalled,
        "session.tool.success" | "session.tool.succeeded" => GatewayEventKind::ToolSucceeded,
        "session.tool.failed" | "session.tool.error" => GatewayEventKind::ToolFailed,
        "permission.asked" => GatewayEventKind::PermissionAsked,
        "permission.replied" => GatewayEventKind::PermissionReplied,
        "session.execution.succeeded" | "session.execution.completed" => {
            GatewayEventKind::ExecutionSucceeded
        }
        "session.execution.failed" => GatewayEventKind::ExecutionFailed,
        "session.execution.interrupted" | "session.interrupted" => {
            GatewayEventKind::ExecutionInterrupted
        }
        "session.usage.updated" | "session.usage.recorded" | "session.usage" => {
            GatewayEventKind::UsageRecorded
        }
        other => GatewayEventKind::Unknown(other.to_owned()),
    }
}

/// A parsed SSE frame before normalization.
#[derive(Clone, Debug, PartialEq)]
pub struct RawFrame {
    /// `event:` line, when the server sends one.
    pub event_name: Option<String>,
    /// `id:` line, when the server sends one.
    pub frame_id: Option<String>,
    /// Joined `data:` lines.
    pub data: String,
}

/// Parse one SSE frame (the text between blank lines).
pub fn parse_frame(frame: &str) -> Option<RawFrame> {
    let mut event_name = None;
    let mut frame_id = None;
    let mut data_lines: Vec<&str> = Vec::new();
    for line in frame.lines() {
        if let Some(value) = line.strip_prefix("data:") {
            data_lines.push(value.strip_prefix(' ').unwrap_or(value));
        } else if let Some(value) = line.strip_prefix("event:") {
            event_name = Some(value.trim().to_owned());
        } else if let Some(value) = line.strip_prefix("id:") {
            frame_id = Some(value.trim().to_owned());
        }
        // `:` comment (heartbeat) and unknown fields are ignored.
    }
    if data_lines.is_empty() {
        return None;
    }
    Some(RawFrame {
        event_name,
        frame_id,
        data: data_lines.join("\n"),
    })
}

/// Normalize a parsed frame into a [`GatewayEvent`].
///
/// The frame body is usually `{"id", "type", "data"}` JSON; a bare payload
/// with an `event:` line is also accepted. Returns `None` for non-JSON
/// bodies (heartbeats and keep-alives).
pub fn normalize(frame: &RawFrame) -> Option<GatewayEvent> {
    let parsed: Value = serde_json::from_str(&frame.data).ok()?;
    let raw_type = parsed
        .get("type")
        .and_then(Value::as_str)
        .or(frame.event_name.as_deref())
        .unwrap_or_default()
        .to_owned();
    let payload = parsed.get("data").cloned().unwrap_or(parsed.clone());
    let event_id = parsed
        .get("id")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
        .or_else(|| frame.frame_id.clone());
    let session_id = ["sessionID", "sessionId", "session_id"]
        .iter()
        .find_map(|key| payload.get(*key).and_then(Value::as_str))
        .map(ToOwned::to_owned);
    Some(GatewayEvent {
        event_id,
        session_id,
        kind: kind_for(&raw_type),
        payload,
    })
}

/// Normalize one raw `data:` body (test helper / simple callers).
pub fn normalize_data(data: &str) -> Option<GatewayEvent> {
    normalize(&RawFrame {
        event_name: None,
        frame_id: None,
        data: data.to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_all_documented_types() {
        let cases = [
            ("session.created", GatewayEventKind::SessionCreated),
            (
                "session.execution.started",
                GatewayEventKind::ExecutionStarted,
            ),
            ("session.text.started", GatewayEventKind::TextStarted),
            ("session.text.delta", GatewayEventKind::TextDelta),
            ("session.text.ended", GatewayEventKind::TextEnded),
            (
                "session.reasoning.started",
                GatewayEventKind::ReasoningStarted,
            ),
            ("session.reasoning.delta", GatewayEventKind::ReasoningDelta),
            ("session.reasoning.ended", GatewayEventKind::ReasoningEnded),
            (
                "session.tool.input.started",
                GatewayEventKind::ToolInputStarted,
            ),
            ("session.tool.called", GatewayEventKind::ToolCalled),
            ("session.tool.success", GatewayEventKind::ToolSucceeded),
            ("session.tool.failed", GatewayEventKind::ToolFailed),
            ("permission.asked", GatewayEventKind::PermissionAsked),
            ("permission.replied", GatewayEventKind::PermissionReplied),
            (
                "session.execution.succeeded",
                GatewayEventKind::ExecutionSucceeded,
            ),
            (
                "session.execution.failed",
                GatewayEventKind::ExecutionFailed,
            ),
            (
                "session.execution.interrupted",
                GatewayEventKind::ExecutionInterrupted,
            ),
            ("session.usage.updated", GatewayEventKind::UsageRecorded),
            ("session.usage.recorded", GatewayEventKind::UsageRecorded),
        ];
        for (raw, expected) in cases {
            assert_eq!(kind_for(raw), expected, "{raw}");
        }
        assert_eq!(
            kind_for("server.connected"),
            GatewayEventKind::Unknown("server.connected".to_owned())
        );
    }

    #[test]
    fn parses_and_normalizes_a_frame() {
        let frame = parse_frame(
            "data: {\"id\":\"evt_1\",\"type\":\"session.text.delta\",\"data\":{\"sessionID\":\"ses_1\",\"delta\":\"Hi\"}}",
        )
        .unwrap();
        let event = normalize(&frame).unwrap();
        assert_eq!(event.event_id.as_deref(), Some("evt_1"));
        assert_eq!(event.session_id.as_deref(), Some("ses_1"));
        assert_eq!(event.kind, GatewayEventKind::TextDelta);
        assert_eq!(event.payload["delta"], "Hi");
    }

    #[test]
    fn heartbeat_frames_yield_nothing() {
        assert!(parse_frame(": heartbeat").is_none());
        assert!(normalize_data("not json").is_none());
    }
}
