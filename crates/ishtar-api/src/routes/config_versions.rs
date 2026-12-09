//! Generic configuration-version endpoints (EXT-02): one read model
//! over workflow/schedule/project/settings snapshots (and agents via
//! `agent_versions`), diffs, rollback-as-new-version, and the
//! settings singleton write path.
//!
//! ```text
//! GET  /api/v1/config/{entity_type}/{id}/versions
//! GET  /api/v1/config/{entity_type}/{id}/versions/{version}
//! GET  /api/v1/config/{entity_type}/{id}/diff?from=&to=
//! GET  /api/v1/config/{entity_type}/{id}/versions/{version}/diff?against=
//! POST /api/v1/config/{entity_type}/{id}/rollback   {version, expected_version}
//! GET  /api/v1/config/settings/settings
//! PUT  /api/v1/config/settings/settings             {values, expected_version}
//! ```
//!
//! Agent rollback delegates to the EXT-01 improvement service
//! (proposable fields only; current permissions preserved) so agent
//! history is never duplicated into `config_versions`.

use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::response::{IntoResponse, Response};
use ishtar_core::services::{ConfigVersionService, ConfigVersionServiceError};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::error::ApiError;
use crate::state::AppState;

#[derive(Debug, Default, Deserialize)]
pub struct ListVersionsParams {
    #[serde(default)]
    pub limit: Option<usize>,
}

#[derive(Debug, Default, Deserialize)]
pub struct DiffParams {
    #[serde(default)]
    pub from: Option<i32>,
    #[serde(default)]
    pub to: Option<i32>,
}

#[derive(Debug, Default, Deserialize)]
pub struct DiffAgainstParams {
    #[serde(default)]
    pub against: Option<i32>,
}

#[derive(Debug, Deserialize)]
pub struct RollbackRequest {
    #[serde(default)]
    pub version: Option<i32>,
    #[serde(default)]
    pub expected_version: Option<i32>,
}

#[derive(Debug, Deserialize)]
pub struct PutSettingsRequest {
    #[serde(default)]
    pub values: Option<Value>,
    #[serde(default)]
    pub expected_version: Option<i32>,
}

