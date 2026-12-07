//! Agent endpoints (AGT-01): CRUD with optimistic concurrency, status
//! changes, and immutable version history. Skill references are ids
//! only — bodies are never accepted or returned here (the existing
//! `GET /skills/{id}` detail route serves bodies from Mem_Gods).

use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use ishtar_agents::{AgentService, AgentServiceError};
use ishtar_domain::agent::{AgentConfig, AgentPatch, AgentStatus, MemoryScope};
use serde::{Deserialize, Deserializer};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::error::ApiError;
use crate::state::AppState;

#[derive(Debug, Deserialize)]
pub struct CreateAgentRequest {
    /// Required (validated like a blank/missing name: `422`).
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub role: Option<String>,
    /// Required (`422` when absent).
    #[serde(default)]
    pub instructions: Option<String>,
    #[serde(default)]
    pub model_provider: Option<String>,
    #[serde(default)]
    pub model_id: Option<String>,
    #[serde(default)]
    pub skill_ids: Vec<i64>,
    /// `global | project | required`; absent = `project`.
    #[serde(default)]
    pub memory_scope: Option<String>,
    #[serde(default)]
    pub permissions: Option<Value>,
    #[serde(default)]
    pub limits: Option<Value>,
    /// `active | paused | disabled`; absent = `active`.
    #[serde(default)]
    pub status: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct UpdateAgentRequest {
    /// Optimistic-concurrency token; required on every update
    /// (`422` when absent, like a non-positive value).
    #[serde(default)]
    pub expected_version: Option<i32>,
    #[serde(default)]
    pub name: Option<String>,
    /// Absent = unchanged; explicit `null` clears.
    #[serde(default, deserialize_with = "de_option_option_string")]
    pub description: Option<Option<String>>,
    #[serde(default, deserialize_with = "de_option_option_string")]
    pub role: Option<Option<String>>,
    #[serde(default)]
    pub instructions: Option<String>,
    #[serde(default, deserialize_with = "de_option_option_string")]
    pub model_provider: Option<Option<String>>,
    #[serde(default, deserialize_with = "de_option_option_string")]
    pub model_id: Option<Option<String>>,
    #[serde(default)]
    pub skill_ids: Option<Vec<i64>>,
    #[serde(default)]
    pub memory_scope: Option<String>,
    #[serde(default)]
    pub permissions: Option<Value>,
    #[serde(default)]
    pub limits: Option<Value>,
    #[serde(default)]
    pub status: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct SetAgentStatusRequest {
    /// Required (`422` when absent or unknown).
    #[serde(default)]
    pub status: Option<String>,
    /// Optional optimistic-concurrency guard for the status change.
    #[serde(default)]
    pub expected_version: Option<i32>,
}

#[derive(Debug, Default, Deserialize)]
pub struct ListAgentsParams {
    #[serde(default)]
    pub status: Option<String>,
    /// Resume after this agent id (the previous page's last item).
    #[serde(default)]
    pub cursor: Option<String>,
    #[serde(default)]
    pub limit: Option<u32>,
}

/// `POST /api/v1/agents` — create at version 1 (201).
pub async fn create(
    State(state): State<AppState>,
    Json(request): Json<CreateAgentRequest>,
) -> Result<Response, ApiError> {
    let service = require_agents(&state)?;
    let config = AgentConfig {
        name: request
            .name
            .ok_or_else(|| ApiError::Validation("name is required".to_owned()))?,
        description: request.description,
        role: request.role,
        instructions: request
            .instructions
            .ok_or_else(|| ApiError::Validation("instructions is required".to_owned()))?,
        model_provider: request.model_provider,
        model_id: request.model_id,
        skill_ids: request.skill_ids,
        memory_scope: match request.memory_scope.as_deref() {
            Some(raw) => parse_memory_scope(raw)?,
            None => MemoryScope::Project,
        },
        permissions: request.permissions.unwrap_or_else(|| json!({})),
        limits: request.limits.unwrap_or_else(|| json!({})),
        status: match request.status.as_deref() {
            Some(raw) => parse_agent_status(raw)?,
            None => AgentStatus::Active,
        },
    };
    let agent = service.create(config).await.map_err(map_service_error)?;
    Ok((StatusCode::CREATED, Json(agent)).into_response())
}

/// `GET /api/v1/agents?status=&cursor=&limit=` — newest first.
pub async fn list(
    State(state): State<AppState>,
    Query(params): Query<ListAgentsParams>,
) -> Result<Response, ApiError> {
    let service = require_agents(&state)?;
    let status = match params.status.as_deref() {
        Some(raw) if !raw.trim().is_empty() => Some(parse_agent_status(raw)?),
        _ => None,
    };
    let cursor = match params.cursor.as_deref() {
        Some(raw) if !raw.trim().is_empty() => Some(
            Uuid::parse_str(raw.trim())
                .map_err(|_| ApiError::Validation(format!("invalid cursor '{raw}'")))?,
        ),
        _ => None,
    };
    let page = service
        .list(status, cursor, params.limit)
        .await
        .map_err(map_service_error)?;
    Ok(Json(json!({ "items": page.items, "next_cursor": page.next_cursor })).into_response())
}

/// `GET /api/v1/agents/{id}`
pub async fn get(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<Response, ApiError> {
    let service = require_agents(&state)?;
    let agent = service.get(id).await.map_err(map_service_error)?;
    Ok(Json(agent).into_response())
}

/// `PUT /api/v1/agents/{id}` — `{expected_version, ...patch}`; every
/// successful update increments the version and appends a snapshot.
pub async fn update(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    Json(request): Json<UpdateAgentRequest>,
) -> Result<Response, ApiError> {
    let service = require_agents(&state)?;
    let expected_version = request
        .expected_version
        .ok_or_else(|| ApiError::Validation("expected_version is required".to_owned()))?;
    let patch = AgentPatch {
        name: request.name,
        description: request.description,
        role: request.role,
        instructions: request.instructions,
        model_provider: request.model_provider,
        model_id: request.model_id,
        skill_ids: request.skill_ids,
        memory_scope: match request.memory_scope.as_deref() {
            Some(raw) => Some(parse_memory_scope(raw)?),
            None => None,
        },
        permissions: request.permissions,
        limits: request.limits,
        status: match request.status.as_deref() {
            Some(raw) => Some(parse_agent_status(raw)?),
            None => None,
        },
    };
    let agent = service
        .update(id, expected_version, patch)
        .await
        .map_err(map_service_error)?;
    Ok(Json(agent).into_response())
}

/// `POST /api/v1/agents/{id}/status` — `{status, expected_version?}`.
pub async fn set_status(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    Json(request): Json<SetAgentStatusRequest>,
) -> Result<Response, ApiError> {
    let service = require_agents(&state)?;
    let raw_status = request
        .status
        .ok_or_else(|| ApiError::Validation("status is required".to_owned()))?;
    let status = parse_agent_status(&raw_status)?;
    let agent = service
        .set_status(id, status, request.expected_version)
        .await
        .map_err(map_service_error)?;
    Ok(Json(agent).into_response())
}

/// `GET /api/v1/agents/{id}/versions` — immutable snapshots, ascending.
pub async fn versions(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<Response, ApiError> {
    let service = require_agents(&state)?;
    let items = service.list_versions(id).await.map_err(map_service_error)?;
    Ok(Json(json!({ "items": items, "next_cursor": null })).into_response())
}

fn require_agents(state: &AppState) -> Result<Arc<AgentService>, ApiError> {
    state
        .agents()
        .ok_or_else(|| ApiError::Unavailable("agents are unavailable (not configured)".to_owned()))
}

fn parse_agent_status(raw: &str) -> Result<AgentStatus, ApiError> {
    AgentStatus::parse(raw).ok_or_else(|| ApiError::Validation(format!("invalid status '{raw}'")))
}

fn parse_memory_scope(raw: &str) -> Result<MemoryScope, ApiError> {
    MemoryScope::parse(raw)
        .ok_or_else(|| ApiError::Validation(format!("invalid memory_scope '{raw}'")))
}

/// Deserialise a present `string | null` PATCH field: `null` becomes
/// `Some(None)` (clear) and a string becomes `Some(Some(..))`. Absent
/// fields never reach this function and take the `Default` (`None`,
/// unchanged).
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

/// Translate an agent-service error into the API error envelope.
fn map_service_error(error: AgentServiceError) -> ApiError {
    match error {
        AgentServiceError::Validation { field, message } => {
            ApiError::coded(422, "validation_error", message, json!({ "field": field }))
        }
        AgentServiceError::InvalidSkillRefs { missing, retired } => ApiError::coded(
            422,
            "invalid_skill_refs",
            "unknown or retired skill references",
            json!({ "missing": missing, "retired": retired }),
        ),
        AgentServiceError::MemoryUnavailable(_) => ApiError::coded(
            503,
            "memory_unavailable",
            "memory unavailable: cannot verify skill references",
            json!({}),
        ),
        AgentServiceError::NotFound(_) | AgentServiceError::SkillNotFound(_) => ApiError::NotFound,
        AgentServiceError::VersionConflict { expected, current } => ApiError::coded(
            409,
            "version_conflict",
            format!("version conflict: expected {expected}, current version is {current}"),
            json!({ "expected_version": expected, "current_version": current }),
        ),
        AgentServiceError::SkillRetired(id) => ApiError::coded(
            422,
            "skill_retired",
            format!("skill {id} is retired"),
            json!({ "skill_id": id }),
        ),
        // Driver detail is logged by `ApiError::Internal`, never returned.
        AgentServiceError::Repository(message) => ApiError::Internal(anyhow::anyhow!(message)),
    }
}
