//! Project CRUD endpoints.

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use ishtar_core::ports::RepoError;
use ishtar_core::services::{ProjectServiceError, UpdateProject};
use ishtar_domain::project::NewProject;
use serde::{Deserialize, Deserializer};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::error::ApiError;
use crate::state::AppState;

#[derive(Debug, Deserialize)]
pub struct CreateProjectRequest {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub instructions: String,
}

#[derive(Debug, Default, Deserialize)]
pub struct UpdateProjectRequest {
    /// Absent = unchanged; present must trim to 1–120 chars.
    #[serde(default)]
    pub name: Option<String>,
    /// Absent = unchanged; explicit `null` clears the description. Plain
    /// `Option<Option<_>>` cannot tell absent from `null`, hence the custom
    /// deserializer below.
    #[serde(default, deserialize_with = "de_option_option_string")]
    pub description: Option<Option<String>>,
    #[serde(default)]
    pub instructions: Option<String>,
    /// Optional EXT-02 optimistic-concurrency guard; when present it
    /// must match or the update is a `version_conflict`.
    #[serde(default)]
    pub expected_version: Option<i32>,
}

#[derive(Debug, Deserialize)]
pub struct ListProjectsParams {
    #[serde(default)]
    pub include_archived: bool,
}

/// `POST /api/v1/projects`
pub async fn create(
    State(state): State<AppState>,
    Json(request): Json<CreateProjectRequest>,
) -> Result<Response, ApiError> {
    let new = NewProject {
        name: request.name,
        description: request.description,
        instructions: request.instructions,
    };
    let project = state.projects().create(new).await.map_err(map_repo_error)?;
    Ok((StatusCode::CREATED, Json(project)).into_response())
}

/// `GET /api/v1/projects`
pub async fn list(
    State(state): State<AppState>,
    Query(params): Query<ListProjectsParams>,
) -> Result<Response, ApiError> {
    let items = state
        .projects()
        .list(params.include_archived)
        .await
        .map_err(map_repo_error)?;
    Ok(Json(json!({ "items": items })).into_response())
}

/// `GET /api/v1/projects/{id}`
pub async fn get(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<Response, ApiError> {
    let project = state.projects().get(id).await.map_err(map_repo_error)?;
    match project {
        Some(project) => Ok(Json(project).into_response()),
        None => Err(ApiError::NotFound),
    }
}

/// `PATCH /api/v1/projects/{id}` — update name, description, instructions;
/// emits `project.updated`.
pub async fn update(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    Json(request): Json<UpdateProjectRequest>,
) -> Result<Response, ApiError> {
    let project = state
        .project_service()
        .update(
            id,
            UpdateProject {
                name: request.name,
                description: request.description,
                instructions: request.instructions,
                expected_version: request.expected_version,
            },
        )
        .await
        .map_err(map_service_error)?;
    Ok(Json(project).into_response())
}

/// `DELETE /api/v1/projects/{id}` — soft archive; the project leaves the
/// default list and emits `project.archived`, while its sessions (and the
/// project itself, read by id) remain readable.
pub async fn archive(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<Response, ApiError> {
    let project = state
        .project_service()
        .archive(id)
        .await
        .map_err(map_service_error)?;
    Ok(Json(project).into_response())
}

/// Deserialise a present `string | null` PATCH field: `null` becomes
/// `Some(None)` (clear) and a string becomes `Some(Some(..))`. Absent fields
/// never reach this function and take the `Default` (`None`, unchanged).
fn de_option_option_string<'de, D>(deserializer: D) -> Result<Option<Option<String>>, D::Error>
where
    D: Deserializer<'de>,
{
    match Value::deserialize(deserializer)? {
        Value::Null => Ok(Some(None)),
        Value::String(value) => Ok(Some(Some(value))),
        _ => Err(serde::de::Error::custom(
            "description must be a string or null",
        )),
    }
}

/// Translate a repository error into the API error envelope.
fn map_repo_error(error: RepoError) -> ApiError {
    match error {
        RepoError::Validation(message) => ApiError::Validation(message),
        RepoError::NotFound => ApiError::NotFound,
        RepoError::Conflict(message) => ApiError::Conflict(message),
        RepoError::VersionConflict { expected, current } => ApiError::coded(
            409,
            "version_conflict",
            format!("version conflict: expected {expected}, current version is {current}"),
            json!({ "expected_version": expected, "current_version": current }),
        ),
        // Driver detail is logged by `ApiError::Internal`, never returned.
        RepoError::Database(message) => ApiError::Internal(anyhow::anyhow!(message)),
    }
}

/// Translate a project-service error into the API error envelope.
fn map_service_error(error: ProjectServiceError) -> ApiError {
    match error {
        ProjectServiceError::Validation(message) => ApiError::Validation(message),
        ProjectServiceError::NotFound => ApiError::NotFound,
        ProjectServiceError::Conflict(message) => ApiError::Conflict(message),
        ProjectServiceError::VersionConflict { expected, current } => ApiError::coded(
            409,
            "version_conflict",
            format!("version conflict: expected {expected}, current version is {current}"),
            json!({ "expected_version": expected, "current_version": current }),
        ),
        ProjectServiceError::Database(message) => ApiError::Internal(anyhow::anyhow!(message)),
    }
}
