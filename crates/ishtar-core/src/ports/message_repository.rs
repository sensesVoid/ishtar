//! Message repository port (COR-03): the persisted mirror of chat turns.
//!
//! The Postgres implementation writes each state change and its domain
//! event (`message.started`, `message.delta`, `message.completed`,
//! `message.failed`, `tool_call.*`) in one transaction and publishes the
//! committed envelope on the event bus afterwards (persist before
//! broadcast, ADR-006). Creating a message also advances the parent
//! session's `last_message_at` in the same transaction.
//!
//! Part identity for idempotent streaming: text/reasoning parts are keyed
//! by `(message_id, part_type, source_ordinal)` where `source_ordinal` is
//! the OpenCode segment ordinal stored in the part content; tool parts are
//! keyed by `tool_call_id`. Replayed deltas against a completed part are
//! ignored, so a gateway reconnect can safely re-deliver events.

use async_trait::async_trait;
use ishtar_domain::message::{
    Message, MessagePart, MessageRole, MessageStatus, MessageWithParts, NewMessage, OutputMode,
    PartType,
};
use serde_json::Value;
use uuid::Uuid;

use super::RepoError;

/// A message reconciled from `GET /api/session/{id}/message`: the final
/// authoritative projection the chat service mirrors into the store after
/// execution completes or the event stream reconnects.
#[derive(Clone, Debug, PartialEq)]
pub struct MirroredMessage {
    pub opencode_message_id: String,
    pub role: MessageRole,
    pub status: MessageStatus,
    pub model_provider: Option<String>,
    pub model_id: Option<String>,
    /// Attempt recorded when the mirror creates the row; existing rows keep
    /// their own attempt.
    pub attempt: i32,
    /// Compact projection, e.g. `{"text": "…"}`.
    pub content: Value,
    /// Output mode recorded when the mirror creates the row (GUI-06);
    /// existing rows keep their own mode.
    pub output_mode: OutputMode,
    pub parts: Vec<MirroredPart>,
}

/// One part of a [`MirroredMessage`], already normalized by the chat
/// service (`text`, `status`, plus `source_ordinal` / `tool_call_id` /
/// `name` / `input` / `output` where applicable).
#[derive(Clone, Debug, PartialEq)]
pub struct MirroredPart {
    pub part_type: PartType,
    pub content: Value,
    /// Part metadata (GUI-06); `{}` unless the mirror knows more.
    pub metadata: Value,
}

/// Parse-status values stored on an `openui` part (GUI-06): the server
/// validation verdict and the client renderer's report share one field.
pub mod openui_parse_status {
    /// The source validated (and/or rendered) successfully.
    pub const OK: &str = "ok";
    /// The source failed server validation or client rendering.
    pub const ERROR: &str = "error";
}

/// One `openui` part update (GUI-06): the server finalization after
/// `validate_response`, and the client's best-effort parse report
/// (`PATCH /api/v1/messages/{id}/parts/{part_id}`) both land here.
/// `None` fields are left unchanged; `error: Some(None)`-style clearing
/// is expressed by reporting a fresh `ok` status (which removes any
/// stored error).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct OpenUiPartUpdate {
    /// Replacement raw OpenUI Lang source; also marks the part completed.
    pub source: Option<String>,
    /// `openui_parse_status` value (`ok`/`error`).
    pub parse_status: Option<String>,
    /// Registry hash the source was validated/rendered against.
    pub registry_hash: Option<String>,
    /// Validation/render failure detail; stored only when the update
    /// reports `error` and an error is supplied.
    pub error: Option<String>,
    /// Optional rendered summary (metadata only).
    pub rendered_summary: Option<String>,
}

/// The tool lifecycle states a tool part moves through; `status` in the
/// part content mirrors these strings.
pub mod tool_status {
    /// Input streaming has begun (`session.tool.input.started`).
    pub const STARTED: &str = "started";
    /// The tool call has been dispatched (`session.tool.called`).
    pub const CALLED: &str = "called";
    /// The tool finished successfully (`session.tool.success`).
    pub const COMPLETED: &str = "completed";
    /// The tool failed (`session.tool.failed`).
    pub const FAILED: &str = "failed";
}

/// Persistence port for messages and their parts.
#[async_trait]
pub trait MessageRepository: Send + Sync {
    /// Insert a message and its parts, advance the session's
    /// `last_message_at`, and append `message.started`. A duplicate
    /// `(session_id, opencode_message_id)` is a [`RepoError::Conflict`].
    async fn create_message(&self, new: NewMessage) -> Result<Message, RepoError>;

    async fn get_message(&self, id: Uuid) -> Result<Option<Message>, RepoError>;

    /// One message with its parts in ordinal order.
    async fn get_message_with_parts(&self, id: Uuid)
    -> Result<Option<MessageWithParts>, RepoError>;

    /// Every message of a session (with parts), oldest first.
    async fn list_messages(&self, session_id: Uuid) -> Result<Vec<MessageWithParts>, RepoError>;

    /// Find a message by its OpenCode id within a session (the
    /// idempotency key for assistant messages).
    async fn get_by_opencode_message_id(
        &self,
        session_id: Uuid,
        opencode_message_id: &str,
    ) -> Result<Option<Message>, RepoError>;

