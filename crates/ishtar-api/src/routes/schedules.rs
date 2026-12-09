//! Schedule endpoints (AUT-05): CRUD over the AUT-01
//! [`PgScheduleRepository`], manual run-now (creates a task + run
//! without moving `next_run_at`), and run history. Cron/timezone/
//! window/misfire/retry validation surfaces as stable 422 field
//! errors from the service layer; responses are the
//! `{items, next_cursor}` envelope where paginated.

use std::sync::Arc;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Utc};
use ishtar_scheduler::{
    NewScheduledJob, PgScheduleRepository, SchedulePatch, ScheduleServiceError,
};
use serde::{Deserialize, Deserializer};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::error::ApiError;
use crate::state::AppState;

#[derive(Debug, Deserialize)]
pub struct CreateScheduleRequest {
    #[serde(default)]
    pub project_id: Option<String>,
    pub name: Option<String>,
    pub cron: Option<String>,
    #[serde(default)]
    pub timezone: Option<String>,
    #[serde(default)]
    pub starts_at: Option<String>,
    #[serde(default)]
    pub ends_at: Option<String>,
    pub agent_id: Option<String>,
    pub objective: Option<String>,
    #[serde(default)]
    pub success_criteria: Option<Value>,
    #[serde(default)]
    pub budget: Option<Value>,
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub misfire_policy: Option<String>,
    #[serde(default)]
    pub retry_policy: Option<Value>,
}

#[derive(Debug, Deserialize)]
pub struct UpdateScheduleRequest {
    /// Absent = unchanged; explicit `null`/empty clears.
    #[serde(default, deserialize_with = "de_option_option_string")]
    pub project_id: Option<Option<String>>,
    #[serde(default)]
    pub agent_id: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub cron: Option<String>,
    #[serde(default)]
    pub timezone: Option<String>,
    #[serde(default, deserialize_with = "de_option_option_string")]
    pub starts_at: Option<Option<String>>,
    #[serde(default, deserialize_with = "de_option_option_string")]
    pub ends_at: Option<Option<String>>,
    #[serde(default)]
    pub objective: Option<String>,
    #[serde(default)]
    pub success_criteria: Option<Value>,
    #[serde(default)]
    pub budget: Option<Value>,
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub misfire_policy: Option<String>,
    #[serde(default)]
    pub retry_policy: Option<Value>,
    /// Optional EXT-02 optimistic-concurrency guard; when present it
    /// must match or the update is a `version_conflict`.
    #[serde(default)]
    pub expected_version: Option<i32>,
}

