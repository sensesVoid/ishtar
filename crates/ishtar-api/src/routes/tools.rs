//! Tool registry + per-agent assignment endpoints (AGT-07).
//!
//! The in-code registry (AGT-02) projects descriptors into the
//! Postgres `tools` table at startup; the AGT-03 MCP gate already
//! enforces `agent_tools` assignments per call. These routes are the
//! missing read/assign surface the Agent Manager UI consumes:
//!
//! - `GET /api/v1/tools` — every projected descriptor (key order),
//!   including instance-disabled rows with `enabled: false`.
//! - `GET /api/v1/agents/{id}/tools` — one agent's assignments.
//! - `PUT /api/v1/agents/{id}/tools` `{tool_keys}` — full-replace
//!   sync: omitted keys are unassigned, new keys assigned enabled.
//!   Unknown keys fail `422 unknown_tools` and instance-disabled keys
//!   `422 disabled_tools`, both before any mutation, so a bad replace
//!   never partially applies. Assignment alone still
//!   grants nothing by itself at call time beyond the AGT-03/AGT-05
//!   gates (registration + assignment + policy all must allow).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};
use ishtar_agents::AgentServiceError;
use ishtar_core::ports::{AgentToolAssignment, RepoError, ToolRecord, ToolRepository};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::error::ApiError;
use crate::state::AppState;

/// `PUT /api/v1/agents/{id}/tools` body: the full desired set of
/// tool keys (absent = empty set = clear all assignments).
#[derive(Debug, Default, Deserialize)]
pub struct ReplaceAgentToolsRequest {
    #[serde(default)]
    pub tool_keys: Vec<String>,
}

/// `GET /api/v1/tools` — every projected tool, key order.
pub async fn list_tools(State(state): State<AppState>) -> Result<Response, ApiError> {
    let repo = require_tool_repo(&state)?;
    let records = repo.list(false).await.map_err(map_repo_error)?;
    let items: Vec<Value> = records.iter().map(tool_json).collect();
    Ok(Json(json!({ "items": items })).into_response())
}

