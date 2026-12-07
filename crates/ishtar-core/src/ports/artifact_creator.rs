//! Artifact port for the generative-action gateway (GUI-04): the
//! `ExportTable` handler creates draft CSV artifacts through
//! `ArtifactService` (COR-06) without the core crate depending on the
//! concrete service. `ishtar-artifacts` implements this port for
//! `ArtifactService`.

use async_trait::async_trait;
use ishtar_domain::artifact::Artifact;
use uuid::Uuid;

use super::RepoError;

/// The created CSV artifact, as reported back to the caller.
#[derive(Clone, Debug, PartialEq)]
pub struct CreatedArtifact {
    pub artifact: Artifact,
}

/// Creates and lists artifacts for generative actions.
#[async_trait]
pub trait ArtifactCreator: Send + Sync {
    /// Store `data` as a new draft CSV artifact (version 1) in the
    /// given project (`None` = unfiled). Size enforcement is the
    /// caller's job (GUI-04 caps exports at 10 MiB); the underlying
    /// service still applies its own ceiling.
    async fn create_csv_artifact(
        &self,
        project_id: Option<Uuid>,
        filename: &str,
        data: Vec<u8>,
    ) -> Result<CreatedArtifact, RepoError>;

    /// List artifacts for the `artifacts.list` read-only query.
    async fn list_artifacts(&self, project_id: Option<Uuid>) -> Result<Vec<Artifact>, RepoError>;

    /// AGT-02 (`artifact.create` tool): store `data` as a new draft
    /// artifact (version 1) with the given MIME type and optional
    /// kind override, in the given project (`None` = unfiled). Goes
    /// through the same upload path as [`Self::create_csv_artifact`]
    /// (blob first, artifact+version+`artifact.created` in one
    /// transaction); size enforcement is the service's ceiling.
    async fn create_artifact(
        &self,
        project_id: Option<Uuid>,
        filename: &str,
        mime: &str,
        kind: Option<&str>,
        data: Vec<u8>,
    ) -> Result<CreatedArtifact, RepoError>;
}
