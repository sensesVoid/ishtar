//! Improvement-proposal endpoints (EXT-01): generation from recent
//! failed/weak tasks, eval cases, dry-run evaluation, human
//! decision, publish-as-new-version, and rollback.
//!
//! Nothing on this surface applies a proposal automatically:
//! generation stores `proposed`, evaluation stores its dry-run
//! report and returns to `proposed`, approval only marks `approved`,
//! and publish (approved only, at the proposal's base version)
//! creates exactly one new agent version. `published` rows are
//! immutable. Responses never carry permissions payloads, protected
//! instructions, execution tokens, or secrets.

use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use ishtar_agents::{ImprovementService, ImprovementServiceError, NewEvalCaseInput};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::error::ApiError;
use crate::state::AppState;

#[derive(Debug, Deserialize)]
pub struct CreateImprovementRequest {
    /// Required optimistic-concurrency base (`422`/`409` otherwise).
    #[serde(default)]
    pub base_version: Option<i32>,
    /// Absent = recent failed/weak tasks; `[]` = no tasks.
    #[serde(default)]
    pub task_ids: Option<Vec<Uuid>>,
}

#[derive(Debug, Deserialize)]
pub struct DecisionRequest {
    #[serde(default)]
    pub decision: Option<String>,
    #[serde(default)]
    pub reason: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct RollbackRequest {
    #[serde(default)]
    pub version: Option<i32>,
    #[serde(default)]
    pub expected_version: Option<i32>,
}

#[derive(Debug, Deserialize)]
pub struct CreateEvalCaseRequest {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub agent_id: Option<Uuid>,
    #[serde(default)]
    pub objective: Option<String>,
    #[serde(default)]
    pub success_criteria: Option<Value>,
    #[serde(default)]
    pub fixture: Option<Value>,
    #[serde(default)]
    pub enabled: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
pub struct ListEvalCasesParams {
    #[serde(default)]
    pub agent_id: Option<String>,
}

/// `POST /api/v1/agents/{id}/improvements` — generate + validate a
/// proposal from recent failed/weak tasks (201, stored `proposed`).
pub async fn create(
    State(state): State<AppState>,
    Path(agent_id): Path<Uuid>,
    Json(request): Json<CreateImprovementRequest>,
) -> Result<Response, ApiError> {
    let service = require_improvements(&state)?;
    let base_version = request
        .base_version
        .ok_or_else(|| ApiError::Validation("base_version is required".to_owned()))?;
    let view = service
        .propose(agent_id, base_version, request.task_ids)
        .await
        .map_err(map_service_error)?;
    Ok((StatusCode::CREATED, Json(view)).into_response())
}

/// `GET /api/v1/agents/{id}/improvements` — history, newest first.
pub async fn list_for_agent(
    State(state): State<AppState>,
    Path(agent_id): Path<Uuid>,
) -> Result<Response, ApiError> {
    let service = require_improvements(&state)?;
    let views = service.list(agent_id).await.map_err(map_service_error)?;
    Ok(Json(json!({ "items": views, "next_cursor": null })).into_response())
}

/// `POST /api/v1/agents/{id}/improvements/rollback` — publish a prior
/// version's proposable snapshot as a new version.
pub async fn rollback(
    State(state): State<AppState>,
    Path(agent_id): Path<Uuid>,
    Json(request): Json<RollbackRequest>,
) -> Result<Response, ApiError> {
    let service = require_improvements(&state)?;
    let version = request
        .version
        .ok_or_else(|| ApiError::Validation("version is required".to_owned()))?;
    let expected_version = request
        .expected_version
        .ok_or_else(|| ApiError::Validation("expected_version is required".to_owned()))?;
    let agent = service
        .rollback(agent_id, version, expected_version)
        .await
        .map_err(map_service_error)?;
    Ok(Json(agent).into_response())
}

/// `GET /api/v1/improvements/{id}` — proposal + eval + diff
/// (+ monitoring counts when published).
pub async fn get(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<Response, ApiError> {
    let service = require_improvements(&state)?;
    let view = service.get(id).await.map_err(map_service_error)?;
    Ok(Json(view).into_response())
}

/// `POST /api/v1/improvements/{id}/evaluate` — dry-run evaluation;
/// stores the report and returns the proposal to `proposed`.
pub async fn evaluate(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<Response, ApiError> {
    let service = require_improvements(&state)?;
    let view = service.evaluate(id).await.map_err(map_service_error)?;
    Ok(Json(view).into_response())
}

/// `POST /api/v1/improvements/{id}/decision` — `{decision, reason?}`.
pub async fn decision(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    Json(request): Json<DecisionRequest>,
) -> Result<Response, ApiError> {
    let service = require_improvements(&state)?;
    let raw = request
        .decision
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| ApiError::Validation("decision is required".to_owned()))?;
    let approve = match raw {
        "approve" => true,
        "reject" => false,
        other => {
            return Err(ApiError::Validation(format!("invalid decision '{other}'")));
        }
    };
    let view = service
        .decide(id, approve, request.reason)
        .await
        .map_err(map_service_error)?;
    Ok(Json(view).into_response())
}

/// `POST /api/v1/improvements/{id}/publish` — approved only; creates
/// exactly one new agent version and marks the proposal `published`.
pub async fn publish(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<Response, ApiError> {
    let service = require_improvements(&state)?;
    let view = service.publish(id).await.map_err(map_service_error)?;
    Ok(Json(view).into_response())
}

/// `POST /api/v1/eval-cases` — create one dry-run case (201).
pub async fn create_eval_case(
    State(state): State<AppState>,
    Json(request): Json<CreateEvalCaseRequest>,
) -> Result<Response, ApiError> {
    let service = require_improvements(&state)?;
    let case = service
        .create_eval_case(NewEvalCaseInput {
            name: request.name.unwrap_or_default(),
            agent_id: request.agent_id,
            objective: request.objective.unwrap_or_default(),
            success_criteria: request.success_criteria.unwrap_or(Value::Null),
            fixture: request.fixture.unwrap_or_else(|| json!({})),
            enabled: request.enabled,
        })
        .await
        .map_err(map_service_error)?;
    Ok((StatusCode::CREATED, Json(case)).into_response())
}

/// `GET /api/v1/eval-cases?agent_id=` — enabled + disabled cases;
/// fixtures scrubbed of execution tokens.
pub async fn list_eval_cases(
    State(state): State<AppState>,
    Query(params): Query<ListEvalCasesParams>,
) -> Result<Response, ApiError> {
    let service = require_improvements(&state)?;
    let agent_id = match params.agent_id.as_deref() {
        Some(raw) if !raw.trim().is_empty() => Some(
            Uuid::parse_str(raw.trim())
                .map_err(|_| ApiError::Validation(format!("invalid agent_id '{raw}'")))?,
        ),
        _ => None,
    };
    let cases = service
        .list_eval_cases(agent_id)
        .await
        .map_err(map_service_error)?;
    Ok(Json(json!({ "items": cases, "next_cursor": null })).into_response())
}

fn require_improvements(state: &AppState) -> Result<Arc<ImprovementService>, ApiError> {
    state.improvements().ok_or_else(|| {
        ApiError::Unavailable("improvements are unavailable (not configured)".to_owned())
    })
}

/// Translate an improvement-service error into the API envelope.
/// `pub(crate)` so the EXT-02 config routes can delegate agent
/// rollback to the EXT-01 service with identical envelopes.
pub(crate) fn map_service_error(error: ImprovementServiceError) -> ApiError {
    match error {
        ImprovementServiceError::Validation { field, message } => {
            ApiError::coded(422, "validation_error", message, json!({ "field": field }))
        }
        ImprovementServiceError::InvalidModelOutput { reason, output } => ApiError::coded(
            422,
            "validation_error",
            format!("invalid model output: {reason}"),
            json!({ "field": "model_output", "output": output }),
        ),
        ImprovementServiceError::InvalidSkillRefs { missing, retired } => ApiError::coded(
            422,
            "invalid_skill_refs",
            "unknown or retired skill references",
            json!({ "missing": missing, "retired": retired }),
        ),
        ImprovementServiceError::MemoryUnavailable(_) => ApiError::coded(
            503,
            "memory_unavailable",
            "memory unavailable: cannot verify skill references",
            json!({}),
        ),
        ImprovementServiceError::NotFound(_) => ApiError::NotFound,
        ImprovementServiceError::VersionConflict { expected, current } => ApiError::coded(
            409,
            "version_conflict",
            format!("version conflict: expected {expected}, current version is {current}"),
            json!({ "expected_version": expected, "current_version": current }),
        ),
        ImprovementServiceError::InvalidTransition(message) => ApiError::coded(
            409,
            "invalid_transition",
            format!("invalid transition: {message}"),
            json!({}),
        ),
        ImprovementServiceError::Gateway(error) => ApiError::from_gateway_error(error),
        ImprovementServiceError::Repository(message) => {
            ApiError::Internal(anyhow::anyhow!(message))
        }
    }
}
