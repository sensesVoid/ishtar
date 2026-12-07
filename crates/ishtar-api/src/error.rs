//! API error type and the JSON error envelope.
//!
//! Every failure leaves the API as
//! `{"error":{"code","message","details","request_id"}}`. Internal errors are
//! logged with their cause and returned as a generic message.

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::Serialize;
use serde_json::{Value, json};
use uuid::Uuid;

// Request-scoped id, set by `request_id_middleware` and echoed in the error
// envelope and the `x-request-id` response header.
tokio::task_local! {
    static REQUEST_ID: String;
}

#[derive(Debug, thiserror::Error)]
pub enum ApiError {
    #[error("validation failed: {0}")]
    Validation(String),
    #[error("unauthorized")]
    Unauthorized,
    #[error("not found")]
    NotFound,
    #[error("conflict: {0}")]
    Conflict(String),
    #[error("payload too large: {0}")]
    PayloadTooLarge(String),
    #[error("preview is not allowed for content type: {0}")]
    PreviewNotAllowed(String),
    #[error("service unavailable: {0}")]
    Unavailable(String),
    /// The model gateway failed the request (502). `details` carries safe,
    /// structured context such as the failed session id — never credentials.
    #[error("bad gateway: {message}")]
    BadGateway { message: String, details: Value },
    #[error(transparent)]
    Internal(#[from] anyhow::Error),
}

impl ApiError {
    fn parts(&self) -> (StatusCode, &'static str) {
        match self {
            ApiError::Validation(_) => (StatusCode::UNPROCESSABLE_ENTITY, "validation_error"),
            ApiError::Unauthorized => (StatusCode::UNAUTHORIZED, "unauthorized"),
            ApiError::NotFound => (StatusCode::NOT_FOUND, "not_found"),
            ApiError::Conflict(_) => (StatusCode::CONFLICT, "conflict"),
            ApiError::PayloadTooLarge(_) => (StatusCode::PAYLOAD_TOO_LARGE, "payload_too_large"),
            ApiError::PreviewNotAllowed(_) => {
                (StatusCode::UNSUPPORTED_MEDIA_TYPE, "preview_not_allowed")
            }
            ApiError::Unavailable(_) => (StatusCode::SERVICE_UNAVAILABLE, "service_unavailable"),
            ApiError::BadGateway { .. } => (StatusCode::BAD_GATEWAY, "bad_gateway"),
            ApiError::Internal(_) => (StatusCode::INTERNAL_SERVER_ERROR, "internal_error"),
        }
    }
}

#[derive(Serialize)]
struct ErrorEnvelope {
    error: ErrorBody,
}

#[derive(Serialize)]
struct ErrorBody {
    code: &'static str,
    message: String,
    details: Value,
    request_id: Option<String>,
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let (status, code) = self.parts();

        let message = match &self {
            // Internal causes may contain connection strings or secrets.
            ApiError::Internal(_) => "internal server error".to_owned(),
            other => other.to_string(),
        };
        if let ApiError::Internal(error) = &self {
            tracing::error!(error = %error, "internal server error");
        }

        let details = match &self {
            ApiError::BadGateway { details, .. } => details.clone(),
            _ => json!({}),
        };

        let body = ErrorEnvelope {
            error: ErrorBody {
                code,
                message,
                details,
                request_id: REQUEST_ID.try_with(|id| id.clone()).ok(),
            },
        };

        (status, Json(body)).into_response()
    }
}

/// Assigns a request id (honouring an inbound `x-request-id`) and makes it
/// available to [`ApiError`] responses.
pub async fn request_id_middleware(
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let request_id = request
        .headers()
        .get("x-request-id")
        .and_then(|value| value.to_str().ok())
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| Uuid::now_v7().to_string());

    let mut response = REQUEST_ID
        .scope(request_id.clone(), next.run(request))
        .await;
    if let Ok(value) = axum::http::HeaderValue::from_str(&request_id) {
        response.headers_mut().insert("x-request-id", value);
    }
    response
}
