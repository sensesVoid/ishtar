//! Plugin lifecycle endpoints (EXT-04).
//!
//! Thin HTTP surface over [`ishtar_plugins::PluginManager`]:
//! discover/install from operator-approved local bundle
//! directories, configure (schema-validated, secret-free),
//! enable/disable/uninstall, capabilities and versions. Every
//! response is the allowlisted plugin view — bundle paths and
//! secrets never serialize. Enabling registers tools but assigns
//! nothing and grants nothing (see `PluginManager` docs).

use std::path::PathBuf;
use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use ishtar_core::ports::Plugin;
use ishtar_core::services::sanitize_config_value;
use ishtar_plugins::{PluginError, PluginManager};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::error::ApiError;
use crate::state::AppState;

/// `POST /api/v1/plugins/discover` body.
#[derive(Debug, Deserialize)]
pub struct DiscoverPluginRequest {
    pub source_dir: String,
}

/// `POST /api/v1/plugins/install` body.
#[derive(Debug, Deserialize)]
pub struct InstallPluginRequest {
    pub source_dir: String,
    #[serde(default)]
    pub checksum: Option<String>,
}

/// `POST /api/v1/plugins/{id}/configure` body. `expected_version`
/// present-and-stale is `409 version_conflict`; an
/// `Idempotency-Key` header, when sent, is accepted (configure is
/// version-guarded, so retries surface conflicts honestly
/// instead of replaying silently).
#[derive(Debug, Deserialize)]
pub struct ConfigurePluginRequest {
    pub config: Value,
    #[serde(default)]
    pub expected_version: Option<i32>,
}

/// Optional body for enable/disable/uninstall actions.
#[derive(Debug, Default, Deserialize)]
pub struct PluginActionRequest {
    #[serde(default)]
    pub expected_version: Option<i32>,
}

pub async fn discover_plugin(
    State(state): State<AppState>,
    Json(request): Json<DiscoverPluginRequest>,
) -> Result<Response, ApiError> {
    let manager = require_manager(&state)?;
    let plugin = manager
        .discover(&PathBuf::from(request.source_dir))
        .await
        .map_err(map_plugin_error)?;
    Ok(Json(plugin_json(&plugin)).into_response())
}

pub async fn install_plugin(
    State(state): State<AppState>,
    Json(request): Json<InstallPluginRequest>,
) -> Result<Response, ApiError> {
    let manager = require_manager(&state)?;
    let plugin = manager
        .install(
            &PathBuf::from(request.source_dir),
            request.checksum.as_deref(),
        )
        .await
        .map_err(map_plugin_error)?;
    Ok((StatusCode::CREATED, Json(plugin_json(&plugin))).into_response())
}

pub async fn list_plugins(State(state): State<AppState>) -> Result<Response, ApiError> {
    let manager = require_manager(&state)?;
    let plugins = manager.list().await.map_err(map_plugin_error)?;
    let items: Vec<Value> = plugins.iter().map(plugin_json).collect();
    Ok(Json(json!({ "items": items })).into_response())
}

