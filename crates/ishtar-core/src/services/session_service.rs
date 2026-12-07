//! Session lifecycle use cases (COR-02).
//!
//! An ISHTAR session maps 1:1 to an OpenCode session (ADR-002). Creation is
//! two-phase: insert the local row as `provisioning`, ask the gateway to
//! create the OpenCode session, then record the outcome locally
//! (`mark_active` on success, `mark_failed` on failure). Rename, archive,
//! restore, get, and list are local operations; archive additionally sends a
//! best-effort archive to the gateway, but the local archive is
//! authoritative.

use std::sync::Arc;

use ishtar_domain::session::{NewSession, Session, SessionStatus};
use serde_json::json;
use uuid::Uuid;

use crate::ports::{
    CreateGatewaySession, GatewayError, ModelGateway, ModelRef, ProjectRepository, RepoError,
    SessionRepository,
};

/// Maximum title length, mirrored by the `sessions.title` check constraint.
pub const MAX_TITLE: usize = 200;
/// Title generated when a create request omits one.
pub const DEFAULT_TITLE: &str = "New session";

/// Input to [`SessionService::create`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CreateSession {
    /// Optional; generated when omitted, validated (trimmed, 1–200) when set.
    pub title: Option<String>,
    pub project_id: Option<Uuid>,
    pub model: Option<ModelRef>,
    /// Passed through to the gateway; ISHTAR stores no agent column yet.
    pub agent: Option<String>,
}

/// Input to [`SessionService::update`] (PATCH semantics: `None` = unchanged).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct UpdateSession {
    pub title: Option<String>,
    pub status: Option<SessionStatus>,
}

/// Errors returned by the session use cases.
#[derive(Debug, thiserror::Error)]
pub enum SessionServiceError {
    #[error("invalid input: {0}")]
    Validation(String),
    #[error("not found")]
    NotFound,
    #[error("conflict: {0}")]
    Conflict(String),
    #[error("database error: {0}")]
    Database(String),
    /// The gateway rejected provisioning. The local session has already been
    /// marked `failed` (when `session_id` is set) so the caller can surface
    /// it and the user can retry.
    #[error("model gateway error: {error}")]
    Gateway {
        error: GatewayError,
        session_id: Option<Uuid>,
    },
}

impl From<RepoError> for SessionServiceError {
    fn from(error: RepoError) -> Self {
        match error {
            RepoError::Validation(message) => SessionServiceError::Validation(message),
            RepoError::NotFound => SessionServiceError::NotFound,
            RepoError::Conflict(message) => SessionServiceError::Conflict(message),
            RepoError::Database(message) => SessionServiceError::Database(message),
        }
    }
}

/// Session mapping and lifecycle, over the repository and gateway ports.
pub struct SessionService {
    sessions: Arc<dyn SessionRepository>,
    projects: Arc<dyn ProjectRepository>,
    gateway: Arc<dyn ModelGateway>,
}

impl SessionService {
    pub fn new(
        sessions: Arc<dyn SessionRepository>,
        projects: Arc<dyn ProjectRepository>,
        gateway: Arc<dyn ModelGateway>,
    ) -> Self {
        Self {
            sessions,
            projects,
            gateway,
        }
    }

