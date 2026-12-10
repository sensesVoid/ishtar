//! Audit-log port (FND-03 schema, GUI-04 use): append-only
//! `audit_logs` rows for generative-UI action calls.
//!
//! The Postgres implementation writes the audit row and its
//! `openui.action` domain event in one transaction and publishes the
//! committed envelope on the event bus afterwards (persist before
//! broadcast, ADR-006) — the same pattern every repository in
//! `ishtar-database` follows.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use ishtar_protocol::EventEnvelope;
use serde::Serialize;
use serde_json::Value;
use uuid::Uuid;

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

    /// EXT-06: recompute the audit hash chain and report the first
    /// mismatch (never payloads). The default fails honestly as
    /// unsupported; the Postgres implementation overrides it.
    async fn verify(&self) -> Result<AuditVerifyReport, RepoError> {
        let _ = self;
        Err(RepoError::Database(
            "audit verification is not supported by this repository".to_owned(),
        ))
    }
}

/// One persisted `audit_logs` row (EXT-06), as read for verification.
/// `hash`/`prev_hash` are `NULL` for the unchained legacy prefix
/// written before the hash chain existed.
#[derive(Clone, Debug, PartialEq)]
pub struct AuditLogRow {
    pub id: Uuid,
    pub actor_type: String,
    pub actor_id: Option<String>,
    pub action: String,
    pub target_type: String,
    pub target_id: Option<String>,
    pub payload: Value,
    pub created_at: DateTime<Utc>,
    pub prev_hash: Option<String>,
    pub hash: Option<String>,
}

/// The first detected chain break. Carries hashes and the row id
/// only — never the payload.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct AuditMismatch {
    pub id: String,
    pub expected_hash: Option<String>,
    pub actual_hash: Option<String>,
    pub expected_prev_hash: Option<String>,
    pub actual_prev_hash: Option<String>,
    pub reason: String,
}

/// Result of recomputing the audit hash chain (EXT-06).
///
/// Rows are verified in `(created_at, id)` order. Leading rows with
/// `hash IS NULL AND prev_hash IS NULL` are the tolerated legacy
/// prefix; the first hashed row anchors on the empty prev-hash.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct AuditVerifyReport {
    pub ok: bool,
    /// Chained rows examined (including a mismatching row, if any).
    pub checked: u64,
    pub legacy_prefix_count: u64,
    /// Rows carrying a hash in the verified input.
    pub chained_count: u64,
    pub total: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_mismatch: Option<AuditMismatch>,
}
