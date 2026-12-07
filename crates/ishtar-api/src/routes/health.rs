//! Liveness and readiness endpoints.

use std::time::Duration;

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

use crate::state::AppState;

/// Readiness must answer quickly; a slow dependency is a failed check.
const READINESS_TIMEOUT: Duration = Duration::from_secs(2);

/// `GET /api/v1/health` — liveness only, never touches dependencies.
pub async fn health() -> Json<Value> {
    Json(json!({ "status": "ok" }))
}

/// `GET /api/v1/ready` — 200 when every dependency answers, 503 otherwise.
pub async fn ready(State(state): State<AppState>) -> Response {
    let outcome = tokio::time::timeout(READINESS_TIMEOUT, state.readiness().check()).await;

    match outcome {
        Ok(Ok(())) => (StatusCode::OK, Json(json!({ "status": "ok" }))).into_response(),
        Ok(Err(reason)) => {
            tracing::warn!(reason = %reason, "readiness check failed");
            unavailable()
        }
        Err(_) => {
            tracing::warn!("readiness check timed out");
            unavailable()
        }
    }
}

fn unavailable() -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(json!({ "status": "unavailable" })),
    )
        .into_response()
}