    /// Bind an OpenCode message id (and optionally the model) to a local
    /// row that does not have one yet. Binding the same id again is a
    /// no-op; binding a different id is a [`RepoError::Conflict`]. Emits no
    /// event.
    async fn bind_opencode_message_id(
        &self,
        message_id: Uuid,
        opencode_message_id: &str,
        model_provider: Option<String>,
        model_id: Option<String>,
    ) -> Result<Message, RepoError>;

    /// Shallow-merge `patch` (a JSON object) into the message's
    /// `metadata` JSONB without emitting an event (MEM-03 memory
    /// provenance such as `memory_retrieval_id` / `memory:
    /// "unavailable"`). The default keeps existing fakes compiling; the
    /// Postgres repository overrides it.
    async fn merge_metadata(&self, _message_id: Uuid, _patch: Value) -> Result<Message, RepoError> {
        Err(RepoError::Database(
            "merge_metadata is not implemented by this repository".to_owned(),
        ))
    }

    /// The newest assistant message still in flight
    /// (`pending`/`streaming`), if any.
    async fn latest_streaming_assistant(
        &self,
        session_id: Uuid,
    ) -> Result<Option<Message>, RepoError>;

    /// Append one streamed delta to the message's current text/reasoning
    /// part (creating it at the next ordinal when needed) and append a
    /// `message.delta` event. A delta replayed against an already
    /// completed part is ignored and the existing part is returned.
    async fn append_delta(
        &self,
        message_id: Uuid,
        part_type: PartType,
        source_ordinal: Option<i64>,
        delta: &str,
    ) -> Result<MessagePart, RepoError>;

    /// Finalize one text/reasoning part: set its full text (when supplied)
    /// and mark it completed. Emits no event by itself — the caller
    /// completes the message.
    async fn finalize_part(
        &self,
        message_id: Uuid,
        part_type: PartType,
        source_ordinal: Option<i64>,
        final_text: Option<&str>,
    ) -> Result<MessagePart, RepoError>;

    /// Move a `pending`/`streaming` message to `completed`, appending
    /// `message.completed`. Returns whether the transition (and event)
    /// happened; already-terminal messages return `Ok(false)`.
    async fn complete_message(&self, message_id: Uuid) -> Result<bool, RepoError>;

    /// Create or update the message's tool part for one tool call and
    /// append the matching `tool_call.started` / `.completed` / `.failed`
    /// event (at most once per lifecycle transition). `status` is one of
    /// the [`tool_status`] constants.
    #[allow(clippy::too_many_arguments)]
    async fn upsert_tool_part(
        &self,
        message_id: Uuid,
        tool_call_id: Option<&str>,
        name: Option<&str>,
        input: Option<Value>,
        status: &str,
        output: Option<Value>,
        error: Option<String>,
    ) -> Result<MessagePart, RepoError>;

    /// Move a `pending`/`streaming` message to `failed`, record an `error`
    /// part when `error` is present, and append `message.failed`.
    /// Returns whether the transition happened.
    async fn mark_failed(&self, message_id: Uuid, error: Option<String>)
    -> Result<bool, RepoError>;

    /// Like [`Self::mark_failed`], but the error payload is structured JSON
    /// (COR-07: `{code, message, retry_after?}`). The default
    /// implementation reduces the value to its message string and
    /// delegates, so existing implementations keep working; the Postgres
    /// implementation stores the structured value on the error part.
    async fn mark_failed_with_details(
        &self,
        message_id: Uuid,
        error: Option<Value>,
    ) -> Result<bool, RepoError> {
        let message = error.as_ref().and_then(|value| {
            value
                .get("message")
                .and_then(Value::as_str)
                .or_else(|| value.get("error").and_then(Value::as_str))
                .or_else(|| value.as_str())
                .map(ToOwned::to_owned)
        });
        self.mark_failed(message_id, message).await
    }

    /// Move a `pending`/`streaming` message to `interrupted` and append
    /// `message.failed` with `reason: "interrupted"`. Returns whether the
    /// transition happened.
    async fn mark_interrupted(&self, message_id: Uuid) -> Result<bool, RepoError>;

    /// Update one `openui` part's source/validation outcome (GUI-06):
    /// merges `update` into the part content (source + status) and its
    /// `metadata` column (`registry_hash`, `parse_status`, `error`,
    /// `rendered_summary`), and appends an `openui.completed` event in
    /// the same transaction. A part that is not `openui` is a
    /// [`RepoError::Validation`]; a missing message/part is
    /// [`RepoError::NotFound`].
    async fn update_openui_part(
        &self,
        message_id: Uuid,
        part_id: Uuid,
        update: OpenUiPartUpdate,
    ) -> Result<MessagePart, RepoError>;

    /// Delete one terminal message's visible content and parts. A tombstone
    /// prevents OpenCode mirror reconciliation from restoring it.
    async fn delete_message(&self, session_id: Uuid, message_id: Uuid) -> Result<bool, RepoError>;

    /// Reconcile one gateway message into the store: create it (with
    /// `message.started` plus a terminal event when applicable) or update
    /// its model/status/parts in place. Terminal local states are never
    /// overwritten by a mirror.
    async fn mirror_message(
        &self,
        session_id: Uuid,
        mirrored: MirroredMessage,
    ) -> Result<Message, RepoError>;
}
