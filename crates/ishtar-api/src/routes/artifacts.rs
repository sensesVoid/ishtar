//! Artifact endpoints (COR-06): multipart upload, lists, metadata, version
//! append, download, and allowlisted preview.
//!
//! Downloads always leave as `application/octet-stream` attachments with
//! `X-Content-Type-Options: nosniff`. Previews are inline, but only for the
//! allowlist in `ishtar_artifacts::is_preview_allowed` (no HTML/scripts).

use std::convert::Infallible;

use async_stream::stream;
use axum::Json;
use axum::body::{Body, Bytes};
use axum::extract::{Multipart, Path, Query, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Utc};
use ishtar_artifacts::{
    ArtifactSearchParams, ArtifactServiceError, OpenedArtifact, UploadInput, collect_report, run_gc,
};
use ishtar_core::ports::RepoError;
use serde::Deserialize;
use serde_json::json;
use tokio::io::AsyncReadExt;
use uuid::Uuid;

use crate::error::ApiError;
use crate::state::AppState;

#[derive(Debug, Deserialize)]
pub struct ListArtifactsParams {
    #[serde(default)]
    pub project_id: Option<Uuid>,
    /// Full-text terms over name + description.
    #[serde(default)]
    pub q: Option<String>,
    /// One tag (repeatable via comma-separated `tags` too).
    #[serde(default)]
    pub tag: Option<String>,
    #[serde(default)]
    pub tags: Option<String>,
    #[serde(default)]
    pub mime: Option<String>,
    /// Inclusive RFC 3339 `created_at` lower bound.
    #[serde(default)]
    pub from: Option<String>,
    /// Inclusive RFC 3339 `created_at` upper bound.
    #[serde(default)]
    pub to: Option<String>,
}

fn parse_search_params(params: &ListArtifactsParams) -> Result<ArtifactSearchParams, ApiError> {
    let mut tags: Vec<String> = Vec::new();
    for raw in params.tag.iter().chain(params.tags.iter()) {
        tags.extend(
            raw.split(',')
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .map(String::from),
        );
    }
    let parse_date = |value: &Option<String>| -> Result<Option<DateTime<Utc>>, ApiError> {
        match value {
            None => Ok(None),
            Some(text) => DateTime::parse_from_rfc3339(text)
                .map(|parsed| Some(parsed.with_timezone(&Utc)))
                .map_err(|_| ApiError::Validation(format!("invalid RFC 3339 timestamp: {text}"))),
        }
    };
    Ok(ArtifactSearchParams {
        query: params.q.clone().unwrap_or_default(),
        tags,
        mime: params.mime.clone(),
        project_id: params.project_id,
        from: parse_date(&params.from)?,
        to: parse_date(&params.to)?,
        limit: 100,
        offset: 0,
    })
}

fn has_search_filters(params: &ListArtifactsParams) -> bool {
    params.q.is_some()
        || params.tag.is_some()
        || params.tags.is_some()
        || params.mime.is_some()
        || params.from.is_some()
        || params.to.is_some()
}

/// `POST /api/v1/artifacts` — multipart upload; creates artifact + version.
pub async fn upload(
    State(state): State<AppState>,
    multipart: Multipart,
) -> Result<Response, ApiError> {
    let input = read_upload(multipart, state.artifacts().max_bytes()).await?;
    let artifact = state
        .artifacts()
        .upload(input)
        .await
        .map_err(map_service_error)?;
    Ok((StatusCode::CREATED, Json(artifact)).into_response())
}

/// `POST /api/v1/artifacts/{id}/versions` — append a new version.
pub async fn add_version(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    multipart: Multipart,
) -> Result<Response, ApiError> {
    let input = read_upload(multipart, state.artifacts().max_bytes()).await?;
    let artifact = state
        .artifacts()
        .add_version(id, input)
        .await
        .map_err(map_service_error)?;
    Ok((StatusCode::CREATED, Json(artifact)).into_response())
}

