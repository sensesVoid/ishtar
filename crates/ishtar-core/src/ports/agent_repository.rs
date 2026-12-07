//! Agent repository port (AGT-01, ADR-010).
//!
//! ISHTAR owns agent definitions in Postgres (`agents` +
//! `agent_versions`); Mem_Gods owns skill definitions, referenced here by
//! id only. Implementations append the agent event and the immutable
//! version snapshot in the same transaction as the change and publish
//! the event only after commit (persist before broadcast, ADR-006).

use async_trait::async_trait;
use ishtar_domain::agent::{Agent, AgentConfig, AgentSnapshot, AgentStatus};
use uuid::Uuid;

/// Errors returned by the agent repository. Kept free of adapter types
/// so the core crate never depends on SQLx; the Postgres adapter maps
/// its native errors in.
#[derive(Debug, thiserror::Error)]
pub enum AgentRepoError {
    #[error("database error: {0}")]
    Database(String),
    #[error("invalid input: {0}")]
    Validation(String),
    #[error("agent not found")]
    NotFound,
    /// Optimistic-concurrency mismatch: the caller's `expected` version
    /// is stale; nothing was written.
    #[error("version conflict: expected {expected}, current {current}")]
    VersionConflict { expected: i32, current: i32 },
}

/// One page of agents, newest first.
#[derive(Clone, Debug, PartialEq)]
pub struct AgentPage {
    pub items: Vec<Agent>,
    /// Resume token for the next page (the last item's id), when more
    /// agents remain after this page.
    pub next_cursor: Option<Uuid>,
}

/// Persistence port for agents and their version history.
#[async_trait]
pub trait AgentRepository: Send + Sync {
    /// Insert an agent at version 1 with its first snapshot, appending
    /// `agent.created` in the same transaction.
    async fn create(&self, config: AgentConfig) -> Result<Agent, AgentRepoError>;

    /// Fetch one agent by id.
    async fn get(&self, id: Uuid) -> Result<Option<Agent>, AgentRepoError>;

    /// List agents newest first, optionally filtered to one status and
    /// resumed after `cursor` (the previous page's last agent id).
    async fn list(
        &self,
        status: Option<AgentStatus>,
        cursor: Option<Uuid>,
        limit: u32,
    ) -> Result<AgentPage, AgentRepoError>;

    /// Replace the full config guarded by `expected_version`: bumps the
    /// version, appends the new immutable snapshot, and appends
    /// `agent.updated` — all atomically. A stale `expected_version`
    /// returns [`AgentRepoError::VersionConflict`] and writes nothing.
    async fn update(
        &self,
        id: Uuid,
        expected_version: i32,
        config: AgentConfig,
    ) -> Result<Agent, AgentRepoError>;

    /// Change only the status (still versioned: bumps the version and
    /// appends a full snapshot). `expected_version`, when supplied, is
    /// checked the same way as in [`AgentRepository::update`].
    async fn set_status(
        &self,
        id: Uuid,
        expected_version: Option<i32>,
        status: AgentStatus,
    ) -> Result<Agent, AgentRepoError>;

    /// List an agent's version snapshots in ascending version order.
    /// Unknown agents return [`AgentRepoError::NotFound`].
    async fn list_versions(&self, id: Uuid) -> Result<Vec<AgentSnapshot>, AgentRepoError>;
}
