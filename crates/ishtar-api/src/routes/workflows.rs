//! Workflow endpoints (AUT-03): definition CRUD with optimistic
//! concurrency, run creation (202; the worker scheduler executes,
//! never synchronously in the API), run listing/detail, cancel and
//! retry. Responses are the `{items, next_cursor}` envelope where
//! paginated; every payload is execution-token scrubbed by the
//! repository layer. Route auth is the shared loopback bearer
//! middleware.

use std::sync::Arc;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use ishtar_scheduler::{NewWorkflow, PgWorkflowRepository, WorkflowPatch, WorkflowServiceError};
use serde::{Deserialize, Deserializer};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::error::ApiError;
use crate::state::AppState;

#[derive(Debug, Deserialize)]
pub struct CreateWorkflowRequest {
    #[serde(default)]
    pub project_id: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub definition: Option<Value>,
}

#[derive(Debug, Deserialize)]
pub struct UpdateWorkflowRequest {
    /// Optional optimistic-concurrency guard; when present it must
    /// match or the update is a `version_conflict`. `version` is an
    /// accepted alias.
    #[serde(default)]
    pub expected_version: Option<i32>,
    #[serde(default)]
    pub version: Option<i32>,
    #[serde(default)]
    pub name: Option<String>,
    /// Absent = unchanged; explicit `null` clears.
    #[serde(default, deserialize_with = "de_option_option_string")]
    pub description: Option<Option<String>>,
    #[serde(default)]
    pub definition: Option<Value>,
    #[serde(default)]
    pub status: Option<String>,
}

