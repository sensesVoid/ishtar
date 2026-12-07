//! Liveness and readiness endpoints.

use std::time::Duration;

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

use crate::state::{AppState, MemoryReadiness};

/// Readiness must answer quickly; a slow dependency is a failed check.
const READINESS_TIMEOUT: Duration = Duration::from_secs(2);

/// `GET /api/v1/health` — liveness only, never touches dependencies.
pub async fn health() -> Json<Value> {
    Json(json!({ "status": "ok" }))
}

/// `GET /api/v1/ready` — the primary (database) check gates readiness:
/// 200 `ok` when it passes and memory is healthy/absent, 200 `degraded`
/// when memory is degraded or unavailable (MEM-06: chat keeps working
/// without recall, so partial memory failure is not `unavailable`), and
/// 503 `unavailable` when the primary check fails or times out. The
/// memory fields are omitted exactly as before MEM-06 when no memory
/// component is wired.
pub async fn ready(State(state): State<AppState>) -> Response {
    let readiness = state.readiness();
    let (outcome, memory_outcome) = tokio::join!(
        tokio::time::timeout(READINESS_TIMEOUT, readiness.check()),
        tokio::time::timeout(READINESS_TIMEOUT, readiness.memory_status()),
    );
    let memory = match memory_outcome {
        Ok(status) => status,
        Err(_) => {
            tracing::warn!("memory readiness check timed out");
            Some(MemoryReadiness::Degraded(
                "memory readiness check timed out".to_owned(),
            ))
        }
    };

    match outcome {
        Ok(Ok(())) => {
            let status = match &memory {
                Some(MemoryReadiness::Degraded(_)) | Some(MemoryReadiness::Unavailable(_)) => {
                    "degraded"
                }
                _ => "ok",
            };
            (StatusCode::OK, Json(ready_body(status, &memory))).into_response()
        }
        Ok(Err(reason)) => {
            tracing::warn!(reason = %reason, "readiness check failed");
            unavailable(&memory)
        }
        Err(_) => {
            tracing::warn!("readiness check timed out");
            unavailable(&memory)
        }
    }
}

fn ready_body(status: &str, memory: &Option<MemoryReadiness>) -> Value {
    let mut body = json!({ "status": status });
    if let Some(memory) = memory {
        body["memory"] = json!(memory.label());
        if !memory.detail().is_empty() {
            body["memory_detail"] = json!(memory.detail());
        }
    }
    body
}

fn unavailable(memory: &Option<MemoryReadiness>) -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(ready_body("unavailable", memory)),
    )
        .into_response()
}
