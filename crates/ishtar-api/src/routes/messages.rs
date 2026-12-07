//! Message endpoints (COR-03): prompt (202, streaming continues in the
//! background), projected transcript list/get, interrupt, and retry.

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use ishtar_core::ports::ModelRef;
use ishtar_core::services::{ChatServiceError, PromptOutcome, PromptRequest};
use ishtar_domain::message::{Message, MessagePart, MessageWithParts};
use serde::{Deserialize, Serialize};
use serde_json::json;
use uuid::Uuid;

use crate::error::ApiError;
use crate::state::AppState;

#[derive(Debug, Deserialize)]
pub struct PromptMessageRequest {
    pub text: String,
    /// Preferred model shape: `{"provider_id": …, "model_id": …}`.
    #[serde(default)]
    pub model: Option<ModelRef>,
    /// Flat alternative to `model`; both fields together form a model ref.
    #[serde(default)]
    pub model_provider: Option<String>,
    #[serde(default)]
    pub model_id: Option<String>,
    #[serde(default)]
    pub agent: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct RetryMessageRequest {
    pub message_id: Uuid,
}

#[derive(Debug, Default, Deserialize)]
pub struct ListMessagesParams {
    /// Resume after this message id (the previous page's last item).
    #[serde(default)]
    pub cursor: Option<String>,
}

/// Wire shape of one projected message with its ordered parts.
#[derive(Debug, Serialize)]
pub struct MessageView {
    pub id: Uuid,
    pub session_id: Uuid,
    pub opencode_message_id: Option<String>,
    pub role: String,
    pub status: String,
    pub model_provider: Option<String>,
    pub model_id: Option<String>,
    pub attempt: i32,
    pub content: serde_json::Value,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub parts: Vec<MessagePart>,
}

impl From<MessageWithParts> for MessageView {
    fn from(item: MessageWithParts) -> Self {
        let Message {
            id,
            session_id,
            opencode_message_id,
            role,
            status,
            model_provider,
            model_id,
            attempt,
            content,
            created_at,
        } = item.message;
        Self {
            id,
            session_id,
            opencode_message_id,
            role: role.as_str().to_owned(),
            status: status.as_str().to_owned(),
            model_provider,
            model_id,
            attempt,
            content,
            created_at,
            parts: item.parts,
        }
    }
}

/// `POST /api/v1/sessions/{id}/messages` — 202 while streaming continues
/// in the background consumer.
pub async fn prompt(
    State(state): State<AppState>,
    Path(session_id): Path<Uuid>,
    Json(request): Json<PromptMessageRequest>,
) -> Result<Response, ApiError> {
    let model = resolve_model(&request)?;
    let outcome = state
        .chat_service()
        .prompt(
            session_id,
            PromptRequest {
                text: request.text,
                model,
                agent: request.agent,
            },
        )
        .await
        .map_err(map_service_error)?;
    Ok((
        StatusCode::ACCEPTED,
        Json(prompt_response(session_id, &outcome)),
    )
        .into_response())
}

/// `GET /api/v1/sessions/{id}/messages?cursor=` — the projected
/// transcript (messages with parts), oldest first. The full remaining
/// transcript after `cursor` is returned, so `next_cursor` is `null`.
pub async fn list(
    State(state): State<AppState>,
    Path(session_id): Path<Uuid>,
    Query(params): Query<ListMessagesParams>,
) -> Result<Response, ApiError> {
    let cursor = match params.cursor.as_deref() {
        None => None,
        Some(raw) => Some(
            Uuid::parse_str(raw)
                .map_err(|_| ApiError::Validation(format!("invalid cursor '{raw}'")))?,
        ),
    };
    let items: Vec<MessageView> = state
        .chat_service()
        .list_messages(session_id, cursor)
        .await
        .map_err(map_service_error)?
        .into_iter()
        .map(MessageView::from)
        .collect();
    Ok(Json(json!({ "items": items, "next_cursor": null })).into_response())
}

/// `GET /api/v1/sessions/{id}/messages/{message_id}`
pub async fn get(
    State(state): State<AppState>,
    Path((session_id, message_id)): Path<(Uuid, Uuid)>,
) -> Result<Response, ApiError> {
    let item = state
        .chat_service()
        .get_message(session_id, message_id)
        .await
        .map_err(map_service_error)?;
    Ok(Json(MessageView::from(item)).into_response())
}

/// `POST /api/v1/sessions/{id}/interrupt` — 204 once the gateway accepted
/// the interrupt and the active message (if any) is marked interrupted.
pub async fn interrupt(
    State(state): State<AppState>,
    Path(session_id): Path<Uuid>,
) -> Result<Response, ApiError> {
    state
        .chat_service()
        .interrupt(session_id)
        .await
        .map_err(map_service_error)?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// `POST /api/v1/sessions/{id}/retry` with `{message_id}` — re-sends the
/// turn as the next attempt; 202 like a fresh prompt.
pub async fn retry(
    State(state): State<AppState>,
    Path(session_id): Path<Uuid>,
    Json(request): Json<RetryMessageRequest>,
) -> Result<Response, ApiError> {
    let outcome = state
        .chat_service()
        .retry(session_id, request.message_id)
        .await
        .map_err(map_service_error)?;
    Ok((
        StatusCode::ACCEPTED,
        Json(prompt_response(session_id, &outcome)),
    )
        .into_response())
}

fn prompt_response(session_id: Uuid, outcome: &PromptOutcome) -> serde_json::Value {
    json!({
        "message_id": outcome.message_id,
        "turn_id": outcome.turn_id,
        "assistant_message_id": outcome.assistant_message_id,
        "session_id": session_id,
    })
}

/// Resolve the `model` object or the flat `model_provider`/`model_id` pair.
fn resolve_model(request: &PromptMessageRequest) -> Result<Option<ModelRef>, ApiError> {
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

fn map_service_error(error: ChatServiceError) -> ApiError {
    match error {
        ChatServiceError::Validation(message) => ApiError::Validation(message),
        ChatServiceError::NotFound => ApiError::NotFound,
        ChatServiceError::Conflict(message) => ApiError::Conflict(message),
        // COR-07 busy guard: one in-flight prompt per session.
        ChatServiceError::SessionBusy(message) => ApiError::SessionBusy(message),
        ChatServiceError::Database(message) => ApiError::Internal(anyhow::anyhow!(message)),
        // COR-07 stable gateway codes (incl. 429 + Retry-After).
        ChatServiceError::Gateway(error) => ApiError::from_gateway_error(error),
    }
}
