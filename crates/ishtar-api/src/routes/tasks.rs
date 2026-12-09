//! Task + execution endpoints (AGT-04). Persistent tasks, checked
//! transitions, cancellation, retry, event replay, execution + tool
//! history. Cancellation/retry optional `expected_version`. No
//! permissions/approvals (AGT-05), no artifact schema.

use std::sync::Arc;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use ishtar_domain::task::{NewTask, TaskError, TaskFilter, TaskStatus};
use ishtar_orchestrator::{CreateTask, TaskService, interrupt_execution};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::error::ApiError;
use crate::state::AppState;

/// `POST /api/v1/tasks`
#[derive(Debug, Deserialize)]
pub struct CreateTaskRequest {
    #[serde(default)]
    pub project_id: Option<String>,
    /// Required agent id (422 when absent/unknown).
    #[serde(default)]
    pub agent_id: Option<String>,
    /// Required objective, 1..8000 chars.
    #[serde(default)]
    pub objective: Option<String>,
    #[serde(default)]
    pub success_criteria: Option<Value>,
    #[serde(default)]
    pub budget: Option<Value>,
}

/// `POST /api/v1/tasks/{id}/cancel` + `/retry`
#[derive(Debug, Default, Deserialize)]
pub struct VersionGuard {
    #[serde(default)]
    pub expected_version: Option<i32>,
}

/// `GET /api/v1/tasks?status=&agent_id=&project_id=`
#[derive(Debug, Default, Deserialize)]
pub struct ListTasksParams {
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub agent_id: Option<String>,
    #[serde(default)]
    pub project_id: Option<String>,
}

/// `GET /api/v1/tasks/{id}/events?after=`
#[derive(Debug, Default, Deserialize)]
pub struct EventsParams {
    #[serde(default)]
    pub after: Option<i64>,
}

/// `GET /api/v1/history` (AUT-05): execution history over tasks,
/// newest first, with status/agent/project/date filters.
#[derive(Debug, Default, Deserialize)]
pub struct HistoryParams {
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub agent_id: Option<String>,
    #[serde(default)]
    pub project_id: Option<String>,
    #[serde(default)]
    pub from: Option<String>,
    #[serde(default)]
    pub to: Option<String>,
    #[serde(default)]
    pub cursor: Option<String>,
    #[serde(default)]
    pub limit: Option<i64>,
}

pub async fn history(
    State(state): State<AppState>,
    Query(params): Query<HistoryParams>,
) -> Result<Response, ApiError> {
    let service = require_tasks(&state)?;
    let status = match params.status.as_deref() {
        Some(raw) if !raw.trim().is_empty() => Some(
            TaskStatus::parse(raw.trim())
                .ok_or_else(|| validation("status", format!("invalid status '{raw}'")))?,
        ),
        _ => None,
    };
    let agent_id = match params.agent_id.as_deref() {
        Some(raw) if !raw.trim().is_empty() => Some(
            Uuid::parse_str(raw.trim())
                .map_err(|_| validation("agent_id", format!("invalid agent_id '{raw}'")))?,
        ),
        _ => None,
    };
    let project_id = match params.project_id.as_deref() {
        Some(raw) if !raw.trim().is_empty() => Some(
            Uuid::parse_str(raw.trim())
                .map_err(|_| validation("project_id", format!("invalid project_id '{raw}'")))?,
        ),
        _ => None,
    };
    let from = match params.from.as_deref() {
        Some(raw) if !raw.trim().is_empty() => Some(
            raw.trim()
                .parse::<chrono::DateTime<chrono::Utc>>()
                .map_err(|_| {
                    validation("from", format!("invalid from '{raw}' (expected RFC 3339)"))
                })?,
        ),
        _ => None,
    };
    let to = match params.to.as_deref() {
        Some(raw) if !raw.trim().is_empty() => Some(
            raw.trim()
                .parse::<chrono::DateTime<chrono::Utc>>()
                .map_err(|_| validation("to", format!("invalid to '{raw}' (expected RFC 3339)")))?,
        ),
        _ => None,
    };
    let page = service
        .history(
            TaskFilter {
                status,
                agent_id,
                project_id,
            },
            from,
            to,
            params.cursor,
            params.limit.unwrap_or(50),
        )
        .await
        .map_err(map_task_error)?;
    Ok(Json(json!({ "items": page.items, "next_cursor": page.next_cursor })).into_response())
}

fn require_tasks(state: &AppState) -> Result<Arc<TaskService>, ApiError> {
    state
        .tasks()
        .ok_or_else(|| ApiError::Unavailable("tasks are unavailable (not configured)".to_owned()))
}

