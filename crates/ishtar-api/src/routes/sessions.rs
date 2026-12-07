//! Session endpoints (COR-02): ISHTAR sessions mapped 1:1 to OpenCode
//! sessions through [`SessionService`](ishtar_core::services::SessionService).

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use ishtar_core::ports::ModelRef;
use ishtar_core::services::{CreateSession, SessionServiceError, UpdateSession};
use ishtar_domain::session::SessionStatus;
use serde::{Deserialize, Deserializer};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::error::ApiError;
use crate::state::AppState;

#[derive(Debug, Deserialize)]
pub struct CreateSessionRequest {
    /// Optional; the service generates a title when omitted.
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub project_id: Option<Uuid>,
    /// Preferred model shape: `{"provider_id": …, "model_id": …}`.
    #[serde(default)]
    pub model: Option<ModelRef>,
    /// Flat alternative to `model`. Both fields together form a model ref;
    /// exactly one of them is a validation error (unless `model` is set).
    #[serde(default)]
    pub model_provider: Option<String>,
    #[serde(default)]
    pub model_id: Option<String>,
    #[serde(default)]
    pub agent: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub struct UpdateSessionRequest {
    #[serde(default)]
    pub title: Option<String>,
    /// Parsed strictly; unknown statuses are a validation error.
    #[serde(default)]
    pub status: Option<String>,
    /// COR-05 project change: absent = unchanged, explicit `null` removes the
    /// session from its project, a UUID moves it (and re-pushes the new
    /// project's context entries to the gateway). Plain `Option<Option<_>>`
    /// cannot tell absent from `null`, hence the custom deserializer below.
    #[serde(default, deserialize_with = "de_option_option_uuid")]
    pub project_id: Option<Option<Uuid>>,
}

#[derive(Debug, Default, Deserialize)]
pub struct ListSessionsParams {
    #[serde(default)]
    pub project_id: Option<Uuid>,
    #[serde(default)]
    pub status: Option<String>,
    /// Accepted for the list contract; pagination follows the messages
    /// projection in COR-03 (lists currently return every match).
    #[serde(default)]
    pub cursor: Option<String>,
}

/// `POST /api/v1/sessions`
pub async fn create(
    State(state): State<AppState>,
    Json(request): Json<CreateSessionRequest>,
) -> Result<Response, ApiError> {
    let model = resolve_model(&request)?;
    let session = state
        .session_service()
        .create(CreateSession {
            title: request.title,
            project_id: request.project_id,
            model,
            agent: request.agent,
        })
        .await
        .map_err(map_service_error)?;
    Ok((StatusCode::CREATED, Json(session)).into_response())
}

/// `GET /api/v1/sessions?project_id=&status=&cursor=`
pub async fn list(
    State(state): State<AppState>,
    Query(params): Query<ListSessionsParams>,
) -> Result<Response, ApiError> {
    let _ = &params.cursor;
    let status = parse_status(params.status.as_deref())?;
    let items = state
        .session_service()
        .list(params.project_id, status)
        .await
        .map_err(map_service_error)?;
    Ok(Json(json!({ "items": items, "next_cursor": null })).into_response())
}

/// `GET /api/v1/projects/{id}/sessions`
pub async fn list_for_project(
    State(state): State<AppState>,
    Path(project_id): Path<Uuid>,
    Query(params): Query<ListSessionsParams>,
) -> Result<Response, ApiError> {
    let _ = &params.cursor;
    let status = parse_status(params.status.as_deref())?;
    let items = state
        .session_service()
        .list_for_project(project_id, status)
        .await
        .map_err(map_service_error)?;
    Ok(Json(json!({ "items": items, "next_cursor": null })).into_response())
}

/// `GET /api/v1/sessions/{id}`
pub async fn get(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<Response, ApiError> {
    let session = state
        .session_service()
        .get(id)
        .await
        .map_err(map_service_error)?;
    Ok(Json(session).into_response())
}

/// `PATCH /api/v1/sessions/{id}` with `{title?, status?, project_id?}`
pub async fn update(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    Json(request): Json<UpdateSessionRequest>,
) -> Result<Response, ApiError> {
    let status = parse_status(request.status.as_deref())?;
    let session = state
        .session_service()
        .update(
            id,
            UpdateSession {
                title: request.title,
                status,
                project_id: request.project_id,
            },
        )
        .await
        .map_err(map_service_error)?;
    Ok(Json(session).into_response())
}

/// `DELETE /api/v1/sessions/{id}` — soft archive; the session stays readable
/// by id and under `?status=archived`.
pub async fn delete(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<Response, ApiError> {
    let session = state
        .session_service()
        .archive(id)
        .await
        .map_err(map_service_error)?;
    Ok(Json(session).into_response())
}

/// Deserialise a present `uuid | null` PATCH field: `null` becomes
/// `Some(None)` (clear) and a UUID string `Some(Some(..))`. Absent fields
/// never reach this function and take the `Default` (`None`, unchanged).
fn de_option_option_uuid<'de, D>(deserializer: D) -> Result<Option<Option<Uuid>>, D::Error>
where
    D: Deserializer<'de>,
{
    match Value::deserialize(deserializer)? {
        Value::Null => Ok(Some(None)),
        Value::String(value) => Uuid::parse_str(&value)
            .map(|id| Some(Some(id)))
            .map_err(|_| serde::de::Error::custom("project_id must be a UUID or null")),
        _ => Err(serde::de::Error::custom(
            "project_id must be a UUID or null",
        )),
    }
}

/// Resolve the `model` object or the flat `model_provider`/`model_id` pair.
fn resolve_model(request: &CreateSessionRequest) -> Result<Option<ModelRef>, ApiError> {
    if let Some(model) = &request.model {
        return Ok(Some(model.clone()));
    }
    match (&request.model_provider, &request.model_id) {
        (Some(provider_id), Some(model_id)) => Ok(Some(ModelRef {
            provider_id: provider_id.clone(),
            model_id: model_id.clone(),
            variant: None,
        })),
        (None, None) => Ok(None),
        _ => Err(ApiError::Validation(
            "model_provider and model_id must be supplied together".to_owned(),
        )),
    }
}

/// Parse a user-supplied status query/body value strictly.
fn parse_status(status: Option<&str>) -> Result<Option<SessionStatus>, ApiError> {
    match status {
        None => Ok(None),
        Some(value) => SessionStatus::parse(value).map(Some).ok_or_else(|| {
            ApiError::Validation(format!(
                "unknown session status '{value}'; expected one of provisioning, active, archived, failed"
            ))
        }),
    }
}

/// Translate a session-service error into the API error envelope.
///
/// Gateway failures during provisioning are 502 in COR-02 (the failed
/// session id travels in `details`); finer gateway mapping lands in COR-07.
fn map_service_error(error: SessionServiceError) -> ApiError {
    match error {
        SessionServiceError::Validation(message) => ApiError::Validation(message),
        SessionServiceError::NotFound => ApiError::NotFound,
        SessionServiceError::Conflict(message) => ApiError::Conflict(message),
        SessionServiceError::Database(message) => ApiError::Internal(anyhow::anyhow!(message)),
        SessionServiceError::Gateway { error, session_id } => {
            let mut details = json!({});
            if let Some(session_id) = session_id {
                details["session_id"] = json!(session_id);
                details["status"] = json!("failed");
            }
            ApiError::BadGateway {
                message: error.to_string(),
                details,
            }
        }
    }
}
