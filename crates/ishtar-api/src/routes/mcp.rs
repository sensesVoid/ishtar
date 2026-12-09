//! External MCP server management endpoints (EXT-03).
//!
//! Thin HTTP surface over [`ishtar_mcp::McpManager`]: every handler
//! returns the secret-scrubbed public view of a server — stored
//! config is rendered through `public_config`, so `secret_ref`
//! *values* (reference names) never serialize; clients see
//! `has_secret_ref: true` instead. Assignment (`POST .../assign`)
//! is an explicit operator action over the existing
//! `ToolRepository::assign` port: it creates an assignment row and
//! nothing else — no permission grant, no policy change.

use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use ishtar_core::ports::{McpServer, McpTransport, RepoError, ToolRepository};
use ishtar_core::services::sanitize_config_value;
use ishtar_mcp::tools::GateError;
use ishtar_mcp::{McpManager, McpServerPatch, public_config};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::error::ApiError;
use crate::state::AppState;

/// `POST /api/v1/mcp/servers` body.
#[derive(Debug, Deserialize)]
pub struct CreateMcpServerRequest {
    pub name: String,
    pub transport: String,
    pub config: Value,
}

/// `PUT/PATCH /api/v1/mcp/servers/{id}` body (`expected_version`
/// optional; present-and-stale is `409 version_conflict`).
#[derive(Debug, Default, Deserialize)]
pub struct UpdateMcpServerRequest {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub transport: Option<String>,
    #[serde(default)]
    pub config: Option<Value>,
    #[serde(default)]
    pub expected_version: Option<i32>,
}

/// `POST /api/v1/mcp/servers/test` (and `/api/v1/mcp/test`) body:
/// ephemeral probe of an unsaved config.
#[derive(Debug, Deserialize)]
pub struct TestMcpConfigRequest {
    #[serde(default)]
    pub name: Option<String>,
    pub transport: String,
    pub config: Value,
}

/// `POST /api/v1/mcp/servers/{id}/assign` body.
#[derive(Debug, Deserialize)]
pub struct AssignMcpToolRequest {
    pub agent_id: Uuid,
    pub tool_key: String,
}

pub async fn list_servers(State(state): State<AppState>) -> Result<Response, ApiError> {
    let manager = require_manager(&state)?;
    let servers = manager.list().await.map_err(map_gate_error)?;
    let items: Vec<Value> = servers.iter().map(server_json).collect();
    Ok(Json(json!({ "items": items })).into_response())
}

pub async fn create_server(
    State(state): State<AppState>,
    Json(request): Json<CreateMcpServerRequest>,
) -> Result<Response, ApiError> {
    let manager = require_manager(&state)?;
    let transport = parse_transport(&request.transport)?;
    let server = manager
        .create(&request.name, transport, request.config)
        .await
        .map_err(map_gate_error)?;
    Ok((StatusCode::CREATED, Json(server_json(&server))).into_response())
}