fn validation(field: &str, message: impl Into<String>) -> ApiError {
    ApiError::coded(
        422,
        "validation_error",
        message.into(),
        json!({ "field": field }),
    )
}

/// Map `TaskError` onto the stable API codes.
fn map_task_error(error: TaskError) -> ApiError {
    match error {
        TaskError::InvalidTransition(invalid) => ApiError::coded(
            409,
            "invalid_transition",
            error_message_invalid_transition(&invalid.from, &invalid.to),
            json!({
                "from": invalid.from.as_str(),
                "to": invalid.to.as_str(),
            }),
        ),
        TaskError::VersionConflict { expected, current } => ApiError::coded(
            409,
            "version_conflict",
            format!("version conflict: expected {expected}, current version is {current}"),
            json!({ "expected_version": expected, "current_version": current }),
        ),
        TaskError::NotFound => ApiError::coded(404, "not_found", "task not found", json!({})),
        TaskError::Validation(message) => {
            ApiError::coded(422, "validation_error", message, json!({}))
        }
        TaskError::Database(message) => ApiError::Internal(anyhow::anyhow!(message)),
    }
}

fn error_message_invalid_transition(from: &TaskStatus, to: &TaskStatus) -> String {
    format!("invalid transition: {from} -> {to}")
}

/// `POST /api/v1/tasks` — create + emit `task.created`; `202
/// Accepted`. `Idempotency-Key`, when present, replays return the
/// original task without duplicate creation/events.
pub async fn create(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let service = require_tasks(&state)?;
    let request: CreateTaskRequest = serde_json::from_slice(&body)
        .map_err(|e| validation("body", format!("invalid JSON body: {e}")))?;
    let agent_raw = request
        .agent_id
        .ok_or_else(|| validation("agent_id", "agent_id is required"))?;
    let agent_id = Uuid::parse_str(agent_raw.trim())
        .map_err(|_| validation("agent_id", format!("invalid agent_id '{agent_raw}'")))?;
    let project_id = match request.project_id.as_deref() {
        Some(raw) if !raw.trim().is_empty() => Some(
            Uuid::parse_str(raw.trim())
                .map_err(|_| validation("project_id", format!("invalid project_id '{raw}'")))?,
        ),
        _ => None,
    };
    let objective = request
        .objective
        .ok_or_else(|| validation("objective", "objective is required"))?;
    // App-side validation mirrors DB `char_length` 1..8000.
    let objective = NewTask::validate_objective(&objective)
        .map_err(|e| validation("objective", e.to_string()))?
        .to_owned();

    let idempotency_key = match headers.get("Idempotency-Key") {
        Some(value) => {
            let raw = value
                .to_str()
                .map_err(|_| validation("Idempotency-Key", "invalid Idempotency-Key header"))?;
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_owned())
            }
        }
        None => None,
    };

    let task = service
        .create(CreateTask {
            project_id,
            agent_id,
            objective,
            success_criteria: request.success_criteria.unwrap_or_else(|| json!({})),
            budget: request.budget.unwrap_or_else(|| json!({})),
            priority: 0,
            idempotency_key,
        })
        .await
        .map_err(map_task_error)?;
    Ok((StatusCode::ACCEPTED, Json(task)).into_response())
}

/// `GET /api/v1/tasks`
pub async fn list(
    State(state): State<AppState>,
    Query(params): Query<ListTasksParams>,
) -> Result<Response, ApiError> {
    let service = require_tasks(&state)?;
    let status = match params.status.as_deref() {
        Some(raw) if !raw.trim().is_empty() => Some(
            TaskStatus::parse(raw.trim())
                .ok_or_else(|| validation("status", format!("invalid status '{raw}'")))?,
        ),
        _ => None,
    };
    let agent_id = match params.agent_id.as_deref() {
        Some(raw) if !raw.trim().is_empty() => Some(
            Uuid::parse_str(raw.trim())
                .map_err(|_| validation("agent_id", format!("invalid agent_id '{raw}'")))?,
        ),
        _ => None,
    };
    let project_id = match params.project_id.as_deref() {
        Some(raw) if !raw.trim().is_empty() => Some(
            Uuid::parse_str(raw.trim())
                .map_err(|_| validation("project_id", format!("invalid project_id '{raw}'")))?,
        ),
        _ => None,
    };
    let items = service
        .list(TaskFilter {
            status,
            agent_id,
            project_id,
        })
        .await
        .map_err(map_task_error)?;
    Ok(Json(json!({ "items": items, "next_cursor": null })).into_response())
}