    /// Create a session mapped 1:1 to a fresh OpenCode session.
    ///
    /// Validates the title (1–200 chars after trimming; generated when
    /// omitted) and that the project exists when supplied, inserts the local
    /// `provisioning` row, then calls the gateway. On gateway failure the
    /// row is marked `failed` with `last_error` and the mapped gateway error
    /// is returned (the API layer renders it as 502 for COR-02).
    pub async fn create(&self, request: CreateSession) -> Result<Session, SessionServiceError> {
        let title = validate_new_title(request.title.as_deref())?;
        let model = validate_model(request.model.clone())?;

        if let Some(project_id) = request.project_id
            && self.projects.get(project_id).await?.is_none()
        {
            return Err(SessionServiceError::NotFound);
        }

        let provisioning = self
            .sessions
            .create(NewSession {
                project_id: request.project_id,
                title: title.clone(),
                opencode_session_id: None,
                model_provider: model.as_ref().map(|model| model.provider_id.clone()),
                model_id: model.as_ref().map(|model| model.model_id.clone()),
                status: SessionStatus::Provisioning,
                metadata: json!({}),
            })
            .await?;

        let gateway_result = self
            .gateway
            .create_session(CreateGatewaySession {
                title: Some(title),
                model: model.clone(),
                agent: request.agent,
                metadata: json!({ "ishtar_session_id": provisioning.id }),
            })
            .await;

        let gateway_session = match gateway_result {
            Ok(session) if !session.id.trim().is_empty() => session,
            Ok(_) => {
                let error = GatewayError::Upstream(
                    502,
                    "gateway returned a session without an id".to_owned(),
                );
                return Err(self.fail_provisioning(provisioning.id, error).await);
            }
            Err(error) => {
                return Err(self.fail_provisioning(provisioning.id, error).await);
            }
        };

        match self
            .sessions
            .mark_active(
                provisioning.id,
                &gateway_session.id,
                gateway_session
                    .model_provider
                    .or_else(|| model.as_ref().map(|m| m.provider_id.clone())),
                gateway_session
                    .model_id
                    .or_else(|| model.as_ref().map(|m| m.model_id.clone())),
            )
            .await
        {
            Ok(session) => Ok(session),
            Err(RepoError::Conflict(message)) => {
                // Duplicate opencode_session_id: the mapping is rejected.
                // Record this attempt as failed rather than leaving it in
                // `provisioning` limbo, then surface the conflict.
                let _ = self.sessions.mark_failed(provisioning.id, &message).await;
                Err(SessionServiceError::Conflict(message))
            }
            Err(error) => Err(error.into()),
        }
    }

    /// Fetch one session or [`SessionServiceError::NotFound`].
    pub async fn get(&self, id: Uuid) -> Result<Session, SessionServiceError> {
        match self.sessions.get(id).await? {
            Some(session) => Ok(session),
            None => Err(SessionServiceError::NotFound),
        }
    }

    /// List sessions. `status = None` hides archived sessions.
    pub async fn list(
        &self,
        project_id: Option<Uuid>,
        status: Option<SessionStatus>,
    ) -> Result<Vec<Session>, SessionServiceError> {
        Ok(self.sessions.list(project_id, status).await?)
    }

    /// List the sessions of one project; the project must exist.
    pub async fn list_for_project(
        &self,
        project_id: Uuid,
        status: Option<SessionStatus>,
    ) -> Result<Vec<Session>, SessionServiceError> {
        if self.projects.get(project_id).await?.is_none() {
            return Err(SessionServiceError::NotFound);
        }
        self.list(Some(project_id), status).await
    }

    /// Rename a session (title trimmed; blank or over-long titles rejected).
    pub async fn rename(&self, id: Uuid, title: &str) -> Result<Session, SessionServiceError> {
        let title = validate_title(title)?;
        Ok(self.sessions.rename(id, &title).await?)
    }

    /// Soft-archive a session. The local archive is authoritative: the
    /// best-effort gateway archive is sent first and a gateway failure is
    /// logged, never fatal. Archiving an archived session is idempotent.
    pub async fn archive(&self, id: Uuid) -> Result<Session, SessionServiceError> {
        let session = self.get(id).await?;
        if session.status == SessionStatus::Archived {
            return Ok(session);
        }
        if let Some(opencode_session_id) = &session.opencode_session_id
            && let Err(error) = self.gateway.archive_session(opencode_session_id).await
        {
            tracing::warn!(
                session_id = %id,
                opencode_session_id = %opencode_session_id,
                error = %error,
                "gateway archive failed; local archive remains authoritative"
            );
        }
        Ok(self.sessions.archive(id).await?)
    }

