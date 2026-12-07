//! Artifact repository port (COR-06).
//!
//! Implementations write the artifact row(s) and the domain event in one
//! transaction and publish the event only after commit (the pattern every
//! repository in `ishtar-database` follows).

use async_trait::async_trait;
use ishtar_domain::artifact::{Artifact, ArtifactVersion, NewArtifact, NewArtifactVersion};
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
}