#[derive(Debug, Default, Deserialize)]
pub struct ListSchedulesParams {
    #[serde(default)]
    pub cursor: Option<String>,
    #[serde(default)]
    pub limit: Option<i64>,
    #[serde(default)]
    pub search: Option<String>,
    #[serde(default)]
    pub enabled: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
pub struct ListRunsParams {
    #[serde(default)]
    pub cursor: Option<String>,
    #[serde(default)]
    pub limit: Option<i64>,
}

fn require_schedules(state: &AppState) -> Result<Arc<PgScheduleRepository>, ApiError> {
    state.schedules().ok_or_else(|| {
        ApiError::Unavailable("schedules are unavailable (not configured)".to_owned())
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

fn map_error(error: ScheduleServiceError) -> ApiError {
    match error {
        ScheduleServiceError::Validation { field, message } => validation(&field, message),
        ScheduleServiceError::NotFound(_) => {
            ApiError::coded(404, "not_found", "schedule not found", json!({}))
        }
        ScheduleServiceError::VersionConflict { expected, current } => ApiError::coded(
            409,
            "version_conflict",
            format!("version conflict: expected {expected}, current version is {current}"),
            json!({ "expected_version": expected, "current_version": current }),
        ),
        ScheduleServiceError::Database(message) => ApiError::Internal(anyhow::anyhow!(message)),
    }
}

fn parse_uuid_field(raw: &str, field: &str) -> Result<Uuid, ApiError> {
    Uuid::parse_str(raw.trim()).map_err(|_| validation(field, format!("invalid {field} '{raw}'")))
}

fn parse_dt_field(raw: &str, field: &str) -> Result<DateTime<Utc>, ApiError> {
    raw.trim().parse::<DateTime<Utc>>().map_err(|_| {
        validation(
            field,
            format!("invalid {field} '{raw}' (expected RFC 3339)"),
        )
    })
}

fn opt_uuid(raw: Option<&String>, field: &str) -> Result<Option<Uuid>, ApiError> {
    match raw {
        Some(raw) if !raw.trim().is_empty() => Ok(Some(parse_uuid_field(raw, field)?)),
        _ => Ok(None),
    }
}

fn opt_dt(raw: Option<&String>, field: &str) -> Result<Option<DateTime<Utc>>, ApiError> {
    match raw {
        Some(raw) if !raw.trim().is_empty() => Ok(Some(parse_dt_field(raw, field)?)),
        _ => Ok(None),
    }
}

/// `POST /api/v1/schedules` — create with computed `next_run_at` (201).
pub async fn create(
    State(state): State<AppState>,
    Json(request): Json<CreateScheduleRequest>,
) -> Result<Response, ApiError> {
    let repo = require_schedules(&state)?;
    let name = request
        .name
        .ok_or_else(|| validation("name", "name is required"))?;
    let cron = request
        .cron
        .ok_or_else(|| validation("cron", "cron is required"))?;
    let agent_raw = request
        .agent_id
        .ok_or_else(|| validation("agent_id", "agent_id is required"))?;
    let agent_id = parse_uuid_field(&agent_raw, "agent_id")?;
    let objective = request
        .objective
        .ok_or_else(|| validation("objective", "objective is required"))?;
    let job = repo
        .create(
            NewScheduledJob {
                project_id: opt_uuid(request.project_id.as_ref(), "project_id")?,
                name,
                cron,
                timezone: request
                    .timezone
                    .filter(|tz| !tz.trim().is_empty())
                    .unwrap_or_else(|| "UTC".to_owned()),
                starts_at: opt_dt(request.starts_at.as_ref(), "starts_at")?,
                ends_at: opt_dt(request.ends_at.as_ref(), "ends_at")?,
                agent_id,
                objective,
                success_criteria: request.success_criteria.unwrap_or_else(|| json!({})),
                budget: request.budget.unwrap_or_else(|| json!({})),
                enabled: request.enabled.unwrap_or(true),
                misfire_policy: request.misfire_policy,
                retry_policy: request.retry_policy,
            },
            Utc::now(),
        )
        .await
        .map_err(map_error)?;
    Ok((StatusCode::CREATED, Json(job)).into_response())
}

/// `GET /api/v1/schedules?cursor=&limit=&search=&enabled=`
pub async fn list(
    State(state): State<AppState>,
    Query(params): Query<ListSchedulesParams>,
) -> Result<Response, ApiError> {
    let repo = require_schedules(&state)?;
    let page = repo
        .list(
            params.limit.unwrap_or(50),
            params.cursor,
            params.enabled,
            params.search,
        )
        .await
        .map_err(map_error)?;
    Ok(Json(json!({ "items": page.items, "next_cursor": page.next_cursor })).into_response())
}

/// `GET /api/v1/schedules/{id}`
pub async fn get(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<Response, ApiError> {
    let repo = require_schedules(&state)?;
    let job = repo.get(id).await.map_err(map_error)?;
    match job {
        Some(job) => Ok(Json(job).into_response()),
        None => Err(ApiError::coded(
            404,
            "not_found",
            "schedule not found",
            json!({}),
        )),
    }
}

/// `PUT /api/v1/schedules/{id}` — presence-aware patch; recomputes
/// `next_run_at` (an `{enabled}` patch is the UI toggle).
pub async fn update(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    Json(request): Json<UpdateScheduleRequest>,
) -> Result<Response, ApiError> {
    let repo = require_schedules(&state)?;
    let project_id = match &request.project_id {
        None => None,
        Some(None) => Some(None),
        Some(Some(raw)) if raw.trim().is_empty() => Some(None),
        Some(Some(raw)) => Some(Some(parse_uuid_field(raw, "project_id")?)),
    };
    let starts_at = match &request.starts_at {
        None => None,
        Some(None) => Some(None),
        Some(Some(raw)) if raw.trim().is_empty() => Some(None),
        Some(Some(raw)) => Some(Some(parse_dt_field(raw, "starts_at")?)),
    };
    let ends_at = match &request.ends_at {
        None => None,
        Some(None) => Some(None),
        Some(Some(raw)) if raw.trim().is_empty() => Some(None),
        Some(Some(raw)) => Some(Some(parse_dt_field(raw, "ends_at")?)),
    };
    let agent_id = match &request.agent_id {
        None => None,
        Some(raw) => Some(parse_uuid_field(raw, "agent_id")?),
    };
    let job = repo
        .update(
            id,
            SchedulePatch {
                project_id,
                agent_id,
                name: request.name,
                cron: request.cron,
                timezone: request.timezone,
                starts_at,
                ends_at,
                objective: request.objective,
                success_criteria: request.success_criteria,
                budget: request.budget,
                enabled: request.enabled,
                misfire_policy: request.misfire_policy,
                retry_policy: request.retry_policy,
                expected_version: request.expected_version,
            },
            Utc::now(),
        )
        .await
        .map_err(map_error)?;
    Ok(Json(job).into_response())
}

/// `DELETE /api/v1/schedules/{id}` — hard delete (runs cascade).
pub async fn delete(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<Response, ApiError> {
    let repo = require_schedules(&state)?;
    repo.delete(id).await.map_err(map_error)?;
    Ok(Json(json!({ "deleted": true, "id": id })).into_response())
}

/// `POST /api/v1/schedules/{id}/run` — manual run (202): creates the
/// task + pending run; `next_run_at` is unchanged.
pub async fn run_now(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    body: Bytes,
) -> Result<Response, ApiError> {
    optional_empty_json(body)?;
    let repo = require_schedules(&state)?;
    let run = repo
        .create_manual_run(id, Utc::now())
        .await
        .map_err(map_error)?;
    Ok((StatusCode::ACCEPTED, Json(run)).into_response())
}

/// `GET /api/v1/schedules/{id}/runs?cursor=&limit=`
pub async fn list_runs(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    Query(params): Query<ListRunsParams>,
) -> Result<Response, ApiError> {
    let repo = require_schedules(&state)?;
    let page = repo
        .list_runs(id, params.limit.unwrap_or(50), params.cursor)
        .await
        .map_err(map_error)?;
    Ok(Json(json!({ "items": page.items, "next_cursor": page.next_cursor })).into_response())
}

/// `GET /api/v1/schedules/{id}/runs/{run_id}`
pub async fn get_run(
    State(state): State<AppState>,
    Path((id, run_id)): Path<(Uuid, Uuid)>,
) -> Result<Response, ApiError> {
    let repo = require_schedules(&state)?;
    // Unknown schedule vs. run of another schedule both read as 404.
    let run = repo.get_run(id, run_id).await.map_err(map_error)?;
    match run {
        Some(run) => Ok(Json(run).into_response()),
        None => Err(ApiError::coded(
            404,
            "not_found",
            "schedule run not found",
            json!({}),
        )),
    }
}

fn optional_empty_json(body: Bytes) -> Result<(), ApiError> {
    if body.iter().all(|b| b.is_ascii_whitespace()) {
        return Ok(());
    }
    let value: Value = serde_json::from_slice(&body)
        .map_err(|e| validation("body", format!("invalid JSON body: {e}")))?;
    if value.is_null() || value.is_object() {
        Ok(())
    } else {
        Err(validation("body", "body must be a JSON object"))
    }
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
