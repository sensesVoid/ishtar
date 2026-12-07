//! Memory read endpoints (MEM-03): fact list/get/search within one
//! scope, retrieval provenance activity, and the global skill catalog.
//! Writes/corrections are MEM-05 and deliberately absent here.
//!
//! Scope is always explicit (`?scope=global` or `?scope=project:<uuid>`):
//! the Mem_Gods database file *is* the fact scope (ADR-004), so there is
//! no implicit "current scope" to fall back to. `GET /memories` lists by
//! searching with an empty query (the sidecar ranks empty-query results
//! by id), filtered by `kind` when given; `cursor` is the last returned
//! item id and pages within the first 500 ranked rows of the scope.

use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::response::{IntoResponse, Response};
use ishtar_core::ports::{MemoryError, MemoryPort, MemoryRetrievalRepository, ScopeRef};
use serde::Deserialize;
use serde_json::json;
use uuid::Uuid;

use crate::error::ApiError;
use crate::state::AppState;

/// Cap on the ranked window `GET /memories` pages through (see module docs).
const LIST_WINDOW: u64 = 500;
/// Default page size for `GET /memories`.
const DEFAULT_LIST_LIMIT: u64 = 50;
/// Default result limit for `POST /memories/search`.
const DEFAULT_SEARCH_LIMIT: u64 = 20;

#[derive(Debug, Default, Deserialize)]
pub struct ListMemoriesParams {
    /// Required scope label: `global` or `project:<uuid>`.
    #[serde(default)]
    pub scope: Option<String>,
    /// Optional item kind filter (e.g. `fact`).
    #[serde(default)]
    pub kind: Option<String>,
    /// Resume after this item id (the previous page's last item).
    #[serde(default)]
    pub cursor: Option<String>,
    /// Page size (default 50, capped at 200).
    #[serde(default)]
    pub limit: Option<u64>,
}

#[derive(Debug, Deserialize)]
pub struct SearchMemoriesRequest {
    /// Scope label: `global` or `project:<uuid>`.
    pub scope: String,
    pub query: String,
    #[serde(default)]
    pub limit: Option<u64>,
}

#[derive(Debug, Default, Deserialize)]
pub struct ListRetrievalsParams {
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub task_id: Option<String>,
    #[serde(default)]
    pub limit: Option<u64>,
}

/// `GET /api/v1/memories?scope=…&kind=fact&cursor=&limit=`
pub async fn list(
    State(state): State<AppState>,
    Query(params): Query<ListMemoriesParams>,
) -> Result<Response, ApiError> {
    let scope = parse_scope(params.scope.as_deref())?;
    let memory = require_memory(&state)?;
    let limit = params.limit.unwrap_or(DEFAULT_LIST_LIMIT).clamp(1, 200);
    let cursor: Option<i64> = match params.cursor.as_deref() {
        None => None,
        Some(raw) => Some(
            raw.parse::<i64>()
                .map_err(|_| ApiError::Validation(format!("invalid cursor '{raw}'")))?,
        ),
    };

    let mut items = memory
        .search(scope, "", LIST_WINDOW)
        .await
        .map_err(map_memory_error)?;
    if let Some(kind) = params.kind.as_deref().filter(|kind| !kind.is_empty()) {
        items.retain(|item| item.kind == kind);
    }
    if let Some(cursor_id) = cursor {
        items.retain(|item| item.id > cursor_id);
    }
    let next_cursor = if items.len() > limit as usize {
        items
            .get(limit as usize - 1)
            .map(|item| item.id.to_string())
    } else {
        None
    };
    items.truncate(limit as usize);
    Ok(Json(json!({ "items": items, "next_cursor": next_cursor })).into_response())
}

/// `GET /api/v1/memories/{id}?scope=…` — one fact by its numeric
/// Mem_Gods id within the scope's database.
pub async fn get(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Query(params): Query<ListMemoriesParams>,
) -> Result<Response, ApiError> {
    let scope = parse_scope(params.scope.as_deref())?;
    let memory = require_memory(&state)?;
    let item = memory
        .get_fact(scope, id)
        .await
        .map_err(map_memory_error)?
        .ok_or(ApiError::NotFound)?;
    Ok(Json(item).into_response())
}