/// `GET /api/v1/agents/{id}/tools` — the agent's assignments, key order.
pub async fn list_agent_tools(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<Response, ApiError> {
    let repo = require_tool_repo(&state)?;
    require_agent(&state, id).await?;
    let assignments = repo.list_agent_tools(id).await.map_err(map_repo_error)?;
    Ok(Json(assignments_json(&assignments)).into_response())
}

/// `PUT /api/v1/agents/{id}/tools` — replace the agent's assignments
/// with exactly `tool_keys` (deduped, order preserved on input;
/// stored/returned in key order by the repository).
pub async fn replace_agent_tools(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    Json(request): Json<ReplaceAgentToolsRequest>,
) -> Result<Response, ApiError> {
    let repo = require_tool_repo(&state)?;
    require_agent(&state, id).await?;

    // Normalise first: trim, reject blanks, dedupe preserving order.
    let mut seen = HashSet::new();
    let mut wanted: Vec<String> = Vec::new();
    for raw in &request.tool_keys {
        let key = raw.trim().to_owned();
        if key.is_empty() {
            return Err(ApiError::coded(
                422,
                "validation_error",
                "tool_keys must not contain blank entries",
                json!({ "field": "tool_keys" }),
            ));
        }
        if seen.insert(key.clone()) {
            wanted.push(key);
        }
    }

    // Validate every key against the projection before mutating, so
    // an unknown key cannot leave a half-applied replace behind.
    let records = repo.list(false).await.map_err(map_repo_error)?;
    let by_key: HashMap<&str, &ToolRecord> = records
        .iter()
        .map(|record| (record.descriptor.key.as_str(), record))
        .collect();
    let unknown: Vec<&str> = wanted
        .iter()
        .map(String::as_str)
        .filter(|key| !by_key.contains_key(key))
        .collect();
    if !unknown.is_empty() {
        return Err(ApiError::coded(
            422,
            "unknown_tools",
            "unknown tool keys are not registered",
            json!({ "unknown": unknown }),
        ));
    }
    // Instance-disabled projection rows (e.g. `shell.exec` in shipped
    // v1) can never run; assigning one would put a dead tool into the
    // authoritative assignment record other surfaces trust. Reject
    // like unknown keys, before any mutation.
    let disabled: Vec<&str> = wanted
        .iter()
        .map(String::as_str)
        .filter(|key| !by_key[key].enabled)
        .collect();
    if !disabled.is_empty() {
        return Err(ApiError::coded(
            422,
            "disabled_tools",
            "tool keys are disabled instance-wide and cannot be assigned",
            json!({ "disabled": disabled }),
        ));
    }

    // Sync: unassign dropped keys, assign the full wanted set.
    let wanted_set: HashSet<&str> = wanted.iter().map(String::as_str).collect();
    let current = repo.list_agent_tools(id).await.map_err(map_repo_error)?;
    for assignment in &current {
        if !wanted_set.contains(assignment.tool_key.as_str()) {
            repo.unassign(id, assignment.tool_id)
                .await
                .map_err(map_repo_error)?;
        }
    }
    for key in &wanted {
        let record = by_key[key.as_str()];
        repo.assign(id, record.id, json!({}), true)
            .await
            .map_err(map_repo_error)?;
    }

    let assignments = repo.list_agent_tools(id).await.map_err(map_repo_error)?;
    Ok(Json(assignments_json(&assignments)).into_response())
}

fn require_tool_repo(state: &AppState) -> Result<Arc<dyn ToolRepository>, ApiError> {
    state.tool_repo().ok_or_else(|| {
        ApiError::coded(
            503,
            "tools_unavailable",
            "tools are unavailable (not configured)",
            json!({}),
        )
    })
}

/// The agent must exist before its assignments are read or changed;
/// an unknown id is a plain 404 (the repository would otherwise
/// return an empty list for reads).
async fn require_agent(state: &AppState, id: Uuid) -> Result<(), ApiError> {
    let service = state.agents().ok_or_else(|| {
        ApiError::Unavailable("agents are unavailable (not configured)".to_owned())
    })?;
    service.get(id).await.map_err(|error| match error {
        AgentServiceError::NotFound(_) => ApiError::NotFound,
        AgentServiceError::Repository(message) => ApiError::Internal(anyhow::anyhow!(message)),
        other => ApiError::Internal(anyhow::anyhow!("agent lookup failed: {other}")),
    })?;
    Ok(())
}

fn map_repo_error(error: RepoError) -> ApiError {
    match error {
        RepoError::NotFound => ApiError::NotFound,
        RepoError::Validation(message) => ApiError::coded(
            422,
            "validation_error",
            message,
            json!({ "field": "tool_keys" }),
        ),
        RepoError::Conflict(message) => ApiError::Conflict(message),
        RepoError::VersionConflict { expected, current } => ApiError::coded(
            409,
            "version_conflict",
            format!("version conflict: expected {expected}, current version is {current}"),
            json!({ "expected_version": expected, "current_version": current }),
        ),
        // Driver detail is logged by `ApiError::Internal`, never returned.
        RepoError::Database(message) => ApiError::Internal(anyhow::anyhow!(message)),
    }
}

fn tool_json(record: &ToolRecord) -> Value {
    let descriptor = &record.descriptor;
    json!({
        "id": record.id,
        "key": descriptor.key,
        "name": descriptor.name,
        "description": descriptor.description,
        "risk": descriptor.risk.as_str(),
        "timeout_ms": descriptor.timeout_ms(),
        "enabled": record.enabled,
    })
}

fn assignment_json(assignment: &AgentToolAssignment) -> Value {
    json!({
        "agent_id": assignment.agent_id,
        "tool_id": assignment.tool_id,
        "tool_key": assignment.tool_key,
        "enabled": assignment.enabled,
        "config": assignment.config,
    })
}

fn assignments_json(assignments: &[AgentToolAssignment]) -> Value {
    let items: Vec<Value> = assignments.iter().map(assignment_json).collect();
    json!({ "items": items })
}