fn require_config_versions(state: &AppState) -> Result<Arc<ConfigVersionService>, ApiError> {
    state.config_versions().ok_or_else(|| {
        ApiError::Unavailable("config versions are unavailable (not configured)".to_owned())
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

fn map_error(error: ConfigVersionServiceError) -> ApiError {
    match error {
        ConfigVersionServiceError::Validation { field, message } => validation(&field, message),
        ConfigVersionServiceError::NotFound => {
            ApiError::coded(404, "not_found", "config version not found", json!({}))
        }
        ConfigVersionServiceError::VersionConflict { expected, current } => ApiError::coded(
            409,
            "version_conflict",
            format!("version conflict: expected {expected}, current version is {current}"),
            json!({ "expected_version": expected, "current_version": current }),
        ),
        ConfigVersionServiceError::Database(message) => {
            ApiError::Internal(anyhow::anyhow!(message))
        }
    }
}

fn parse_version(raw: &str) -> Result<i32, ApiError> {
    raw.trim()
        .parse::<i32>()
        .map_err(|_| validation("version", format!("invalid version '{raw}'")))
}

/// `GET /api/v1/config/{entity_type}/{id}/versions?limit=` — newest first.
pub async fn list_versions(
    State(state): State<AppState>,
    Path((entity_type, entity_id)): Path<(String, String)>,
    Query(params): Query<ListVersionsParams>,
) -> Result<Response, ApiError> {
    let service = require_config_versions(&state)?;
    let items = service
        .list_versions(&entity_type, &entity_id, params.limit.unwrap_or(50))
        .await
        .map_err(map_error)?;
    Ok(Json(json!({ "items": items, "next_cursor": null })).into_response())
}

/// `GET /api/v1/config/{entity_type}/{id}/versions/{version}`
pub async fn get_version(
    State(state): State<AppState>,
    Path((entity_type, entity_id, version)): Path<(String, String, String)>,
) -> Result<Response, ApiError> {
    let service = require_config_versions(&state)?;
    let version = parse_version(&version)?;
    let item = service
        .get_version(&entity_type, &entity_id, version)
        .await
        .map_err(map_error)?;
    Ok(Json(item).into_response())
}

/// `GET /api/v1/config/{entity_type}/{id}/diff?from=&to=`
pub async fn diff(
    State(state): State<AppState>,
    Path((entity_type, entity_id)): Path<(String, String)>,
    Query(params): Query<DiffParams>,
) -> Result<Response, ApiError> {
    let service = require_config_versions(&state)?;
    let from = params
        .from
        .ok_or_else(|| validation("from", "from version is required"))?;
    let to = params
        .to
        .ok_or_else(|| validation("to", "to version is required"))?;
    let diff = service
        .diff(&entity_type, &entity_id, from, to)
        .await
        .map_err(map_error)?;
    Ok(Json(diff).into_response())
}

/// `GET /api/v1/config/{entity_type}/{id}/versions/{version}/diff?against=`
/// — diff of `against` -> `version`.
pub async fn diff_against(
    State(state): State<AppState>,
    Path((entity_type, entity_id, version)): Path<(String, String, String)>,
    Query(params): Query<DiffAgainstParams>,
) -> Result<Response, ApiError> {
    let service = require_config_versions(&state)?;
    let version = parse_version(&version)?;
    let against = params
        .against
        .ok_or_else(|| validation("against", "against version is required"))?;
    let diff = service
        .diff(&entity_type, &entity_id, against, version)
        .await
        .map_err(map_error)?;
    Ok(Json(diff).into_response())
}

/// `POST /api/v1/config/{entity_type}/{id}/rollback`
/// `{version, expected_version}` — creates a new version; history is
/// never rewritten. Agents delegate to EXT-01 (response is the agent).
pub async fn rollback(
    State(state): State<AppState>,
    Path((entity_type, entity_id)): Path<(String, String)>,
    Json(request): Json<RollbackRequest>,
) -> Result<Response, ApiError> {
    let version = request
        .version
        .ok_or_else(|| validation("version", "version is required"))?;
    let expected_version = request
        .expected_version
        .ok_or_else(|| validation("expected_version", "expected_version is required"))?;

    if entity_type.trim().eq_ignore_ascii_case("agent") {
        let improvements = state.improvements().ok_or_else(|| {
            ApiError::Unavailable("improvements are unavailable (not configured)".to_owned())
        })?;
        let agent_id = Uuid::parse_str(entity_id.trim())
            .map_err(|_| validation("entity_id", format!("invalid entity_id '{entity_id}'")))?;
        let agent = improvements
            .rollback(agent_id, version, expected_version)
            .await
            .map_err(crate::routes::improvements::map_service_error)?;
        return Ok(Json(agent).into_response());
    }

    let service = require_config_versions(&state)?;
    let rolled = service
        .rollback(&entity_type, &entity_id, version, expected_version, None)
        .await
        .map_err(map_error)?;
    Ok(Json(rolled).into_response())
}

/// `GET /api/v1/config/settings/settings` — the settings singleton.
pub async fn get_settings(State(state): State<AppState>) -> Result<Response, ApiError> {
    let service = require_config_versions(&state)?;
    let (version, values) = service.get_settings().await.map_err(map_error)?;
    Ok(Json(json!({
        "entity_type": "settings",
        "entity_id": "settings",
        "version": version,
        "values": values,
    }))
    .into_response())
}

/// `PUT /api/v1/config/settings/settings` — `{values, expected_version}`.
/// Secret-looking keys are dropped before storage (only `secret_ref`
/// references are kept), so snapshots and rollbacks can never carry
/// or resurrect a secret value.
pub async fn put_settings(
    State(state): State<AppState>,
    Json(request): Json<PutSettingsRequest>,
) -> Result<Response, ApiError> {
    let service = require_config_versions(&state)?;
    let created = service
        .put_settings(
            request.values.unwrap_or(Value::Null),
            request.expected_version,
            None,
        )
        .await
        .map_err(map_error)?;
    Ok(Json(created).into_response())
}