/// `POST /api/v1/memories/search` with `{scope, query, limit}`.
pub async fn search(
    State(state): State<AppState>,
    Json(request): Json<SearchMemoriesRequest>,
) -> Result<Response, ApiError> {
    let scope = parse_scope(Some(&request.scope))?;
    if request.query.trim().is_empty() {
        return Err(ApiError::Validation("query must not be blank".to_owned()));
    }
    let limit = request.limit.unwrap_or(DEFAULT_SEARCH_LIMIT).clamp(1, 100);
    let memory = require_memory(&state)?;
    let items = memory
        .search(scope, &request.query, limit)
        .await
        .map_err(map_memory_error)?;
    Ok(Json(json!({ "items": items })).into_response())
}

/// `GET /api/v1/memories/retrievals?session_id=&task_id=` — provenance
/// activity, newest first. Registered before `/memories/{id}` so the
/// static segment wins over the numeric id parameter.
pub async fn list_retrievals(
    State(state): State<AppState>,
    Query(params): Query<ListRetrievalsParams>,
) -> Result<Response, ApiError> {
    let session_id = parse_optional_uuid(params.session_id.as_deref(), "session_id")?;
    let task_id = parse_optional_uuid(params.task_id.as_deref(), "task_id")?;
    let repo = require_retrievals(&state)?;
    let limit = params.limit.unwrap_or(50).clamp(1, 200);
    let items = repo
        .list(session_id, task_id, limit)
        .await
        .map_err(map_repo_error)?;
    Ok(Json(json!({ "items": items, "next_cursor": null })).into_response())
}

/// `GET /api/v1/skills` — the global skill catalog (summaries, no bodies).
pub async fn list_skills(State(state): State<AppState>) -> Result<Response, ApiError> {
    let memory = require_memory(&state)?;
    let items = memory.list_skills().await.map_err(map_memory_error)?;
    Ok(Json(json!({ "items": items })).into_response())
}

/// `GET /api/v1/skills/{id}` — one skill definition (with body) from the
/// global database; 404 when the id is unknown there.
pub async fn get_skill(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> Result<Response, ApiError> {
    let memory = require_memory(&state)?;
    let skill = memory
        .get_skill(id)
        .await
        .map_err(map_memory_error)?
        .ok_or(ApiError::NotFound)?;
    Ok(Json(skill).into_response())
}

fn parse_scope(raw: Option<&str>) -> Result<ScopeRef, ApiError> {
    let raw = raw
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| {
            ApiError::Validation(
                "scope query parameter is required (global or project:<uuid>)".to_owned(),
            )
        })?;
    ScopeRef::parse_label(raw).ok_or_else(|| {
        ApiError::Validation(format!(
            "invalid scope '{raw}'; expected 'global' or 'project:<uuid>'"
        ))
    })
}

fn parse_optional_uuid(raw: Option<&str>, field: &str) -> Result<Option<Uuid>, ApiError> {
    match raw {
        None => Ok(None),
        Some(value) => Uuid::parse_str(value)
            .map(Some)
            .map_err(|_| ApiError::Validation(format!("invalid {field} '{value}'"))),
    }
}

fn require_memory(state: &AppState) -> Result<Arc<dyn MemoryPort>, ApiError> {
    state
        .memory()
        .ok_or_else(|| ApiError::Unavailable("memory is unavailable (not configured)".to_owned()))
}

fn require_retrievals(state: &AppState) -> Result<Arc<dyn MemoryRetrievalRepository>, ApiError> {
    state.memory_retrievals().ok_or_else(|| {
        ApiError::Unavailable("memory retrievals are unavailable (not configured)".to_owned())
    })
}

fn map_memory_error(error: MemoryError) -> ApiError {
    match error {
        MemoryError::NotFound(_) => ApiError::NotFound,
        MemoryError::InvalidParams(message) => ApiError::Validation(message),
        MemoryError::Unavailable(_) | MemoryError::Timeout { .. } => {
            ApiError::Unavailable(error.to_string())
        }
        MemoryError::SecretDetected(message) => {
            ApiError::Validation(format!("secret_detected: {message}"))
        }
        MemoryError::Protocol(_) | MemoryError::Storage(_) | MemoryError::Remote { .. } => {
            ApiError::BadGateway {
                message: error.to_string(),
                details: json!({ "code": error.code() }),
            }
        }
    }
}

fn map_repo_error(error: ishtar_core::ports::RepoError) -> ApiError {
    use ishtar_core::ports::RepoError;
    match error {
        RepoError::Validation(message) => ApiError::Validation(message),
        RepoError::NotFound => ApiError::NotFound,
        RepoError::Conflict(message) => ApiError::Conflict(message),
        RepoError::Database(message) => ApiError::Internal(anyhow::anyhow!(message)),
    }
}