/// `GET /api/v1/artifacts?project_id=&q=&tag=&mime=&from=&to=` — list
/// artifacts; any search filter switches to the full-text search path.
pub async fn list(
    State(state): State<AppState>,
    Query(params): Query<ListArtifactsParams>,
) -> Result<Response, ApiError> {
    if has_search_filters(&params) {
        return search_with(state, &params).await;
    }
    let items = state
        .artifacts()
        .list(params.project_id)
        .await
        .map_err(map_service_error)?;
    Ok(Json(json!({ "items": items, "next_cursor": null })).into_response())
}

/// `GET /api/v1/artifacts/search?…` — full-text + faceted search.
pub async fn search(
    State(state): State<AppState>,
    Query(params): Query<ListArtifactsParams>,
) -> Result<Response, ApiError> {
    search_with(state, &params).await
}

async fn search_with(state: AppState, params: &ListArtifactsParams) -> Result<Response, ApiError> {
    let search_params = parse_search_params(params)?;
    let items = state
        .artifacts()
        .search(&search_params)
        .await
        .map_err(map_service_error)?;
    Ok(Json(json!({ "items": items, "next_cursor": null })).into_response())
}

/// `GET /api/v1/projects/{id}/artifacts` — list one project's artifacts.
pub async fn list_for_project(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<Response, ApiError> {
    let project = state.projects().get(id).await.map_err(map_repo_error)?;
    if project.is_none() {
        return Err(ApiError::NotFound);
    }
    let items = state
        .artifacts()
        .list(Some(id))
        .await
        .map_err(map_service_error)?;
    Ok(Json(json!({ "items": items, "next_cursor": null })).into_response())
}

/// `GET /api/v1/artifacts/{id}` — artifact metadata (current version).
pub async fn get(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<Response, ApiError> {
    let artifact = state.artifacts().get(id).await.map_err(map_service_error)?;
    Ok(Json(artifact).into_response())
}

/// `GET /api/v1/artifacts/{id}/versions` — version metadata, ascending.
pub async fn versions(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<Response, ApiError> {
    let items = state
        .artifacts()
        .versions(id)
        .await
        .map_err(map_service_error)?;
    Ok(Json(json!({ "items": items, "next_cursor": null })).into_response())
}

/// `GET /api/v1/artifacts/{id}/download` — current version as attachment.
pub async fn download(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<Response, ApiError> {
    let opened = state
        .artifacts()
        .open_download(id, None)
        .await
        .map_err(map_service_error)?;
    Ok(serve(opened, false))
}

/// `GET /api/v1/artifacts/{id}/versions/{version}/download`
pub async fn download_version(
    State(state): State<AppState>,
    Path((id, version)): Path<(Uuid, i32)>,
) -> Result<Response, ApiError> {
    let opened = state
        .artifacts()
        .open_download(id, Some(version))
        .await
        .map_err(map_service_error)?;
    Ok(serve(opened, false))
}

/// `GET /api/v1/artifacts/{id}/preview` — current version, allowlisted types.
pub async fn preview(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<Response, ApiError> {
    let opened = state
        .artifacts()
        .open_preview(id, None)
        .await
        .map_err(map_service_error)?;
    Ok(serve(opened, true))
}

/// `GET /api/v1/artifacts/{id}/versions/{version}/preview`
pub async fn preview_version(
    State(state): State<AppState>,
    Path((id, version)): Path<(Uuid, i32)>,
) -> Result<Response, ApiError> {
    let opened = state
        .artifacts()
        .open_preview(id, Some(version))
        .await
        .map_err(map_service_error)?;
    Ok(serve(opened, true))
}

/// `GET /api/v1/artifacts/{id}/preview-data` — structured capped preview
/// (Markdown/code/CSV/JSON/text/native/metadata) for the current version.
pub async fn preview_data(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<Response, ApiError> {
    let data = state
        .artifacts()
        .preview_data(id, None)
        .await
        .map_err(map_service_error)?;
    Ok(Json(data).into_response())
}

/// `GET /api/v1/artifacts/{id}/versions/{version}/preview-data`
pub async fn preview_data_version(
    State(state): State<AppState>,
    Path((id, version)): Path<(Uuid, i32)>,
) -> Result<Response, ApiError> {
    let data = state
        .artifacts()
        .preview_data(id, Some(version))
        .await
        .map_err(map_service_error)?;
    Ok(Json(data).into_response())
}

/// `POST /api/v1/artifacts/{id}/versions/{version}/restore` — restore an
/// old version as a new version (history is never mutated).
pub async fn restore_version(
    State(state): State<AppState>,
    Path((id, version)): Path<(Uuid, i32)>,
) -> Result<Response, ApiError> {
    let artifact = state
        .artifacts()
        .restore_version(id, version)
        .await
        .map_err(map_service_error)?;
    Ok((StatusCode::CREATED, Json(artifact)).into_response())
}

/// Presence-aware metadata patch body: absent leaves a field unchanged,
/// `description: null` clears it.
#[derive(Debug, Deserialize)]
pub struct UpdateArtifactRequest {
    #[serde(default)]
    pub description: Option<Option<String>>,
    #[serde(default)]
    pub tags: Option<Vec<String>>,
}

/// `PATCH /api/v1/artifacts/{id}` — update description and/or tags.
pub async fn update_metadata(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    Json(body): Json<UpdateArtifactRequest>,
) -> Result<Response, ApiError> {
    let artifact = state
        .artifacts()
        .update_metadata(id, body.description, body.tags)
        .await
        .map_err(map_service_error)?;
    Ok(Json(artifact).into_response())
}

/// `DELETE /api/v1/artifacts/{id}` — soft delete (hidden everywhere,
/// restorable, purged after the retention window when unlinked).
pub async fn delete(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<Response, ApiError> {
    let artifact = state
        .artifacts()
        .soft_delete(id)
        .await
        .map_err(map_service_error)?;
    Ok(Json(artifact).into_response())
}

/// `POST /api/v1/artifacts/{id}/restore` — clear `deleted_at`.
pub async fn restore(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<Response, ApiError> {
    let artifact = state
        .artifacts()
        .restore(id)
        .await
        .map_err(map_service_error)?;
    Ok(Json(artifact).into_response())
}

#[derive(Debug, Deserialize)]
pub struct TagRequest {
    pub tag: String,
}

/// `POST /api/v1/artifacts/{id}/tags` — add one tag.
pub async fn add_tag(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    Json(body): Json<TagRequest>,
) -> Result<Response, ApiError> {
    let artifact = state
        .artifacts()
        .add_tag(id, &body.tag)
        .await
        .map_err(map_service_error)?;
    Ok(Json(artifact).into_response())
}

/// `DELETE /api/v1/artifacts/{id}/tags/{tag}` — remove one tag.
pub async fn remove_tag(
    State(state): State<AppState>,
    Path((id, tag)): Path<(Uuid, String)>,
) -> Result<Response, ApiError> {
    let artifact = state
        .artifacts()
        .remove_tag(id, &tag)
        .await
        .map_err(map_service_error)?;
    Ok(Json(artifact).into_response())
}

#[derive(Debug, Deserialize)]
pub struct CreateLinkRequest {
    #[serde(default)]
    pub task_id: Option<Uuid>,
    #[serde(default)]
    pub execution_id: Option<Uuid>,
    #[serde(default)]
    pub message_id: Option<Uuid>,
    #[serde(default)]
    pub role: Option<String>,
}

/// `POST /api/v1/artifacts/{id}/links` — provenance link to a
/// task/execution/message (at least one target required).
pub async fn create_link(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    Json(body): Json<CreateLinkRequest>,
) -> Result<Response, ApiError> {
    let link = state
        .artifacts()
        .link_artifact(
            id,
            body.task_id,
            body.execution_id,
            body.message_id,
            body.role,
        )
        .await
        .map_err(map_service_error)?;
    Ok((StatusCode::CREATED, Json(link)).into_response())
}

/// `GET /api/v1/artifacts/{id}/links` — provenance with agent/run facts.
pub async fn links(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<Response, ApiError> {
    let items = state
        .artifacts()
        .provenance(id)
        .await
        .map_err(map_service_error)?;
    Ok(Json(json!({ "items": items, "next_cursor": null })).into_response())
}

/// `GET /api/v1/artifacts/gc/report` — dry-run GC reconciliation.
pub async fn gc_report(State(state): State<AppState>) -> Result<Response, ApiError> {
    let report = collect_report(state.artifacts().as_ref())
        .await
        .map_err(map_service_error)?;
    Ok(Json(report).into_response())
}

/// `POST /api/v1/artifacts/gc` — purge expired soft-deletes and remove
/// orphan blob files (referenced versions are never deleted).
pub async fn gc_run(State(state): State<AppState>) -> Result<Response, ApiError> {
    let report = run_gc(state.artifacts().as_ref())
        .await
        .map_err(map_service_error)?;
    Ok(Json(report).into_response())
}

/// Stream an opened blob with download (attachment, octet-stream) or preview
/// (inline, stored MIME) headers. Both carry `nosniff`.
fn serve(opened: OpenedArtifact, preview: bool) -> Response {
    let mime = if preview {
        opened.artifact.mime.clone()
    } else {
        // Downloads never honour the stored type: scripts and executables
        // cannot be sniffed into something dangerous by a browser.
        "application/octet-stream".to_owned()
    };
    let disposition = format!(
        "{}; filename=\"{}\"",
        if preview { "inline" } else { "attachment" },
        header_filename(&opened.artifact.name),
    );

    let mut file = opened.file;
    let body_stream = stream! {
        loop {
            let mut buffer = [0u8; 8192];
            match file.read(&mut buffer).await {
                Ok(0) => break,
                Ok(read) => {
                    yield Ok::<Bytes, Infallible>(Bytes::copy_from_slice(
                        &buffer[..read],
                    ));
                }
                Err(_) => break,
            }
        }
    };

    let mut response = Response::new(Body::from_stream(body_stream));
    let headers = response.headers_mut();
    if let Ok(value) = HeaderValue::from_str(&mime) {
        headers.insert(header::CONTENT_TYPE, value);
    }
    if let Ok(value) = HeaderValue::from_str(&disposition) {
        headers.insert(header::CONTENT_DISPOSITION, value);
    }
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::CONTENT_LENGTH,
        HeaderValue::from_str(&opened.version.size.to_string())
            .unwrap_or_else(|_| HeaderValue::from_static("0")),
    );
    response
}

/// Make a filename safe to embed in a quoted `Content-Disposition` value.
fn header_filename(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|ch| {
            if ch.is_ascii_graphic() && ch != '"' && ch != '\\' {
                ch
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.trim_matches('_').is_empty() {
        "file".to_owned()
    } else {
        cleaned
    }
}

/// Parsed multipart upload: one required `file` field plus optional
/// `project_id`, `name`, and `kind` text fields. The file is accumulated
/// chunk-by-chunk and rejected as soon as it exceeds `max_bytes`, so an
/// oversize body never reaches the blob store.
async fn read_upload(mut multipart: Multipart, max_bytes: u64) -> Result<UploadInput, ApiError> {
    let mut file: Option<(String, String, Vec<u8>)> = None;
    let mut project_id: Option<Uuid> = None;
    let mut name: Option<String> = None;
    let mut kind: Option<String> = None;
    let mut description: Option<String> = None;
    let mut tags: Vec<String> = Vec::new();

    while let Some(field) = multipart
        .next_field()
        .await
        .map_err(|error| ApiError::Validation(format!("invalid multipart body: {error}")))?
    {
        match field.name().unwrap_or_default() {
            "file" => {
                let filename = field.file_name().unwrap_or("unnamed").to_owned();
                let mime = field
                    .content_type()
                    .unwrap_or("application/octet-stream")
                    .to_owned();
                let mut owned = field;
                let mut data: Vec<u8> = Vec::new();
                while let Some(chunk) = owned
                    .chunk()
                    .await
                    .map_err(|error| ApiError::Validation(format!("invalid upload: {error}")))?
                {
                    if data.len() as u64 + chunk.len() as u64 > max_bytes {
                        return Err(ApiError::PayloadTooLarge(format!(
                            "file exceeds the {max_bytes}-byte limit"
                        )));
                    }
                    data.extend_from_slice(&chunk);
                }
                file = Some((filename, mime, data));
            }
            "project_id" => {
                let text = field
                    .text()
                    .await
                    .map_err(|error| ApiError::Validation(format!("invalid field: {error}")))?;
                let text = text.trim();
                if !text.is_empty() {
                    project_id = Some(Uuid::parse_str(text).map_err(|_| {
                        ApiError::Validation("project_id is not a UUID".to_owned())
                    })?);
                }
            }
            "name" => {
                name =
                    Some(field.text().await.map_err(|error| {
                        ApiError::Validation(format!("invalid field: {error}"))
                    })?);
            }
            "kind" => {
                kind =
                    Some(field.text().await.map_err(|error| {
                        ApiError::Validation(format!("invalid field: {error}"))
                    })?);
            }
            "description" => {
                description =
                    Some(field.text().await.map_err(|error| {
                        ApiError::Validation(format!("invalid field: {error}"))
                    })?);
            }
            "tags" | "tag" => {
                let text = field
                    .text()
                    .await
                    .map_err(|error| ApiError::Validation(format!("invalid field: {error}")))?;
                tags.extend(
                    text.split(',')
                        .map(str::trim)
                        .filter(|tag| !tag.is_empty())
                        .map(String::from),
                );
            }
            _ => {
                // Unknown fields are drained and ignored.
                let mut owned = field;
                while let Ok(Some(_)) = owned.chunk().await {}
            }
        }
    }

    let (filename, mime, data) =
        file.ok_or_else(|| ApiError::Validation("file field is required".to_owned()))?;
    Ok(UploadInput {
        project_id,
        name,
        kind,
        mime,
        filename,
        data,
        description,
        tags,
    })
}

/// Translate an artifact-service error into the API error envelope.
fn map_service_error(error: ArtifactServiceError) -> ApiError {
    match error {
        ArtifactServiceError::Validation(message) => ApiError::Validation(message),
        ArtifactServiceError::NotFound => ApiError::NotFound,
        ArtifactServiceError::Conflict(message) => ApiError::Conflict(message),
        ArtifactServiceError::TooLarge(limit) => {
            ApiError::PayloadTooLarge(format!("file exceeds the {limit}-byte limit"))
        }
        ArtifactServiceError::QuotaExceeded {
            limit_bytes,
            used_bytes,
            incoming_bytes,
        } => ApiError::Coded {
            status: 413,
            code: "quota_exceeded",
            message: format!(
                "project quota exceeded: used {used_bytes} bytes, incoming {incoming_bytes} bytes, limit {limit_bytes} bytes"
            ),
            details: json!({
                "limit_bytes": limit_bytes,
                "used_bytes": used_bytes,
                "incoming_bytes": incoming_bytes,
            }),
        },
        ArtifactServiceError::PreviewNotAllowed(mime) => ApiError::PreviewNotAllowed(mime),
        ArtifactServiceError::Database(message) => ApiError::Internal(anyhow::anyhow!(message)),
    }
}

/// Translate a repository error into the API error envelope.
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