pub async fn get_plugin(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<Response, ApiError> {
    let manager = require_manager(&state)?;
    let plugin = manager.get(id).await.map_err(map_plugin_error)?;
    Ok(Json(plugin_json(&plugin)).into_response())
}

pub async fn get_capabilities(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<Response, ApiError> {
    let manager = require_manager(&state)?;
    let capabilities = manager.capabilities(id).await.map_err(map_plugin_error)?;
    Ok(Json(capabilities).into_response())
}

pub async fn list_versions(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<Response, ApiError> {
    let manager = require_manager(&state)?;
    let plugin = manager.get(id).await.map_err(map_plugin_error)?;
    let versions = manager
        .versions(&plugin.key)
        .await
        .map_err(map_plugin_error)?;
    let items: Vec<Value> = versions.iter().map(plugin_json).collect();
    Ok(Json(json!({ "items": items })).into_response())
}

pub async fn configure_plugin(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    Json(request): Json<ConfigurePluginRequest>,
) -> Result<Response, ApiError> {
    let manager = require_manager(&state)?;
    let plugin = manager
        .configure(id, &request.config, request.expected_version)
        .await
        .map_err(map_plugin_error)?;
    Ok(Json(plugin_json(&plugin)).into_response())
}

pub async fn enable_plugin(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    request: Option<Json<PluginActionRequest>>,
) -> Result<Response, ApiError> {
    let manager = require_manager(&state)?;
    let expected = request.and_then(|Json(body)| body.expected_version);
    let plugin = manager
        .enable(id, expected)
        .await
        .map_err(map_plugin_error)?;
    Ok(Json(plugin_json(&plugin)).into_response())
}

pub async fn disable_plugin(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<Response, ApiError> {
    let manager = require_manager(&state)?;
    let plugin = manager.disable(id).await.map_err(map_plugin_error)?;
    Ok(Json(plugin_json(&plugin)).into_response())
}

pub async fn uninstall_plugin(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<Response, ApiError> {
    let manager = require_manager(&state)?;
    let plugin = manager.uninstall(id).await.map_err(map_plugin_error)?;
    Ok(Json(plugin_json(&plugin)).into_response())
}

fn require_manager(state: &AppState) -> Result<Arc<PluginManager>, ApiError> {
    state.plugins().ok_or_else(|| {
        ApiError::coded(
            503,
            "plugins_unavailable",
            "plugin management is unavailable (not configured)",
            json!({}),
        )
    })
}

fn map_plugin_error(error: PluginError) -> ApiError {
    match error.code.as_str() {
        "not_found" => ApiError::NotFound,
        "validation_error" => ApiError::coded(422, "validation_error", error.message, json!({})),
        "invalid_bundle" => ApiError::coded(422, "invalid_bundle", error.message, json!({})),
        "checksum_mismatch" => ApiError::coded(422, "checksum_mismatch", error.message, json!({})),
        "invalid_component" => ApiError::coded(422, "invalid_component", error.message, json!({})),
        "plugin_denied" => ApiError::coded(422, "plugin_denied", error.message, json!({})),
        "conflict" => ApiError::Conflict(error.message),
        "version_conflict" => ApiError::coded(409, "version_conflict", error.message, json!({})),
        "invalid_transition" => {
            ApiError::coded(409, "invalid_transition", error.message, json!({}))
        }
        "tool_disabled" => ApiError::coded(409, "tool_disabled", error.message, json!({})),
        _ => ApiError::Internal(anyhow::anyhow!("plugin operation failed: {}", error.code)),
    }
}

/// Allowlisted plugin view. `bundle_path` never serializes;
/// config is re-scrubbed defensively.
fn plugin_json(plugin: &Plugin) -> Value {
    let manifest_tools = plugin
        .manifest
        .get("tools")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.get("key").and_then(Value::as_str))
                .map(|key| {
                    json!({
                        "key": ishtar_plugins::generated_tool_key(&plugin.key, key),
                        "remote_key": key,
                    })
                })
                .collect::<Vec<Value>>()
        })
        .unwrap_or_default();
    json!({
        "id": plugin.id,
        "key": plugin.key,
        "version": plugin.version,
        "name": plugin.name,
        "description": plugin.manifest.get("description").and_then(Value::as_str).unwrap_or_default(),
        "status": plugin.status.as_str(),
        "checksum": plugin.checksum,
        "checksum_algorithm": plugin.checksum_algorithm,
        "config": sanitize_config_value(&plugin.config),
        "config_schema": plugin.manifest.get("config_schema").cloned().unwrap_or_else(|| json!({})),
        "tools": manifest_tools,
        "row_version": plugin.row_version,
        "last_error": plugin.last_error,
        "installed_at": plugin.installed_at.map(|t| t.to_rfc3339()),
        "created_at": plugin.created_at.to_rfc3339(),
        "updated_at": plugin.updated_at.to_rfc3339(),
    })
}
