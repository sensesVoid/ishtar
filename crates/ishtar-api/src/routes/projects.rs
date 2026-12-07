//! Project CRUD endpoints.

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use ishtar_core::ports::RepoError;
use ishtar_domain::project::NewProject;
use serde::Deserialize;
use serde_json::json;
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

/// Translate a repository error into the API error envelope.
fn map_repo_error(error: RepoError) -> ApiError {
    match error {
        RepoError::Validation(message) => ApiError::Validation(message),
        RepoError::NotFound => ApiError::NotFound,
        RepoError::Conflict(message) => ApiError::Conflict(message),
        // Driver detail is logged by `ApiError::Internal`, never returned.
        RepoError::Database(message) => ApiError::Internal(anyhow::anyhow!(message)),
    }
}
