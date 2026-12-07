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
use ishtar_artifacts::{ArtifactServiceError, OpenedArtifact, UploadInput};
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

/// `GET /api/v1/artifacts?project_id=` — list artifacts.
pub async fn list(
    State(state): State<AppState>,
    Query(params): Query<ListArtifactsParams>,
) -> Result<Response, ApiError> {
    let items = state
        .artifacts()
        .list(params.project_id)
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
        RepoError::Database(message) => ApiError::Internal(anyhow::anyhow!(message)),
    }
}
