//! Memory endpoints: fact list/get/search within one scope,
//! retrieval provenance activity, and the global skill catalog
//! (MEM-03 reads), plus the audited write endpoints (MEM-05:
//! `remember`/`correct`/`{id}/archive`/`{id}/reverse` behind the
//! `MemoryAdminService`).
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
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use ishtar_core::ports::{MemoryError, MemoryPort, MemoryRetrievalRepository, RepoError, ScopeRef};
use ishtar_core::services::{
    ArchiveMemoryRequest, CorrectMemoryRequest, MemoryAdminError, MemoryAdminService,
    RememberMemoryRequest, ReverseMemoryRequest,
};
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

#[derive(Debug, Default, Deserialize)]
pub struct ListSkillsParams {
    /// Explicit `false` excludes retired skills server-side. Absent or
    /// `true` keeps the MEM-03 back-compatible shape: every skill with
    /// its `retired` flag, and consumers filter (the MEM-04 catalog
    /// shows/hides retired rows itself).
    #[serde(default)]
    pub include_retired: Option<bool>,
}

/// `GET /api/v1/skills?include_retired=` — the global skill catalog
/// (summaries, no bodies).
pub async fn list_skills(
    State(state): State<AppState>,
    Query(params): Query<ListSkillsParams>,
) -> Result<Response, ApiError> {
    let memory = require_memory(&state)?;
    let mut items = memory.list_skills().await.map_err(map_memory_error)?;
    if params.include_retired == Some(false) {
        items.retain(|skill| !skill.retired);
    }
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

// ---------------------------------------------------------------------------
// MEM-05 writes. All require the `Idempotency-Key` header (the MEM-04
// web client sends it, for `correct` also mirrored in the body — the
// header is authoritative here) and run behind the bearer-token
// middleware, so only the authenticated local user can write.
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct RememberMemoryRequestBody {
    /// Scope label: `global` or `project:<uuid>`.
    pub scope: String,
    pub statement: String,
    #[serde(default)]
    pub kind: Option<String>,
    pub reason: String,
    #[serde(default)]
    pub actor: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct CorrectMemoryRequestBody {
    /// Scope label: `global` or `project:<uuid>`.
    pub scope: String,
    pub old_id: i64,
    /// Replacement statement (MEM-04 sends `statement`).
    pub statement: String,
    pub reason: String,
    #[serde(default)]
    pub actor: Option<String>,
    // `idempotency_key` may be mirrored in the body by MEM-04; the
    // `Idempotency-Key` header is authoritative and required.
}

#[derive(Debug, Default, Deserialize)]
pub struct RetireMemoryRequestBody {
    /// Scope label; may also come from `?scope=` (MEM-04 sends both;
    /// when both are present they must agree).
    #[serde(default)]
    pub scope: Option<String>,
    #[serde(default)]
    pub actor: Option<String>,
    /// Optional reason (`archive` per MEM-04; accepted for `reverse`
    /// too). Absent/blank stores an explicit generated reason.
    #[serde(default)]
    pub reason: Option<String>,
}

/// `POST /api/v1/memories/remember` — remember one fact (201 with
/// `{item, created}`; a replay returns the stored response).
pub async fn remember(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<RememberMemoryRequestBody>,
) -> Result<Response, ApiError> {
    let service = require_memory_admin(&state)?;
    let idempotency_key = require_idempotency_key(&headers)?;
    let scope = parse_scope(Some(&request.scope))?;
    let outcome = service
        .remember(RememberMemoryRequest {
            scope,
            statement: request.statement,
            kind: request.kind,
            reason: request.reason,
            actor: request.actor,
            idempotency_key,
        })
        .await
        .map_err(map_admin_error)?;
    Ok((
        StatusCode::CREATED,
        Json(json!({ "item": outcome.item, "created": outcome.created })),
    )
        .into_response())
}

/// `POST /api/v1/memories/correct` — retire the old belief and create
/// the new one (201 with `{item, outcome}`).
pub async fn correct(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<CorrectMemoryRequestBody>,
) -> Result<Response, ApiError> {
    let service = require_memory_admin(&state)?;
    let idempotency_key = require_idempotency_key(&headers)?;
    let scope = parse_scope(Some(&request.scope))?;
    let outcome = service
        .correct(CorrectMemoryRequest {
            scope,
            old_id: request.old_id,
            statement: request.statement,
            reason: request.reason,
            actor: request.actor,
            idempotency_key,
        })
        .await
        .map_err(map_admin_error)?;
    Ok((
        StatusCode::CREATED,
        Json(json!({ "item": outcome.item, "outcome": outcome.outcome })),
    )
        .into_response())
}

/// `POST /api/v1/memories/{id}/archive?scope=…` — archive one fact
/// (200 `{ok:true}`; MEM-04 ignores the body via `apiFetchEmpty`).
pub async fn archive(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Query(params): Query<ListMemoriesParams>,
    headers: HeaderMap,
    Json(request): Json<RetireMemoryRequestBody>,
) -> Result<Response, ApiError> {
    let service = require_memory_admin(&state)?;
    let idempotency_key = require_idempotency_key(&headers)?;
    let scope = effective_scope(params.scope.as_deref(), request.scope.as_deref())?;
    service
        .archive(ArchiveMemoryRequest {
            scope,
            fact_id: id,
            reason: request.reason,
            actor: request.actor,
            idempotency_key,
        })
        .await
        .map_err(map_admin_error)?;
    Ok(Json(json!({ "ok": true })).into_response())
}

/// `POST /api/v1/memories/{id}/reverse?scope=…` — reverse a
/// retirement (200 `{ok:true}`).
pub async fn reverse(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Query(params): Query<ListMemoriesParams>,
    headers: HeaderMap,
    Json(request): Json<RetireMemoryRequestBody>,
) -> Result<Response, ApiError> {
    let service = require_memory_admin(&state)?;
    let idempotency_key = require_idempotency_key(&headers)?;
    let scope = effective_scope(params.scope.as_deref(), request.scope.as_deref())?;
    service
        .reverse(ReverseMemoryRequest {
            scope,
            fact_id: id,
            reason: request.reason,
            actor: request.actor,
            idempotency_key,
        })
        .await
        .map_err(map_admin_error)?;
    Ok(Json(json!({ "ok": true })).into_response())
}

fn require_idempotency_key(headers: &HeaderMap) -> Result<String, ApiError> {
    let key = headers
        .get("idempotency-key")
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| ApiError::Validation("Idempotency-Key header is required".to_owned()))?;
    Ok(key.to_owned())
}

/// Scope for archive/reverse: body wins, query is the fallback
/// (MEM-04 sends both); disagreement is a validation error.
fn effective_scope(query: Option<&str>, body: Option<&str>) -> Result<ScopeRef, ApiError> {
    let query = query.filter(|value| !value.trim().is_empty());
    let body = body.filter(|value| !value.trim().is_empty());
    if let (Some(query_scope), Some(body_scope)) = (query, body)
        && query_scope != body_scope
    {
        return Err(ApiError::Validation(
            "scope query parameter and body scope disagree".to_owned(),
        ));
    }
    parse_scope(body.or(query))
}

fn require_memory_admin(state: &AppState) -> Result<Arc<MemoryAdminService>, ApiError> {
    state.memory_admin().ok_or_else(|| {
        ApiError::Unavailable("memory writes are unavailable (not configured)".to_owned())
    })
}

fn map_admin_error(error: MemoryAdminError) -> ApiError {
    match error {
        MemoryAdminError::Validation(message) => ApiError::Validation(message),
        MemoryAdminError::SecretDetected(class) => ApiError::coded(
            422,
            "secret_detected",
            format!("secret_detected: {class}"),
            json!({ "pattern_class": class }),
        ),
        MemoryAdminError::ScopeNotWritable(message) => {
            ApiError::coded(422, "scope_not_writable", message, json!({}))
        }
        MemoryAdminError::FactRetired(message) => {
            ApiError::coded(422, "memory_fact_retired", message, json!({}))
        }
        MemoryAdminError::FactNotRetired(message) => {
            ApiError::coded(422, "memory_fact_not_retired", message, json!({}))
        }
        MemoryAdminError::NotFound(message) => {
            ApiError::coded(404, "memory_not_found", message, json!({}))
        }
        MemoryAdminError::IdempotencyConflict => ApiError::coded(
            409,
            "idempotency_conflict",
            "Idempotency-Key was already used with a different request",
            json!({}),
        ),
        MemoryAdminError::AgentActorRejected => ApiError::coded(
            403,
            "agent_write_not_allowed",
            "agents cannot write memory in Phase 3",
            json!({}),
        ),
        MemoryAdminError::MemoryWriteFailed(message) => ApiError::coded(
            502,
            "memory_write_failed",
            "memory write failed",
            json!({ "cause": message }),
        ),
        MemoryAdminError::Repo(error) => map_repo_error(error),
    }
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

fn map_repo_error(error: RepoError) -> ApiError {
    match error {
        RepoError::Validation(message) => ApiError::Validation(message),
        RepoError::NotFound => ApiError::NotFound,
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
