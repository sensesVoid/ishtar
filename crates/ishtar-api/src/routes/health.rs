//! Liveness and readiness endpoints.

use std::time::Duration;

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

use crate::state::{
    AppState, ArtifactReadiness, MemoryReadiness, OpenCodeReadiness, WorkerReadiness,
};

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
/// component is wired. AUT-02 adds a `worker` field (`"ok"` when any
/// worker heartbeat is fresh, else `"degraded"`) when a worker
/// component is wired; it never changes the existing `status`/memory
/// mapping. The `worker` field is omitted when no worker component
/// is wired, exactly as before AUT-02.
///
/// EXT-06 adds `opencode` and `artifact_store` fields (same
/// `"ok"`/`"degraded"` labels) when those components are wired, and
/// either one degraded maps the overall status to `degraded` (still
/// 200, like memory). Fields are omitted exactly as before when the
/// components are not wired.
pub async fn ready(State(state): State<AppState>) -> Response {
    let readiness = state.readiness();
    let (outcome, memory_outcome, worker_outcome, opencode_outcome, artifact_outcome) = tokio::join!(
        tokio::time::timeout(READINESS_TIMEOUT, readiness.check()),
        tokio::time::timeout(READINESS_TIMEOUT, readiness.memory_status()),
        tokio::time::timeout(READINESS_TIMEOUT, readiness.worker_status()),
        tokio::time::timeout(READINESS_TIMEOUT, readiness.opencode_status()),
        tokio::time::timeout(READINESS_TIMEOUT, readiness.artifact_status()),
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
    let worker = match worker_outcome {
        Ok(status) => status,
        Err(_) => {
            tracing::warn!("worker readiness check timed out");
            Some(WorkerReadiness::Degraded)
        }
    };
    let opencode = match opencode_outcome {
        Ok(status) => status,
        Err(_) => {
            tracing::warn!("opencode readiness check timed out");
            Some(OpenCodeReadiness::Degraded)
        }
    };
    let artifact = match artifact_outcome {
        Ok(status) => status,
        Err(_) => {
            tracing::warn!("artifact store readiness check timed out");
            Some(ArtifactReadiness::Degraded)
        }
    };
    let fields = ReadyFields {
        memory: &memory,
        worker: &worker,
        opencode: &opencode,
        artifact: &artifact,
    };

    match outcome {
        Ok(Ok(())) => {
            let degraded = matches!(
                &memory,
                Some(MemoryReadiness::Degraded(_)) | Some(MemoryReadiness::Unavailable(_))
            ) || opencode == Some(OpenCodeReadiness::Degraded)
                || artifact == Some(ArtifactReadiness::Degraded);
            let status = if degraded { "degraded" } else { "ok" };
            (StatusCode::OK, Json(ready_body(status, &fields))).into_response()
        }
        Ok(Err(reason)) => {
            tracing::warn!(reason = %reason, "readiness check failed");
            unavailable(&fields)
        }
        Err(_) => {
            tracing::warn!("readiness check timed out");
            unavailable(&fields)
        }
    }
}

struct ReadyFields<'a> {
    memory: &'a Option<MemoryReadiness>,
    worker: &'a Option<WorkerReadiness>,
    opencode: &'a Option<OpenCodeReadiness>,
    artifact: &'a Option<ArtifactReadiness>,
}

fn ready_body(status: &str, fields: &ReadyFields<'_>) -> Value {
    let mut body = json!({ "status": status });
    if let Some(memory) = fields.memory {
        body["memory"] = json!(memory.label());
        if !memory.detail().is_empty() {
            body["memory_detail"] = json!(memory.detail());
        }
    }
    if let Some(worker) = fields.worker {
        body["worker"] = json!(worker.label());
    }
    if let Some(opencode) = fields.opencode {
        body["opencode"] = json!(opencode.label());
    }
    if let Some(artifact) = fields.artifact {
        body["artifact_store"] = json!(artifact.label());
    }
    body
}

fn unavailable(fields: &ReadyFields<'_>) -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(ready_body("unavailable", fields)),
    )
        .into_response()
}