/// `POST /workflows/{id}/run` body: optional client idempotency key
/// (the `Idempotency-Key` header wins when both are present).
#[derive(Debug, Default, Deserialize)]
pub struct RunWorkflowRequest {
    #[serde(default)]
    pub idempotency_key: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub struct ListWorkflowsParams {
    #[serde(default)]
    pub cursor: Option<String>,
    #[serde(default)]
    pub limit: Option<i64>,
}

fn require_workflows(state: &AppState) -> Result<Arc<PgWorkflowRepository>, ApiError> {
    state.workflows().ok_or_else(|| {
        ApiError::Unavailable("workflows are unavailable (not configured)".to_owned())
    })
}

fn validation(field: &str, message: impl Into<String>) -> ApiError {
    ApiError::coded(
        422,
        "validation_error",
        message.into(),
        json!({ "field": field }),
    )
}

fn map_error(error: WorkflowServiceError) -> ApiError {
    match error {
        WorkflowServiceError::Validation { field, message } => validation(&field, message),
        WorkflowServiceError::NotFound(_) | WorkflowServiceError::RunNotFound(_) => {
            ApiError::coded(404, "not_found", "workflow not found", json!({}))
        }
        WorkflowServiceError::VersionConflict { expected, current } => ApiError::coded(
            409,
            "version_conflict",
            format!("version conflict: expected {expected}, current version is {current}"),
            json!({ "expected_version": expected, "current_version": current }),
        ),
        WorkflowServiceError::InvalidTransition { from, to } => ApiError::coded(
            409,
            "invalid_transition",
            format!("invalid transition: {from} -> {to}"),
            json!({ "from": from, "to": to }),
        ),
        WorkflowServiceError::Database(message) => ApiError::Internal(anyhow::anyhow!(message)),
    }
}

fn parse_uuid_field(raw: &str, field: &str) -> Result<Uuid, ApiError> {
    Uuid::parse_str(raw.trim()).map_err(|_| validation(field, format!("invalid {field} '{raw}'")))
}

/// `POST /api/v1/workflows` — create at version 1 (201).
pub async fn create(
    State(state): State<AppState>,
    Json(request): Json<CreateWorkflowRequest>,
) -> Result<Response, ApiError> {
    let repo = require_workflows(&state)?;
    let name = request
        .name
        .ok_or_else(|| validation("name", "name is required"))?;
    let definition = request
        .definition
        .filter(|value| !value.is_null())
        .ok_or_else(|| validation("definition", "definition is required"))?;
    let project_id = match request.project_id.as_deref() {
        Some(raw) if !raw.trim().is_empty() => Some(parse_uuid_field(raw, "project_id")?),
        _ => None,
    };
    let workflow = repo
        .create(
            NewWorkflow {
                project_id,
                name,
                description: request.description,
                definition,
            },
            chrono::Utc::now(),
        )
        .await
        .map_err(map_error)?;
    Ok((StatusCode::CREATED, Json(workflow)).into_response())
}

/// `GET /api/v1/workflows?cursor=&limit=`
pub async fn list(
    State(state): State<AppState>,
    Query(params): Query<ListWorkflowsParams>,
) -> Result<Response, ApiError> {
    let repo = require_workflows(&state)?;
    let page = repo
        .list(params.limit.unwrap_or(50), params.cursor)
        .await
        .map_err(map_error)?;
    Ok(Json(json!({ "items": page.items, "next_cursor": page.next_cursor })).into_response())
}

/// `GET /api/v1/workflows/{id}`
pub async fn get(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<Response, ApiError> {
    let repo = require_workflows(&state)?;
    let workflow = repo.get(id).await.map_err(map_error)?;
    match workflow {
        Some(workflow) => Ok(Json(workflow).into_response()),
        None => Err(ApiError::coded(
            404,
            "not_found",
            "workflow not found",
            json!({}),
        )),
    }
}

/// `PUT /api/v1/workflows/{id}` — `{expected_version?, ...patch}`;
/// every successful update increments the version.
pub async fn update(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    Json(request): Json<UpdateWorkflowRequest>,
) -> Result<Response, ApiError> {
    let repo = require_workflows(&state)?;
    let expected_version = request.expected_version.or(request.version);
    let workflow = repo
        .update(
            id,
            expected_version,
            WorkflowPatch {
                name: request.name,
                description: request.description,
                definition: request.definition,
                status: request.status,
            },
            chrono::Utc::now(),
        )
        .await
        .map_err(map_error)?;
    Ok(Json(workflow).into_response())
}

/// `POST /api/v1/workflows/{id}/run` — create the parent task +
/// pending run (202). Execution is asynchronous via the worker's
/// workflow scheduler; this handler never runs steps inline. The
/// client idempotency key comes from the `Idempotency-Key` header
/// or the body's `idempotency_key`; replays return the existing run.
pub async fn run(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let repo = require_workflows(&state)?;
    let request: RunWorkflowRequest = optional_json(body)?;
    let header_key = match headers.get("Idempotency-Key") {
        Some(value) => {
            let raw = value
                .to_str()
                .map_err(|_| validation("Idempotency-Key", "invalid Idempotency-Key header"))?;
            (!raw.trim().is_empty()).then(|| raw.trim().to_owned())
        }
        None => None,
    };
    let run = repo
        .create_run(
            id,
            header_key.or(request.idempotency_key),
            chrono::Utc::now(),
        )
        .await
        .map_err(map_error)?;
    Ok((StatusCode::ACCEPTED, Json(run)).into_response())
}

/// `GET /api/v1/workflows/{id}/runs?cursor=&limit=`
pub async fn list_runs(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    Query(params): Query<ListWorkflowsParams>,
) -> Result<Response, ApiError> {
    let repo = require_workflows(&state)?;
    let page = repo
        .list_runs(id, params.limit.unwrap_or(50), params.cursor)
        .await
        .map_err(map_error)?;
    Ok(Json(json!({ "items": page.items, "next_cursor": page.next_cursor })).into_response())
}

/// `GET /api/v1/workflow-runs/{id}`
pub async fn get_run(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<Response, ApiError> {
    let repo = require_workflows(&state)?;
    let run = repo.get_run(id).await.map_err(map_error)?;
    match run {
        Some(run) => Ok(Json(run).into_response()),
        None => Err(ApiError::coded(
            404,
            "not_found",
            "workflow run not found",
            json!({}),
        )),
    }
}

/// `GET /api/v1/workflows/{id}/runs/{run_id}` (AUT-05): run detail
/// with per-step statuses derived from the checkpoint. A run that
/// belongs to another workflow (or an unknown workflow/run) is 404.
pub async fn get_workflow_run_nested(
    State(state): State<AppState>,
    Path((id, run_id)): Path<(Uuid, Uuid)>,
) -> Result<Response, ApiError> {
    let repo = require_workflows(&state)?;
    let workflow = repo.get(id).await.map_err(map_error)?;
    let Some(workflow) = workflow else {
        return Err(ApiError::coded(
            404,
            "not_found",
            "workflow not found",
            json!({}),
        ));
    };
    let run = repo.get_run(run_id).await.map_err(map_error)?;
    let Some(run) = run else {
        return Err(ApiError::coded(
            404,
            "not_found",
            "workflow run not found",
            json!({}),
        ));
    };
    if run.workflow_id != id {
        return Err(ApiError::coded(
            404,
            "not_found",
            "workflow run not found",
            json!({}),
        ));
    }
    let completed: std::collections::HashSet<String> = run
        .checkpoint
        .get("completed")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let waiting_step = run
        .checkpoint
        .get("waiting")
        .and_then(Value::as_object)
        .and_then(|w| w.get("step"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let failed_step = run
        .checkpoint
        .get("failed_step")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let outputs = run
        .checkpoint
        .get("outputs")
        .cloned()
        .unwrap_or_else(|| json!({}));
    let steps: Vec<Value> = workflow
        .definition
        .get("steps")
        .and_then(Value::as_array)
        .map(|raw_steps| {
            raw_steps
                .iter()
                .filter_map(|step| {
                    let step_id = step.get("id")?.as_str()?;
                    let status = if completed.contains(step_id) {
                        "completed"
                    } else if failed_step.as_deref() == Some(step_id) {
                        "failed"
                    } else if waiting_step.as_deref() == Some(step_id) {
                        "waiting"
                    } else {
                        "pending"
                    };
                    Some(json!({
                        "id": step_id,
                        "type": step.get("type").and_then(Value::as_str).unwrap_or(""),
                        "status": status,
                        "depends_on": step.get("depends_on").cloned().unwrap_or_else(|| json!([])),
                        "output": outputs.get(step_id).cloned().unwrap_or(Value::Null),
                    }))
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(Json(json!({
        "id": run.id,
        "workflow_id": run.workflow_id,
        "task_id": run.task_id,
        "status": run.status,
        "checkpoint": run.checkpoint,
        "started_at": run.started_at,
        "ended_at": run.ended_at,
        "error": run.error,
        "steps": steps,
    }))
    .into_response())
}

/// `POST /api/v1/workflow-runs/{id}/cancel` — idempotent for
/// already-cancelled runs; succeeded/failed runs are a 409.
pub async fn cancel_run(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    body: Bytes,
) -> Result<Response, ApiError> {
    let _ = optional_json::<RunWorkflowRequest>(body)?;
    let repo = require_workflows(&state)?;
    let run = repo
        .cancel_run(id, chrono::Utc::now())
        .await
        .map_err(map_error)?;
    Ok(Json(run).into_response())
}

/// `POST /api/v1/workflow-runs/{id}/retry` — `failed` runs only;
/// resumes from the failed step with checkpointed steps preserved.
pub async fn retry_run(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    body: Bytes,
) -> Result<Response, ApiError> {
    let _ = optional_json::<RunWorkflowRequest>(body)?;
    let repo = require_workflows(&state)?;
    let run = repo
        .retry_run(id, chrono::Utc::now())
        .await
        .map_err(map_error)?;
    Ok(Json(run).into_response())
}

/// Optional JSON body: empty body and `{}` (and `null`) accepted;
/// malformed JSON is a 422.
fn optional_json<T: Default + for<'de> Deserialize<'de>>(body: Bytes) -> Result<T, ApiError> {
    if body.iter().all(|b| b.is_ascii_whitespace()) {
        return Ok(T::default());
    }
    let value: Value = serde_json::from_slice(&body)
        .map_err(|e| validation("body", format!("invalid JSON body: {e}")))?;
    if value.is_null() {
        return Ok(T::default());
    }
    serde_json::from_value::<T>(value).map_err(|e| validation("body", format!("invalid body: {e}")))
}

fn de_option_option_string<'de, D>(deserializer: D) -> Result<Option<Option<String>>, D::Error>
where
    D: Deserializer<'de>,
{
    match Value::deserialize(deserializer)? {
        Value::Null => Ok(Some(None)),
        Value::String(value) => Ok(Some(Some(value))),
        _ => Err(serde::de::Error::custom("field must be a string or null")),
    }
}
