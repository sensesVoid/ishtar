//! API error type and the JSON error envelope.
//!
//! Every failure leaves the API as
//! `{"error":{"code","message","details","request_id"}}`. Internal errors are
//! logged with their cause and returned as a generic message.

use axum::Json;
use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use ishtar_core::ports::GatewayError;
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
    /// COR-07: the OpenCode server could not be reached or itself returned
    /// 503. Stable code `provider_unavailable`.
    #[error("{message}")]
    ProviderUnavailable { message: String, details: Value },
    /// COR-07: the requested model/provider does not exist. Stable code
    /// `model_not_found`.
    #[error("{message}")]
    ModelNotFound { message: String, details: Value },
    /// COR-07: the gateway did not answer in time. Stable code
    /// `gateway_timeout`.
    #[error("{message}")]
    GatewayTimeout { message: String, details: Value },
    /// COR-07: the gateway rejected our credentials. The message is fixed
    /// and never carries upstream bodies or provider tokens.
    #[error("model gateway unauthorized")]
    GatewayUnauthorized { details: Value },
    /// COR-07: the gateway rate-limited the request. `retry_after` is the
    /// upstream `Retry-After` value when supplied; it is echoed as the
    /// response header and in `details`.
    #[error("{message}")]
    RateLimited {
        message: String,
        retry_after: Option<String>,
        details: Value,
    },
    /// COR-07: the session already has a prompt in flight.
    #[error("session busy: {0}")]
    SessionBusy(String),
    /// GUI-04: a generative action was rejected before or during
    /// dispatch (unknown action, invalid args, registry mismatch,
    /// non-OpenUI message, …). Carries the stored HTTP status and the
    /// stable GUI-02 error code; `details` holds the structured
    /// context (JSON path, expected/actual hashes, …).
    #[error("{message}")]
    GenerativeAction {
        status: u16,
        code: &'static str,
        message: String,
        details: Value,
    },
    /// MEM-05: a rejected memory write with a stable machine code
    /// (`secret_detected`, `memory_write_failed`,
    /// `scope_not_writable`, …) and safe structured details — the
    /// message/details never carry secret values or statement text.
    #[error("{message}")]
    Coded {
        status: u16,
        code: &'static str,
        message: String,
        details: Value,
    },
    #[error(transparent)]
    Internal(#[from] anyhow::Error),
}

impl ApiError {
    /// Map a gateway failure onto its stable COR-07 API code, with no
    /// caller-supplied details.
    pub fn from_gateway_error(error: GatewayError) -> Self {
        Self::from_gateway_error_with_details(error, json!({}))
    }

    /// Map a gateway failure onto its stable COR-07 API code, merging
    /// safe caller details (e.g. a failed provisioning session id) into
    /// the error envelope.
    pub fn from_gateway_error_with_details(error: GatewayError, details: Value) -> Self {
        let details = merge_details(details, error.retry_after());
        let display = error.to_string();
        match error {
            GatewayError::Unavailable(_) => ApiError::ProviderUnavailable {
                message: display,
                details,
            },
            GatewayError::Timeout(_) => ApiError::GatewayTimeout {
                message: display,
                details,
            },
            GatewayError::Unauthorized => ApiError::GatewayUnauthorized { details },
            GatewayError::NotFound(_) => ApiError::ModelNotFound {
                message: display,
                details,
            },
            GatewayError::Conflict(message) => ApiError::Conflict(message),
            GatewayError::RateLimited {
                retry_after,
                message,
            } => ApiError::RateLimited {
                message: if message.trim().is_empty() {
                    "model gateway rate limited".to_owned()
                } else {
                    format!("model gateway rate limited: {}", message.trim())
                },
                retry_after,
                details,
            },
            GatewayError::Upstream(status, body) => match status {
                // Never surface an upstream auth body: it may echo
                // credentials. The message stays fixed (COR-07).
                401 | 403 => ApiError::GatewayUnauthorized { details },
                404 => ApiError::ModelNotFound {
                    message: if body.trim().is_empty() {
                        "model not found".to_owned()
                    } else {
                        format!("not found: {}", body.trim())
                    },
                    details,
                },
                408 | 504 => ApiError::GatewayTimeout {
                    message: if body.trim().is_empty() {
                        "model gateway timeout".to_owned()
                    } else {
                        format!("model gateway timeout: {}", body.trim())
                    },
                    details,
                },
                503 => ApiError::ProviderUnavailable {
                    message: if body.trim().is_empty() {
                        "model gateway unavailable".to_owned()
                    } else {
                        format!("model gateway unavailable: {}", body.trim())
                    },
                    details,
                },
                429 => ApiError::RateLimited {
                    message: if body.trim().is_empty() {
                        "model gateway rate limited".to_owned()
                    } else {
                        format!("model gateway rate limited: {}", body.trim())
                    },
                    retry_after: None,
                    details,
                },
                409 => ApiError::Conflict(body),
                _ => ApiError::BadGateway {
                    message: format!("model gateway upstream error {status}: {body}"),
                    details,
                },
            },
        }
    }

    /// Build a coded error (MEM-05 memory writes): explicit HTTP
    /// status, stable machine `code`, and safe `details`.
    pub fn coded(
        status: u16,
        code: &'static str,
        message: impl Into<String>,
        details: Value,
    ) -> Self {
        Self::Coded {
            status,
            code,
            message: message.into(),
            details,
        }
    }
}

