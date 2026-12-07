//! Session repository port.

use async_trait::async_trait;
use ishtar_domain::session::{NewSession, Session, SessionStatus};
use serde_json::Value;
use uuid::Uuid;

use super::RepoError;

/// Persistence port for sessions.
///
/// [`create`](SessionRepository::create) is a bare insert: the session
/// lifecycle service drives provisioning through the gateway and then calls
/// `mark_active` / `mark_failed`, which are the methods that append the
/// `session.created` / `session.failed` events. Every other mutating method
/// appends its corresponding domain event in the same transaction and
/// publishes it on the event bus after commit.
#[async_trait]
pub trait SessionRepository: Send + Sync {
    /// Insert a session row exactly as supplied (usually `provisioning`).
    /// A duplicate `opencode_session_id` is a [`RepoError::Conflict`].
    async fn create(&self, new: NewSession) -> Result<Session, RepoError>;
    async fn get(&self, id: Uuid) -> Result<Option<Session>, RepoError>;
    /// Find a session by its OpenCode session id (the gateway-event
    /// routing key for COR-03). The default keeps existing fakes compiling;
    /// the Postgres repository overrides it.
    async fn get_by_opencode_session_id(
        &self,
        _opencode_session_id: &str,
    ) -> Result<Option<Session>, RepoError> {
        Ok(None)
    }
    /// List sessions, newest first. `status = None` hides archived sessions;
    /// an explicit status (including `archived`) filters exactly.
    async fn list(
        &self,
        project_id: Option<Uuid>,
        status: Option<SessionStatus>,
    ) -> Result<Vec<Session>, RepoError>;
    /// Record a successful provisioning: store the OpenCode session id and
    /// model, set `active`, clear `last_error`, append `session.created`.
    async fn mark_active(
        &self,
        id: Uuid,
        opencode_session_id: &str,
        model_provider: Option<String>,
        model_id: Option<String>,
    ) -> Result<Session, RepoError>;
    /// Record a failed provisioning attempt: set `failed`, store
    /// `last_error`, append `session.failed`.
    async fn mark_failed(&self, id: Uuid, last_error: &str) -> Result<Session, RepoError>;
    /// Rename (title is trimmed and validated), append `session.updated`.
    async fn rename(&self, id: Uuid, title: &str) -> Result<Session, RepoError>;
    /// Soft-archive: set `archived` + `archived_at`, append `session.archived`.
    async fn archive(&self, id: Uuid) -> Result<Session, RepoError>;
    /// Undo an archive: set `active`, clear `archived_at`, append
    /// `session.updated`.
    async fn restore(&self, id: Uuid) -> Result<Session, RepoError>;
    /// Move a session to another project (or clear its project with `None`),
    /// appending `session.updated` in the same transaction. The default keeps
    /// existing fakes compiling; the Postgres repository overrides it.
    async fn set_project(
        &self,
        _id: Uuid,
        _project_id: Option<Uuid>,
    ) -> Result<Session, RepoError> {
        Err(RepoError::Database(
            "set_project is not implemented by this repository".to_owned(),
        ))
    }
    /// Merge one key into the session `metadata` JSONB without emitting an
    /// event (internal bookkeeping such as the project-context status the
    /// inspector surfaces). The default keeps existing fakes compiling; the
    /// Postgres repository overrides it.
    async fn merge_metadata(
        &self,
        _id: Uuid,
        _key: &str,
        _value: Value,
    ) -> Result<Session, RepoError> {
        Err(RepoError::Database(
            "merge_metadata is not implemented by this repository".to_owned(),
        ))
    }
}
