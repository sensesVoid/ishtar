//! Generative-action gateway endpoint (GUI-04):
//! `POST /api/v1/generative/actions`.
//!
//! The dispatcher service (`ishtar_core::GenerativeActionService`)
//! owns validation order, handler dispatch, audit, and events; this
//! module only decodes the request and maps each typed outcome onto
//! the API error envelope:
//!
//! - stale registry hash → 409 `registry_version_mismatch`
//! - unknown action / invalid args / oversize → 422 with the stable
//!   GUI-02 code (`unknown_action`, `invalid_action_args` with a JSON
//!   `path`, `action_too_large`)
//! - missing message → 404 `not_found`; non-OpenUI message → 422
//!   `not_openui_message`
//! - over 30 actions/minute per session → 429 `rate_limited` with
//!   `Retry-After`
//!
//! Success answers `{ "status": "ok", "result": … }`. A failed action
//! never crashes the UI: the component reads the structured error.

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use ishtar_core::ports::{ActionError, RepoError};
use ishtar_core::services::{GenerativeActionRequest, GenerativeActionServiceError};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::error::ApiError;
use crate::state::AppState;

/// Request body for `POST /api/v1/generative/actions` (plan GUI-04).
#[derive(Debug, Deserialize)]
pub struct GenerativeActionRequestBody {
    pub message_id: Uuid,
    pub registry_hash: String,
    pub action: String,
    pub args: Value,
}

/// `POST /api/v1/generative/actions` — validate and dispatch one
/// generative-UI action.
pub async fn execute_action(
    State(state): State<AppState>,
    Json(request): Json<GenerativeActionRequestBody>,
) -> Result<Response, ApiError> {
    let result = state
        .generative_action_service()
        .execute(GenerativeActionRequest {
            message_id: request.message_id,
            registry_hash: request.registry_hash,
            action: request.action,
            args: request.args,
        })
        .await
        .map_err(map_service_error)?;
    Ok(Json(json!({ "status": "ok", "result": result })).into_response())
}

/// Map a dispatcher outcome onto the API error envelope.
fn map_service_error(error: GenerativeActionServiceError) -> ApiError {
    match error {
        GenerativeActionServiceError::Action(action) => map_action_error(action),
        GenerativeActionServiceError::MessageNotFound => ApiError::NotFound,
        GenerativeActionServiceError::NotOpenUiMessage => ApiError::GenerativeAction {
            status: StatusCode::UNPROCESSABLE_ENTITY.as_u16(),
            code: "not_openui_message",
            message: "message does not contain an openui part".to_owned(),
            details: json!({}),
        },
        GenerativeActionServiceError::RateLimited => ApiError::RateLimited {
            message: "too many generative actions for this session".to_owned(),
            retry_after: Some("60".to_owned()),
            details: json!({
                "retry_after": "60",
                "limit": ishtar_core::MAX_ACTIONS_PER_MINUTE,
                "window_seconds": 60,
            }),
        },
        GenerativeActionServiceError::Repo(error) => match error {
            RepoError::Validation(message) => ApiError::Validation(message),
            RepoError::NotFound => ApiError::NotFound,
            RepoError::Conflict(message) => ApiError::Conflict(message),
            RepoError::VersionConflict { expected, current } => ApiError::coded(
                409,
                "version_conflict",
                format!("version conflict: expected {expected}, current version is {current}"),
                json!({ "expected_version": expected, "current_version": current }),
            ),
            RepoError::Database(message) => ApiError::Internal(anyhow::anyhow!(message)),
        },
    }
}

/// Map a GUI-02 validation error onto its stable HTTP shape.
fn map_action_error(error: ActionError) -> ApiError {
    let status = match &error {
        ActionError::VersionMismatch { .. } => StatusCode::CONFLICT,
        ActionError::Unknown { .. }
        | ActionError::Invalid { .. }
        | ActionError::TooLarge { .. } => StatusCode::UNPROCESSABLE_ENTITY,
    };
    let details = match &error {
        ActionError::Unknown { name } => json!({ "action": name }),
        ActionError::Invalid { path, message } => {
            json!({ "path": path, "message": message })
        }
        ActionError::TooLarge {
            limit_bytes,
            actual_bytes,
        } => json!({ "limit_bytes": limit_bytes, "actual_bytes": actual_bytes }),
        ActionError::VersionMismatch { expected, actual } => {
            json!({ "expected": expected, "actual": actual })
        }
    };
    ApiError::GenerativeAction {
        status: status.as_u16(),
        code: error.code(),
        message: error.to_string(),
        details,
    }
}