/// Merge caller details with the COR-07 `retry_after` affordance: a
/// rate-limit response always carries the upstream value in `details`
/// (when known) alongside the `Retry-After` header.
fn merge_details(details: Value, retry_after: Option<&str>) -> Value {
    let Some(retry_after) = retry_after.filter(|value| !value.trim().is_empty()) else {
        return details;
    };
    let mut object = details.as_object().cloned().unwrap_or_default();
    object
        .entry("retry_after".to_owned())
        .or_insert_with(|| json!(retry_after));
    Value::Object(object)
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
            ApiError::ProviderUnavailable { .. } => {
                (StatusCode::SERVICE_UNAVAILABLE, "provider_unavailable")
            }
            ApiError::ModelNotFound { .. } => (StatusCode::NOT_FOUND, "model_not_found"),
            ApiError::GatewayTimeout { .. } => (StatusCode::GATEWAY_TIMEOUT, "gateway_timeout"),
            ApiError::GatewayUnauthorized { .. } => {
                (StatusCode::BAD_GATEWAY, "gateway_unauthorized")
            }
            ApiError::RateLimited { .. } => (StatusCode::TOO_MANY_REQUESTS, "rate_limited"),
            ApiError::SessionBusy(_) => (StatusCode::CONFLICT, "session_busy"),
            ApiError::GenerativeAction { status, code, .. } => (
                StatusCode::from_u16(*status).unwrap_or(StatusCode::UNPROCESSABLE_ENTITY),
                *code,
            ),
            ApiError::Coded { status, code, .. } => (
                StatusCode::from_u16(*status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
                *code,
            ),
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
            ApiError::BadGateway { details, .. }
            | ApiError::ProviderUnavailable { details, .. }
            | ApiError::ModelNotFound { details, .. }
            | ApiError::GatewayTimeout { details, .. }
            | ApiError::GatewayUnauthorized { details }
            | ApiError::GenerativeAction { details, .. }
            | ApiError::Coded { details, .. }
            | ApiError::RateLimited { details, .. } => details.clone(),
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

        let mut response = (status, Json(body)).into_response();
        if let ApiError::RateLimited {
            retry_after: Some(retry_after),
            ..
        } = &self
            && let Ok(value) = HeaderValue::from_str(retry_after.trim())
        {
            response.headers_mut().insert("retry-after", value);
        }
        response
    }
}

/// Assigns a request id (honouring an inbound `x-request-id`) and makes it
/// available to [`ApiError`] responses. EXT-06: the whole downstream
/// handler runs inside an `http.request` span carrying `request_id`,
/// so structured logs produced while handling the request correlate
/// without logging bodies, prompts, or headers.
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

    let span = tracing::info_span!("http.request", request_id = %request_id);
    let mut response = REQUEST_ID
        .scope(
            request_id.clone(),
            tracing::Instrument::instrument(next.run(request), span),
        )
        .await;
    if let Ok(value) = axum::http::HeaderValue::from_str(&request_id) {
        response.headers_mut().insert("x-request-id", value);
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;

    async fn body_text(error: ApiError) -> (StatusCode, String, Option<String>) {
        let response = error.into_response();
        let status = response.status();
        let retry_after = response
            .headers()
            .get("retry-after")
            .and_then(|value| value.to_str().ok())
            .map(ToOwned::to_owned);
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (
            status,
            String::from_utf8(bytes.to_vec()).unwrap(),
            retry_after,
        )
    }

    #[tokio::test]
    async fn rate_limited_carries_retry_after_header_and_details() {
        let (status, text, retry_after) =
            body_text(ApiError::from_gateway_error(GatewayError::RateLimited {
                retry_after: Some("7".to_owned()),
                message: "slow down".to_owned(),
            }))
            .await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(retry_after.as_deref(), Some("7"));
        let value: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["error"]["code"], "rate_limited");
        assert_eq!(value["error"]["details"]["retry_after"], "7");
    }

    #[tokio::test]
    async fn gateway_mapping_uses_stable_codes() {
        let cases: Vec<(GatewayError, StatusCode, &str)> = vec![
            (
                GatewayError::Unavailable("down".to_owned()),
                StatusCode::SERVICE_UNAVAILABLE,
                "provider_unavailable",
            ),
            (
                GatewayError::Timeout("slow".to_owned()),
                StatusCode::GATEWAY_TIMEOUT,
                "gateway_timeout",
            ),
            (
                GatewayError::NotFound("gone".to_owned()),
                StatusCode::NOT_FOUND,
                "model_not_found",
            ),
            (
                GatewayError::Upstream(401, "token=secret-pw".to_owned()),
                StatusCode::BAD_GATEWAY,
                "gateway_unauthorized",
            ),
            (
                GatewayError::Upstream(502, "boom".to_owned()),
                StatusCode::BAD_GATEWAY,
                "bad_gateway",
            ),
        ];
        for (error, expected_status, expected_code) in cases {
            let (status, text, _) = body_text(ApiError::from_gateway_error(error)).await;
            assert_eq!(status, expected_status, "{text}");
            let value: Value = serde_json::from_str(&text).unwrap();
            assert_eq!(value["error"]["code"], expected_code, "{text}");
            assert!(
                !text.contains("secret-pw"),
                "unauthorized must not leak upstream bodies: {text}"
            );
        }
    }

    #[tokio::test]
    async fn session_busy_is_409_with_stable_code() {
        let (status, text, _) = body_text(ApiError::SessionBusy(
            "session already has a message in flight".to_owned(),
        ))
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        let value: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["error"]["code"], "session_busy");
    }
}