    /// Apply a PATCH: an optional rename and/or status change.
    ///
    /// `provisioning` and `failed` are lifecycle-managed states and cannot be
    /// set directly; `archived` archives (see [`Self::archive`]) and
    /// `active` restores an archived session that has a gateway mapping.
    pub async fn update(
        &self,
        id: Uuid,
        update: UpdateSession,
    ) -> Result<Session, SessionServiceError> {
        let mut session = self.get(id).await?;

        if let Some(status) = update.status
            && matches!(status, SessionStatus::Provisioning | SessionStatus::Failed)
        {
            return Err(SessionServiceError::Validation(format!(
                "status '{}' is managed by provisioning and cannot be set directly",
                status.as_str()
            )));
        }

        if let Some(title) = &update.title {
            session = self.rename(id, title).await?;
        }

        match update.status {
            None => Ok(session),
            Some(SessionStatus::Archived) => self.archive(id).await,
            Some(SessionStatus::Active) => {
                if session.status == SessionStatus::Archived {
                    if session.opencode_session_id.is_none() {
                        return Err(SessionServiceError::Validation(
                            "cannot restore a session without a gateway mapping".to_owned(),
                        ));
                    }
                    Ok(self.sessions.restore(id).await?)
                } else if session.status == SessionStatus::Active {
                    Ok(session)
                } else {
                    Err(SessionServiceError::Validation(format!(
                        "session in status '{}' cannot be set to 'active' directly",
                        session.status.as_str()
                    )))
                }
            }
            // Provisioning/Failed were rejected above.
            Some(SessionStatus::Provisioning | SessionStatus::Failed) => {
                unreachable!("lifecycle-managed statuses rejected above")
            }
        }
    }

    /// Mark a provisioning attempt failed and build the gateway error to
    /// return. If recording the failure itself fails, the database error is
    /// surfaced instead — the gateway error alone would hide a broken store.
    async fn fail_provisioning(
        &self,
        session_id: Uuid,
        error: GatewayError,
    ) -> SessionServiceError {
        let last_error = error.to_string();
        match self.sessions.mark_failed(session_id, &last_error).await {
            Ok(_) => SessionServiceError::Gateway {
                error,
                session_id: Some(session_id),
            },
            Err(repo_error) => {
                tracing::error!(
                    session_id = %session_id,
                    error = %error,
                    repo_error = %repo_error,
                    "failed to record failed session provisioning"
                );
                repo_error.into()
            }
        }
    }
}

/// Validate a title supplied on create: `None` generates the default,
/// `Some` must trim to 1–200 characters.
fn validate_new_title(title: Option<&str>) -> Result<String, SessionServiceError> {
    match title {
        None => Ok(DEFAULT_TITLE.to_owned()),
        Some(title) => validate_title(title),
    }
}

/// Trim and validate a title that must be present.
fn validate_title(title: &str) -> Result<String, SessionServiceError> {
    let trimmed = title.trim();
    let len = trimmed.chars().count();
    if len == 0 {
        return Err(SessionServiceError::Validation(
            "title must not be blank".to_owned(),
        ));
    }
    if len > MAX_TITLE {
        return Err(SessionServiceError::Validation(format!(
            "title must be at most {MAX_TITLE} characters"
        )));
    }
    Ok(trimmed.to_owned())
}

/// Reject a model reference with blank provider/model ids.
fn validate_model(model: Option<ModelRef>) -> Result<Option<ModelRef>, SessionServiceError> {
    match model {
        None => Ok(None),
        Some(model) => {
            if model.provider_id.trim().is_empty() || model.model_id.trim().is_empty() {
                return Err(SessionServiceError::Validation(
                    "model provider_id and model_id must not be blank".to_owned(),
                ));
            }
            Ok(Some(ModelRef {
                provider_id: model.provider_id.trim().to_owned(),
                model_id: model.model_id.trim().to_owned(),
                variant: model.variant,
            }))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_title_generates_when_omitted_and_trims_when_present() {
        assert_eq!(validate_new_title(None).unwrap(), DEFAULT_TITLE);
        assert_eq!(validate_new_title(Some("  Hi ")).unwrap(), "Hi");
        assert!(matches!(
            validate_new_title(Some("   ")),
            Err(SessionServiceError::Validation(_))
        ));
        assert!(matches!(
            validate_new_title(Some(&"x".repeat(MAX_TITLE + 1))),
            Err(SessionServiceError::Validation(_))
        ));
        assert!(validate_new_title(Some(&"x".repeat(MAX_TITLE))).is_ok());
    }

    #[test]
    fn model_with_blank_ids_is_rejected() {
        assert!(validate_model(None).is_ok());
        assert!(matches!(
            validate_model(Some(ModelRef {
                provider_id: " ".to_owned(),
                model_id: "m".to_owned(),
                variant: None,
            })),
            Err(SessionServiceError::Validation(_))
        ));
    }
}
