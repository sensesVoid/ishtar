//! Audit-log port (FND-03 schema, GUI-04 use): append-only
//! `audit_logs` rows for generative-UI action calls.
//!
//! The Postgres implementation writes the audit row and its
//! `openui.action` domain event in one transaction and publishes the
//! committed envelope on the event bus afterwards (persist before
//! broadcast, ADR-006) — the same pattern every repository in
//! `ishtar-database` follows.

use async_trait::async_trait;
use ishtar_protocol::EventEnvelope;
use serde_json::Value;

use super::RepoError;
use super::event_store::NewEvent;

/// One audit row for a dispatched generative action. `action` is the
/// stable audit action name (GUI-04 always records `openui.action`);
/// `target` identifies the session/message the call ran against.
#[derive(Clone, Debug, PartialEq)]
pub struct NewAuditRecord {
    pub actor_type: String,
    pub actor_id: Option<String>,
    pub action: String,
    pub target_type: String,
    pub target_id: Option<String>,
    pub payload: Value,
}

impl NewAuditRecord {
    /// An `openui.action` record for one dispatched call.
    pub fn openui_action(target_session_id: impl ToString, payload: Value) -> Self {
        Self {
            actor_type: "user".to_owned(),
            actor_id: None,
            action: "openui.action".to_owned(),
            target_type: "session".to_owned(),
            target_id: Some(target_session_id.to_string()),
            payload,
        }
    }
}

/// Persistence port for audit rows written together with their event.
#[async_trait]
pub trait AuditRepository: Send + Sync {
    /// Insert the audit row and append `event` in one transaction,
    /// publishing the committed envelope after commit. Returns the
    /// persisted event envelope.
    async fn record(
        &self,
        record: NewAuditRecord,
        event: NewEvent,
    ) -> Result<EventEnvelope, RepoError>;
}