/// `GET /api/v1/tasks/{id}`
pub async fn get(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<Response, ApiError> {
    let service = require_tasks(&state)?;
    let task = service.get(id).await.map_err(map_task_error)?;
    Ok(Json(task).into_response())
}

/// `POST /api/v1/tasks/{id}/cancel` — idempotent; optional
/// `{expected_version?}`; empty body / `{}` accepted. `CANCELLED`
/// returns current; `COMPLETED` + invalid transitions `409`;
/// stale `expected_version` `version_conflict`; unknown `404`. An
/// in-flight OpenCode execution is interrupted best-effort.
pub async fn cancel(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    body: Bytes,
) -> Result<Response, ApiError> {
    let service = require_tasks(&state)?;
    let guard = optional_json::<VersionGuard>(body).await?;
    let task = service
        .cancel(id, guard.expected_version)
        .await
        .map_err(map_task_error)?;

    // AGT-05: no approvals left pending; wake MCP waiters; answer
    // any native permission requests with `reject`. Best-effort.
    crate::routes::approvals::cancel_task_approvals(&state, id).await;

    // Best-effort interrupt of the current OpenCode execution, if any.
    match service.running_opencode_session(id).await {
        Ok(Some(session_id)) => {
            let gateway = state.gateway();
            if let Err(error) = interrupt_execution(&*gateway, &session_id).await {
                tracing::warn!(
                    task_id = %id,
                    error = %error,
                    "cancel: interrupt_execution failed (best effort)"
                );
            }
        }
        Ok(None) => {}
        Err(error) => {
            tracing::warn!(task_id = %id, error = %error, "cancel: session discovery failed");
        }
    }
    Ok(Json(task).into_response())
}

/// `POST /api/v1/tasks/{id}/retry` — `FAILED|EXPIRED -> READY`,
/// version + 1, error/end cleared; returns current task after retry;
/// previous executions preserved; attempt N+1 created by the worker.
/// Optional `{expected_version?}`; empty body / `{}` accepted.
pub async fn retry(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    body: Bytes,
) -> Result<Response, ApiError> {
    let service = require_tasks(&state)?;
    let guard = optional_json::<VersionGuard>(body).await?;
    let task = service
        .retry(id, guard.expected_version)
        .await
        .map_err(map_task_error)?;
    Ok(Json(task).into_response())
}

/// `GET /api/v1/tasks/{id}/events?after=` — ascending `seq`, strictly
/// `seq > after`; task + matching execution + tool events.
pub async fn events(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    Query(params): Query<EventsParams>,
) -> Result<Response, ApiError> {
    let service = require_tasks(&state)?;
    let after = params.after.unwrap_or(0);
    let items = service.events(id, after).await.map_err(map_task_error)?;
    Ok(Json(json!({ "items": items, "next_cursor": null })).into_response())
}

/// `GET /api/v1/executions/{id}`
pub async fn execution(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<Response, ApiError> {
    let service = require_tasks(&state)?;
    let execution = service.execution(id).await.map_err(map_task_error)?;
    Ok(Json(execution).into_response())
}

/// `GET /api/v1/executions/{id}/tool-calls`
pub async fn tool_calls(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<Response, ApiError> {
    let service = require_tasks(&state)?;
    let items = service.tool_calls(id).await.map_err(map_task_error)?;
    Ok(Json(json!({ "items": items, "next_cursor": null })).into_response())
}

/// `GET /api/v1/tasks/{id}/executions` — prior attempts + current.
pub async fn executions(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<Response, ApiError> {
    let service = require_tasks(&state)?;
    let items = service.executions(id).await.map_err(map_task_error)?;
    Ok(Json(json!({ "items": items, "next_cursor": null })).into_response())
}

/// Optional JSON body: empty body and `{}` (and `null`) accepted;
/// malformed JSON is a `422`.
async fn optional_json<T: Default + for<'de> Deserialize<'de>>(body: Bytes) -> Result<T, ApiError> {
    let raw = body;
    if raw.iter().all(|b| b.is_ascii_whitespace()) {
        return Ok(T::default());
    }
    let value: Value = serde_json::from_slice(&raw)
        .map_err(|e| validation("body", format!("invalid JSON body: {e}")))?;
    if value.is_null() {
        return Ok(T::default());
    }
    serde_json::from_value::<T>(value).map_err(|e| validation("body", format!("invalid body: {e}")))
}
