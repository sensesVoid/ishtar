//! Artifact repository port (COR-06).
//!
//! Implementations write the artifact row(s) and the domain event in one
//! transaction and publish the event only after commit (the pattern every
//! repository in `ishtar-database` follows).
//!
//! AUT-04 adds: search, tags, provenance, soft-delete, quota, GC, preview.

use async_trait::async_trait;
use ishtar_domain::artifact::{
    Artifact, ArtifactLink, ArtifactVersion, NewArtifact, NewArtifactVersion, PurgedArtifact,
};
use uuid::Uuid;

use super::RepoError;

/// Persistence port for artifacts and their versions.
#[async_trait]
pub trait ArtifactRepository: Send + Sync {
    /// Insert an artifact and its first version, appending
    /// `artifact.created` in the same transaction.
    async fn create(
        &self,
        new: NewArtifact,
        version: NewArtifactVersion,
    ) -> Result<Artifact, RepoError>;
    /// Insert the next version (which must be `current_version + 1`),
    /// refresh the artifact's current-version metadata (`mime`, `size`,
    /// `sha256`), and append `artifact.versioned` in the same transaction.
    async fn add_version(
        &self,
        artifact_id: Uuid,
        mime: &str,
        version: NewArtifactVersion,
    ) -> Result<Artifact, RepoError>;
    /// Fetch one artifact (soft-deleted artifacts are invisible).
    async fn get(&self, id: Uuid) -> Result<Option<Artifact>, RepoError>;
    /// List artifacts, optionally filtered to one project. `None` lists
    /// every artifact including unfiled ones; soft-deleted are excluded.
    async fn list(&self, project_id: Option<Uuid>) -> Result<Vec<Artifact>, RepoError>;
    /// Fetch one version of an artifact by version number.
    async fn get_version(
        &self,
        artifact_id: Uuid,
        version: i32,
    ) -> Result<Option<ArtifactVersion>, RepoError>;
    /// List an artifact's versions in ascending version order.
    async fn list_versions(&self, artifact_id: Uuid) -> Result<Vec<ArtifactVersion>, RepoError>;

    // AUT-04: full artifact manager

    /// Search artifacts with full-text, tag, MIME, project, and date filters.
    #[allow(clippy::too_many_arguments)]
    async fn search(
        &self,
        query: &str,
        tags: &[String],
        mime: Option<&str>,
        project_id: Option<Uuid>,
        date_from: Option<chrono::DateTime<chrono::Utc>>,
        date_to: Option<chrono::DateTime<chrono::Utc>>,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<Artifact>, RepoError>;

    /// Update artifact metadata (description, tags). The description is
    /// presence-aware: `None` leaves it unchanged, `Some(None)` clears it,
    /// `Some(Some(text))` replaces it.
    async fn update_metadata(
        &self,
        id: Uuid,
        description: Option<Option<String>>,
        tags: Option<Vec<String>>,
    ) -> Result<Option<Artifact>, RepoError>;

    /// Add a tag to an artifact (max 20 tags, lowercase, 64 chars each).
    async fn add_tag(&self, id: Uuid, tag: &str) -> Result<Option<Artifact>, RepoError>;

    /// Remove a tag from an artifact.
    async fn remove_tag(&self, id: Uuid, tag: &str) -> Result<Option<Artifact>, RepoError>;

    /// Soft-delete an artifact (sets `deleted_at`).
    async fn soft_delete(&self, id: Uuid) -> Result<bool, RepoError>;

    /// Restore a soft-deleted artifact.
    async fn restore(&self, id: Uuid) -> Result<Option<Artifact>, RepoError>;

    /// Hard-delete an artifact and its versions (only if no live links).
    async fn purge(&self, id: Uuid) -> Result<bool, RepoError>;

    /// Create a provenance link between an artifact and a task/execution/message.
    async fn create_link(
        &self,
        artifact_id: Uuid,
        task_id: Option<Uuid>,
        execution_id: Option<Uuid>,
        message_id: Option<Uuid>,
        role: &str,
    ) -> Result<ArtifactLink, RepoError>;

    /// Get provenance links for an artifact.
    async fn get_links(&self, artifact_id: Uuid) -> Result<Vec<ArtifactLink>, RepoError>;

    /// Get artifacts linked to a task/execution/message.
    async fn get_linked_artifacts(
        &self,
        task_id: Option<Uuid>,
        execution_id: Option<Uuid>,
        message_id: Option<Uuid>,
    ) -> Result<Vec<Artifact>, RepoError>;

    /// Get project artifact byte count for quota enforcement.
    async fn get_project_size(&self, project_id: Uuid) -> Result<i64, RepoError>;

    /// Search artifacts with full-text and filters, returning count for pagination.
    async fn search_count(
        &self,
        query: &str,
        tags: &[String],
        mime: Option<&str>,
        project_id: Option<Uuid>,
        date_from: Option<chrono::DateTime<chrono::Utc>>,
        date_to: Option<chrono::DateTime<chrono::Utc>>,
    ) -> Result<i64, RepoError>;

    /// Fetch one artifact including soft-deleted rows (restore / purge /
    /// delete flows need to see rows `get` hides).
    async fn get_including_deleted(&self, id: Uuid) -> Result<Option<Artifact>, RepoError>;

    /// Every version's storage path (GC reconciliation).
    async fn list_all_version_paths(&self) -> Result<Vec<String>, RepoError>;

    /// Purge soft-deleted artifacts deleted before `cutoff` that no live
    /// provenance link references. Returns the purged artifacts with their
    /// blob paths so the caller can delete the files after commit.
    async fn purge_expired(
        &self,
        cutoff: chrono::DateTime<chrono::Utc>,
    ) -> Result<Vec<PurgedArtifact>, RepoError>;
}
