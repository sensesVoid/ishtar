//! Session repository port.

use async_trait::async_trait;
use ishtar_domain::session::{NewSession, Session};
use uuid::Uuid;

use super::RepoError;

/// Persistence port for sessions. Implementations that change state must append
/// the corresponding domain event in the same transaction.
#[async_trait]
pub trait SessionRepository: Send + Sync {
    async fn create(&self, new: NewSession) -> Result<Session, RepoError>;
    async fn get(&self, id: Uuid) -> Result<Option<Session>, RepoError>;
    async fn list(
        &self,
        project_id: Option<Uuid>,
        include_archived: bool,
    ) -> Result<Vec<Session>, RepoError>;
}