pub async fn get_server(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<Response, ApiError> {
    let manager = require_manager(&state)?;
    let server = manager.get(id).await.map_err(map_gate_error)?;
    Ok(Json(server_json(&server)).into_response())
}

pub async fn update_server(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    Json(request): Json<UpdateMcpServerRequest>,
) -> Result<Response, ApiError> {
    update_inner(state, id, request, false).await
}

pub async fn patch_server(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    Json(request): Json<UpdateMcpServerRequest>,
) -> Result<Response, ApiError> {
    update_inner(state, id, request, true).await
}

async fn update_inner(
    state: AppState,
    id: Uuid,
    request: UpdateMcpServerRequest,
    partial: bool,
) -> Result<Response, ApiError> {
    if !partial
        && (request.name.is_none() || request.transport.is_none() || request.config.is_none())
    {
        return Err(ApiError::coded(
            422,
            "validation_error",
            "PUT requires name, transport, and config",
            json!({ "field": "name|transport|config" }),
        ));
    }
    let manager = require_manager(&state)?;
    let transport = match &request.transport {
        Some(raw) => Some(parse_transport(raw)?),
        None => None,
    };
    let server = manager
        .update(
            id,
            McpServerPatch {
                name: request.name,
                transport,
                config: request.config,
                expected_version: request.expected_version,
            },
        )
        .await
        .map_err(map_gate_error)?;
    Ok(Json(server_json(&server)).into_response())
}

pub async fn delete_server(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<Response, ApiError> {
    let manager = require_manager(&state)?;
    manager.remove(id).await.map_err(map_gate_error)?;
    Ok(Json(json!({ "id": id, "deleted": true })).into_response())
}

pub async fn test_server(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<Response, ApiError> {
    let manager = require_manager(&state)?;
    let result = manager.test(id).await.map_err(map_gate_error)?;
    Ok(Json(test_result_json(&result)).into_response())
}

pub async fn test_config(
    State(state): State<AppState>,
    Json(request): Json<TestMcpConfigRequest>,
) -> Result<Response, ApiError> {
    let manager = require_manager(&state)?;
    let transport = parse_transport(&request.transport)?;
    let result = manager
        .test_config(request.name.as_deref(), transport, request.config)
        .await
        .map_err(map_gate_error)?;
    Ok(Json(test_result_json(&result)).into_response())
}

pub async fn connect_server(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<Response, ApiError> {
    let manager = require_manager(&state)?;
    let server = manager.connect(id).await.map_err(map_gate_error)?;
    Ok(Json(server_json(&server)).into_response())
}

pub async fn disconnect_server(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<Response, ApiError> {
    let manager = require_manager(&state)?;
    let server = manager.disconnect(id).await.map_err(map_gate_error)?;
    Ok(Json(server_json(&server)).into_response())
}

pub async fn enable_server(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<Response, ApiError> {
    let manager = require_manager(&state)?;
    let server = manager.enable(id).await.map_err(map_gate_error)?;
    Ok(Json(server_json(&server)).into_response())
}

pub async fn disable_server(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<Response, ApiError> {
    let manager = require_manager(&state)?;
    let server = manager.disable(id).await.map_err(map_gate_error)?;
    Ok(Json(server_json(&server)).into_response())
}

pub async fn discover_server(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<Response, ApiError> {
    let manager = require_manager(&state)?;
    let server = manager.discover(id).await.map_err(map_gate_error)?;
    Ok(Json(server_json(&server)).into_response())
}

pub async fn get_capabilities(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<Response, ApiError> {
    let manager = require_manager(&state)?;
    let server = manager.get(id).await.map_err(map_gate_error)?;
    Ok(Json(json!({
        "server_id": server.id,
        "capabilities": sanitize_config_value(&server.capabilities),
    }))
    .into_response())
}

/// `POST /api/v1/mcp/servers/{id}/assign {agent_id, tool_key}` —
/// explicit assignment shortcut. Uses the existing
/// `ToolRepository::assign` (which checks the agent exists); it
/// cannot grant permissions or alter security policy, and the
/// tool must be a generated tool of *this* server.
pub async fn assign_tool(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    Json(request): Json<AssignMcpToolRequest>,
) -> Result<Response, ApiError> {
    let manager = require_manager(&state)?;
    let server = manager.get(id).await.map_err(map_gate_error)?;
    let repo = require_tool_repo(&state)?;

    let tool_key = request.tool_key.trim();
    if tool_key.is_empty() {
        return Err(ApiError::coded(
            422,
            "validation_error",
            "tool_key must not be blank",
            json!({ "field": "tool_key" }),
        ));
    }
    let record = repo
        .find_by_key(tool_key)
        .await
        .map_err(map_repo_error)?
        .ok_or_else(|| {
            ApiError::coded(404, "tool_not_found", "tool is not registered", json!({}))
        })?;
    let slug = ishtar_mcp::discovery::slugify(&server.name, 48);
    let expected_prefix = format!("mcp.{slug}.");
    if record.handler != "mcp" || !record.descriptor.key.starts_with(&expected_prefix) {
        return Err(ApiError::coded(
            422,
            "invalid_tool",
            "tool_key is not a generated tool of this server",
            json!({ "tool_key": tool_key }),
        ));
    }
    let assignment = repo
        .assign(request.agent_id, record.id, json!({}), true)
        .await
        .map_err(map_repo_error)?;
    Ok(Json(json!({
        "agent_id": assignment.agent_id,
        "tool_id": assignment.tool_id,
        "tool_key": assignment.tool_key,
        "enabled": assignment.enabled,
    }))
    .into_response())
}

fn require_manager(state: &AppState) -> Result<Arc<McpManager>, ApiError> {
    state.mcp_manager().ok_or_else(|| {
        ApiError::coded(
            503,
            "mcp_unavailable",
            "external MCP management is unavailable (not configured)",
            json!({}),
        )
    })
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

fn parse_transport(raw: &str) -> Result<McpTransport, ApiError> {
    McpTransport::parse(raw).ok_or_else(|| {
        ApiError::coded(
            422,
            "invalid_config",
            "transport must be 'stdio' or 'http'",
            json!({ "field": "transport" }),
        )
    })
}

fn map_gate_error(error: GateError) -> ApiError {
    match error.code.as_str() {
        "not_found" | "tool_not_found" => ApiError::NotFound,
        "invalid_config" => ApiError::coded(422, "invalid_config", error.message, json!({})),
        "validation_error" => ApiError::coded(422, "validation_error", error.message, json!({})),
        "ssrf_blocked" => ApiError::coded(422, "ssrf_blocked", error.message, json!({})),
        "web_fetch_dns_failed" => ApiError::coded(422, "ssrf_blocked", error.message, json!({})),
        "conflict" => ApiError::Conflict(error.message),
        "version_conflict" => ApiError::coded(409, "version_conflict", error.message, json!({})),
        "invalid_transition" => {
            ApiError::coded(409, "invalid_transition", error.message, json!({}))
        }
        "tool_disabled" => ApiError::coded(409, "tool_disabled", error.message, json!({})),
        "needs_auth" => ApiError::coded(409, "needs_auth", error.message, json!({})),
        "tool_unavailable" => ApiError::coded(503, "tool_unavailable", error.message, json!({})),
        _ => ApiError::Internal(anyhow::anyhow!("MCP operation failed: {}", error.code)),
    }
}

fn map_repo_error(error: RepoError) -> ApiError {
    match error {
        RepoError::NotFound => ApiError::NotFound,
        RepoError::Validation(message) => {
            ApiError::coded(422, "validation_error", message, json!({}))
        }
        RepoError::Conflict(message) => ApiError::Conflict(message),
        RepoError::VersionConflict { expected, current } => ApiError::coded(
            409,
            "version_conflict",
            format!("version conflict: expected {expected}, current version is {current}"),
            json!({ "expected_version": expected, "current_version": current }),
        ),
        RepoError::Database(message) => ApiError::Internal(anyhow::anyhow!(message)),
    }
}

fn server_json(server: &McpServer) -> Value {
    json!({
        "id": server.id,
        "name": server.name,
        "transport": server.transport.as_str(),
        "config": public_config(&server.config),
        "status": server.status.as_str(),
        "capabilities": sanitize_config_value(&server.capabilities),
        "last_error": server.last_error,
        "version": server.version,
        "created_at": server.created_at.to_rfc3339(),
        "updated_at": server.updated_at.to_rfc3339(),
    })
}

fn test_result_json(result: &ishtar_mcp::McpTestResult) -> Value {
    json!({
        "ok": result.ok,
        "error_code": result.error_code,
        "error": result.error,
        "tool_count": result.tool_count,
        "tools": result.tools,
    })
}
