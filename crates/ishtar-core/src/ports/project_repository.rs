//! Project repository port.

use async_trait::async_trait;
use ishtar_domain::project::{NewProject, Project, ProjectPatch};
use uuid::Uuid;

use super::RepoError;

/// Persistence port for projects. Implementations that change state must append
/// the corresponding domain event in the same transaction.
#[async_trait]
pub trait ProjectRepository: Send + Sync {
    async fn create(&self, new: NewProject) -> Result<Project, RepoError>;
    async fn get(&self, id: Uuid) -> Result<Option<Project>, RepoError>;
    async fn list(&self, include_archived: bool) -> Result<Vec<Project>, RepoError>;
    /// Apply a PATCH (name/description/instructions), appending
    /// `project.updated` in the same transaction.
    async fn update(&self, id: Uuid, patch: ProjectPatch) -> Result<Project, RepoError>;
    /// Soft-archive the project (`status = 'archived'`), appending
    /// `project.archived` in the same transaction. Sessions are untouched and
    /// remain readable.
    async fn archive(&self, id: Uuid) -> Result<Project, RepoError>;
}
