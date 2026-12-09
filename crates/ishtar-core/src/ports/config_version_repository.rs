//! Generic configuration-version port (EXT-02): one read model over
//! `config_versions` (workflow/schedule/project/settings snapshots) and
//! `agent_versions` (agent snapshots, never duplicated into
//! `config_versions`). Rollback for workflow/schedule is delegated to
//! the entity repositories that own those transactions (cron
//! validation/recomputation lives in the scheduler crate); project and
//! settings rollback run inside the Postgres config-version adapter.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::Value;
use uuid::Uuid;

/// One immutable configuration snapshot. `snapshot` is always the
/// secret-scrubbed form (see the config version service).
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ConfigVersion {
    pub id: Uuid,
    pub entity_type: String,
    pub entity_id: String,
    pub version: i32,
    pub snapshot: Value,
    pub actor: String,
    pub created_at: DateTime<Utc>,
}

/// Errors from the config-version persistence port. The API layer maps
/// these to the stable envelopes (`validation_error`, `not_found`,
/// `version_conflict`, …).
#[derive(Debug, thiserror::Error)]
pub enum ConfigRepoError {
    #[error("invalid {field}: {message}")]
    Validation { field: String, message: String },
    #[error("not found")]
    NotFound,
    #[error("version conflict: expected {expected}, current {current}")]
    VersionConflict { expected: i32, current: i32 },
    #[error("database error: {0}")]
    Database(String),
}

/// Persistence port for generic configuration versions.
#[async_trait]
pub trait ConfigVersionRepository: Send + Sync {
    /// All snapshots of one entity, newest version first. A deleted
    /// schedule keeps its readable history. Unknown entities are
    /// `NotFound`.
    async fn list_versions(
        &self,
        entity_type: &str,
        entity_id: &str,
    ) -> Result<Vec<ConfigVersion>, ConfigRepoError>;

    /// One snapshot by version number, or `NotFound`.
    async fn get_version(
        &self,
        entity_type: &str,
        entity_id: &str,
        version: i32,
    ) -> Result<ConfigVersion, ConfigRepoError>;

    /// Current entity version: the entity row's `version` for
    /// workflow/schedule/project/agent; the highest `config_versions`
    /// version (0 when none) for the settings singleton. `None` when
    /// the entity does not exist.
    async fn current_version(
        &self,
        entity_type: &str,
        entity_id: &str,
    ) -> Result<Option<i32>, ConfigRepoError>;

    /// Current settings singleton: `(current_version, values)` where
    /// `values` is the scrubbed `{key: value}` map from the `settings`
    /// table (empty when nothing was ever written).
    async fn get_settings(&self) -> Result<(i32, Value), ConfigRepoError>;

    /// Replace the settings singleton under optimistic concurrency,
    /// appending exactly one `config_versions` row (+ `settings.*` /
    /// `config.versioned` events) in the same transaction. `values`
    /// arrives already scrubbed by the service layer.
    async fn put_settings(
        &self,
        values: Value,
        expected_version: i32,
        actor: &str,
    ) -> Result<ConfigVersion, ConfigRepoError>;

    /// Atomic rollback for `project` and `settings` only: lock the
    /// entity row, check `expected_version`, apply the target
    /// snapshot, bump the entity version, append the new
    /// `config_versions` row and the entity + `config.rollback`
    /// events — all in one transaction. Other entity types are a
    /// validation error here (workflow/schedule rollback lives in
    /// their own repositories; agent rollback is EXT-01's).
    async fn rollback_simple(
        &self,
        entity_type: &str,
        entity_id: &str,
        target_version: i32,
        expected_version: i32,
        actor: &str,
    ) -> Result<ConfigVersion, ConfigRepoError>;
}

/// Workflow rollback port, implemented by the workflow repository
/// (the only place definition validation + DB tool policy lives).
#[async_trait]
pub trait WorkflowConfigRestore: Send + Sync {
    /// Atomically (under the workflow row lock): check
    /// `expected_version`, validate the snapshot definition, apply
    /// it, bump `workflows.version`, append the new `config_versions`
    /// row, and emit `workflow.updated` + `config.rollback` events.
    async fn restore_workflow(
        &self,
        id: Uuid,
        target_version: i32,
        snapshot: &Value,
        expected_version: i32,
        actor: &str,
    ) -> Result<ConfigVersion, ConfigRepoError>;
}

/// Schedule rollback port, implemented by the schedule repository
/// (cron validation + `next_run_at` recomputation live there).
#[async_trait]
pub trait ScheduleConfigRestore: Send + Sync {
    /// Atomically (under the job row lock): check
    /// `expected_version`, validate the snapshot fields, apply them,
    /// recompute `next_run_at`, bump `scheduled_jobs.version`,
    /// append the new `config_versions` row, and emit
    /// `schedule.updated` + `config.rollback` events.
    async fn restore_schedule(
        &self,
        id: Uuid,
        target_version: i32,
        snapshot: &Value,
        expected_version: i32,
        actor: &str,
    ) -> Result<ConfigVersion, ConfigRepoError>;
}
