//! Artifact metadata service (COR-06).
//!
//! Uploads stream through the [`BlobStore`] port into generated paths and
//! are then recorded — artifact + first version, or artifact + new version —
//! in a single repository transaction that also appends the domain event
//! (the repository publishes it after commit). If the transaction fails,
//! the freshly written blob is removed so no orphan bytes are left behind.

use std::io::Cursor;
use std::sync::Arc;

use ishtar_core::ports::{
    ArtifactCreator, ArtifactRepository, BlobError, BlobStore, CreatedArtifact, MAX_BLOB_BYTES,
    ProjectRepository, PutBlobRequest, RepoError,
};
use ishtar_domain::artifact::{Artifact, ArtifactVersion, NewArtifact, NewArtifactVersion};
use uuid::Uuid;

use crate::blob_store::basename;

/// Input to store a new artifact (or a new version of one).
#[derive(Clone, Debug)]
pub struct UploadInput {
    /// Owning project; `None` files the artifact as unfiled (new uploads).
    pub project_id: Option<Uuid>,
    /// Display name override; derived from the filename when absent/blank.
    pub name: Option<String>,
    /// Kind override; derived from the MIME type when absent/blank.
    pub kind: Option<String>,
    pub mime: String,
    pub filename: String,
    pub data: Vec<u8>,
}

/// Errors returned by [`ArtifactService`].
#[derive(Debug, thiserror::Error)]
pub enum ArtifactServiceError {
    #[error("invalid input: {0}")]
    Validation(String),
    #[error("not found")]
    NotFound,
    #[error("conflict: {0}")]
    Conflict(String),
    #[error("payload too large: exceeds the {0}-byte limit")]
    TooLarge(u64),
    #[error("preview is not allowed for content type: {0}")]
    PreviewNotAllowed(String),
    #[error("database error: {0}")]
    Database(String),
}

impl From<RepoError> for ArtifactServiceError {
    fn from(error: RepoError) -> Self {
        match error {
            RepoError::Validation(message) => ArtifactServiceError::Validation(message),
            RepoError::NotFound => ArtifactServiceError::NotFound,
            RepoError::Conflict(message) => ArtifactServiceError::Conflict(message),
            RepoError::Database(message) => ArtifactServiceError::Database(message),
        }
    }
}

impl From<BlobError> for ArtifactServiceError {
    fn from(error: BlobError) -> Self {
        match error {
            BlobError::TooLarge { limit } => ArtifactServiceError::TooLarge(limit),
            BlobError::HashMismatch { expected, actual } => ArtifactServiceError::Validation(
                format!("sha256 mismatch: expected {expected}, got {actual}"),
            ),
            BlobError::NotFound(path) => {
                ArtifactServiceError::Database(format!("stored blob is missing: {path}"))
            }
            BlobError::InvalidPath(message) | BlobError::Io(message) => {
                ArtifactServiceError::Database(message)
            }
        }
    }
}

/// An opened artifact version, ready to stream to a client.
pub struct OpenedArtifact {
    pub artifact: Artifact,
    pub version: ArtifactVersion,
    pub file: tokio::fs::File,
}

/// Artifact upload / version / read use cases over the repository and blob
/// ports.
pub struct ArtifactService {
    artifacts: Arc<dyn ArtifactRepository>,
    blobs: Arc<dyn BlobStore>,
    projects: Arc<dyn ProjectRepository>,
    max_bytes: u64,
}

impl ArtifactService {
    pub fn new(
        artifacts: Arc<dyn ArtifactRepository>,
        blobs: Arc<dyn BlobStore>,
        projects: Arc<dyn ProjectRepository>,
    ) -> Self {
        Self {
            artifacts,
            blobs,
            projects,
            max_bytes: MAX_BLOB_BYTES,
        }
    }

    /// Override the upload ceiling (production default: 100 MB). Used by
    /// tests to exercise the 413 path without moving 100 MB around.
    pub fn with_max_bytes(mut self, max_bytes: u64) -> Self {
        self.max_bytes = max_bytes;
        self
    }

    pub fn max_bytes(&self) -> u64 {
        self.max_bytes
    }

    /// Store `input` as a new artifact with version 1.
    pub async fn upload(&self, input: UploadInput) -> Result<Artifact, ArtifactServiceError> {
        if let Some(project_id) = input.project_id
            && self.projects.get(project_id).await?.is_none()
        {
            return Err(ArtifactServiceError::NotFound);
        }
        check_size(input.data.len(), self.max_bytes)?;

        let artifact_id = Uuid::now_v7();
        let name = display_name(input.name.as_deref(), &input.filename);
        let mime = normalize_mime(&input.mime);
        let kind = derive_kind(input.kind.as_deref(), &mime);

        let blob = self
            .blobs
            .put(PutBlobRequest {
                project_id: input.project_id,
                artifact_id,
                version: 1,
                filename: input.filename.clone(),
                expected_sha256: None,
                max_bytes: self.max_bytes,
                reader: Box::new(Cursor::new(input.data.clone())),
            })
            .await?;

        let new = NewArtifact {
            id: artifact_id,
            project_id: input.project_id,
            name,
            kind,
            mime,
            size: i64::try_from(blob.size).unwrap_or(i64::MAX),
            sha256: blob.sha256.clone(),
        };
        let version = NewArtifactVersion {
            id: Uuid::now_v7(),
            artifact_id,
            version: 1,
            sha256: blob.sha256,
            storage_path: blob.storage_path.clone(),
            size: new.size,
        };
        match self.artifacts.create(new, version).await {
            Ok(artifact) => Ok(artifact),
            Err(error) => {
                let _ = self.blobs.delete(&blob.storage_path).await;
                Err(error.into())
            }
        }
    }

    /// Store `input` as the next version of an existing artifact. Version 1
    /// and earlier stay readable; the artifact's current-version metadata
    /// (`mime`, `size`, `sha256`) moves to the new version.
    pub async fn add_version(
        &self,
        artifact_id: Uuid,
        input: UploadInput,
    ) -> Result<Artifact, ArtifactServiceError> {
        let existing = self
            .artifacts
            .get(artifact_id)
            .await?
            .ok_or(ArtifactServiceError::NotFound)?;
        check_size(input.data.len(), self.max_bytes)?;

        let next = existing.current_version + 1;
        let mime = normalize_mime(&input.mime);
        let blob = self
            .blobs
            .put(PutBlobRequest {
                project_id: existing.project_id,
                artifact_id,
                version: next,
                filename: input.filename.clone(),
                expected_sha256: None,
                max_bytes: self.max_bytes,
                reader: Box::new(Cursor::new(input.data.clone())),
            })
            .await?;

        let version = NewArtifactVersion {
            id: Uuid::now_v7(),
            artifact_id,
            version: next,
            sha256: blob.sha256,
            storage_path: blob.storage_path.clone(),
            size: i64::try_from(blob.size).unwrap_or(i64::MAX),
        };
        match self
            .artifacts
            .add_version(artifact_id, &mime, version)
            .await
        {
            Ok(artifact) => Ok(artifact),
            Err(error) => {
                let _ = self.blobs.delete(&blob.storage_path).await;
                Err(error.into())
            }
        }
    }

    /// Fetch one artifact or [`ArtifactServiceError::NotFound`].
    pub async fn get(&self, id: Uuid) -> Result<Artifact, ArtifactServiceError> {
        self.artifacts
            .get(id)
            .await?
            .ok_or(ArtifactServiceError::NotFound)
    }

    /// List artifacts (`None` = every project plus unfiled).
    pub async fn list(
        &self,
        project_id: Option<Uuid>,
    ) -> Result<Vec<Artifact>, ArtifactServiceError> {
        Ok(self.artifacts.list(project_id).await?)
    }

    /// List one artifact's versions in ascending order.
    pub async fn versions(
        &self,
        artifact_id: Uuid,
    ) -> Result<Vec<ArtifactVersion>, ArtifactServiceError> {
        let _ = self.get(artifact_id).await?;
        Ok(self.artifacts.list_versions(artifact_id).await?)
    }

    /// Open the current version (or a specific one) for download.
    pub async fn open_download(
        &self,
        artifact_id: Uuid,
        version: Option<i32>,
    ) -> Result<OpenedArtifact, ArtifactServiceError> {
        self.open(artifact_id, version, false).await
    }

    /// Open the current version (or a specific one) for inline preview.
    /// Rejects anything outside the preview allowlist.
    pub async fn open_preview(
        &self,
        artifact_id: Uuid,
        version: Option<i32>,
    ) -> Result<OpenedArtifact, ArtifactServiceError> {
        self.open(artifact_id, version, true).await
    }

    async fn open(
        &self,
        artifact_id: Uuid,
        version: Option<i32>,
        preview: bool,
    ) -> Result<OpenedArtifact, ArtifactServiceError> {
        let artifact = self.get(artifact_id).await?;
        let wanted = version.unwrap_or(artifact.current_version);
        let version = self
            .artifacts
            .get_version(artifact_id, wanted)
            .await?
            .ok_or(ArtifactServiceError::NotFound)?;
        if preview && !is_preview_allowed(&artifact.mime) {
            return Err(ArtifactServiceError::PreviewNotAllowed(
                artifact.mime.clone(),
            ));
        }
        let file = self.blobs.open(&version.storage_path).await?;
        Ok(OpenedArtifact {
            artifact,
            version,
            file,
        })
    }
}

/// GUI-04: `ArtifactService` behind the core `ArtifactCreator` port —
/// `ExportTable` creates draft CSV artifacts through the normal
/// upload path (blob first, artifact+version+`artifact.created` in
/// one repository transaction, published after commit).
#[async_trait::async_trait]
impl ArtifactCreator for ArtifactService {
    async fn create_csv_artifact(
        &self,
        project_id: Option<Uuid>,
        filename: &str,
        data: Vec<u8>,
    ) -> Result<CreatedArtifact, RepoError> {
        let artifact = self
            .upload(UploadInput {
                project_id,
                name: None,
                kind: Some("csv".to_owned()),
                mime: "text/csv".to_owned(),
                filename: filename.to_owned(),
                data,
            })
            .await
            .map_err(map_service_error)?;
        Ok(CreatedArtifact { artifact })
    }

    async fn list_artifacts(&self, project_id: Option<Uuid>) -> Result<Vec<Artifact>, RepoError> {
        self.list(project_id).await.map_err(map_service_error)
    }

    async fn create_artifact(
        &self,
        project_id: Option<Uuid>,
        filename: &str,
        mime: &str,
        kind: Option<&str>,
        data: Vec<u8>,
    ) -> Result<CreatedArtifact, RepoError> {
        let artifact = self
            .upload(UploadInput {
                project_id,
                name: None,
                kind: kind.map(ToOwned::to_owned),
                mime: mime.to_owned(),
                filename: filename.to_owned(),
                data,
            })
            .await
            .map_err(map_service_error)?;
        Ok(CreatedArtifact { artifact })
    }
}

fn map_service_error(error: ArtifactServiceError) -> RepoError {
    match error {
        ArtifactServiceError::Validation(message) => RepoError::Validation(message),
        ArtifactServiceError::NotFound => RepoError::NotFound,
        ArtifactServiceError::Conflict(message) => RepoError::Conflict(message),
        ArtifactServiceError::TooLarge(limit) => {
            RepoError::Validation(format!("artifact exceeds the {limit}-byte limit"))
        }
        ArtifactServiceError::PreviewNotAllowed(mime) => {
            RepoError::Validation(format!("preview is not allowed for content type: {mime}"))
        }
        ArtifactServiceError::Database(message) => RepoError::Database(message),
    }
}

fn check_size(size: usize, max_bytes: u64) -> Result<(), ArtifactServiceError> {
    if size as u64 > max_bytes {
        return Err(ArtifactServiceError::TooLarge(max_bytes));
    }
    Ok(())
}

/// Normalise a MIME type: lowercase, parameters (`; charset=…`) stripped,
/// empty values become `application/octet-stream`.
pub fn normalize_mime(mime: &str) -> String {
    let base = mime.split(';').next().unwrap_or_default().trim();
    let base = base.to_ascii_lowercase();
    if base.is_empty() || !base.contains('/') {
        "application/octet-stream".to_owned()
    } else {
        base
    }
}

/// Derive the artifact `kind`: the explicit value when given, otherwise the
/// MIME top-level type, otherwise `file`.
fn derive_kind(kind: Option<&str>, mime: &str) -> String {
    if let Some(kind) = kind {
        let kind = kind.trim();
        if !kind.is_empty() {
            return kind.chars().take(50).collect();
        }
    }
    mime.split('/').next().unwrap_or("file").to_owned()
}

/// Display name for an upload: the explicit name when non-blank, otherwise
/// the filename's final segment (traversal-neutralized), capped at 200
/// characters to satisfy the `artifacts.name` check constraint.
pub fn display_name(name: Option<&str>, filename: &str) -> String {
    if let Some(name) = name {
        let name = name.trim();
        if !name.is_empty() {
            return name.chars().take(200).collect();
        }
    }
    let base: String = basename(filename)
        .chars()
        .filter(|ch| !ch.is_control())
        .collect();
    let base = base.trim();
    if base.is_empty() {
        "unnamed".to_owned()
    } else {
        base.chars().take(200).collect()
    }
}

/// Preview allowlist: `text/*` (except html/javascript script types),
/// `application/json`, PNG/JPEG/WebP images, and PDF. Everything else —
/// notably `text/html`, `image/svg+xml`, and executables — is download-only.
pub fn is_preview_allowed(mime: &str) -> bool {
    let mime = normalize_mime(mime);
    match mime.as_str() {
        "application/json" | "application/pdf" | "image/png" | "image/jpeg" | "image/webp" => true,
        _ => {
            mime.starts_with("text/")
                && !matches!(
                    mime.as_str(),
                    "text/html"
                        | "text/javascript"
                        | "text/x-javascript"
                        | "text/ecmascript"
                        | "text/jscript"
                )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_allowlist_accepts_text_json_images_and_pdf_only() {
        for allowed in [
            "text/plain",
            "text/csv; charset=utf-8",
            "application/json",
            "image/png",
            "image/jpeg",
            "image/webp",
            "application/pdf",
        ] {
            assert!(is_preview_allowed(allowed), "{allowed} should preview");
        }
        for rejected in [
            "text/html",
            "text/javascript",
            "application/javascript",
            "image/svg+xml",
            "application/octet-stream",
            "application/x-executable",
            "application/zip",
        ] {
            assert!(!is_preview_allowed(rejected), "{rejected} must not preview");
        }
    }

    #[test]
    fn display_name_neutralizes_traversal() {
        assert_eq!(display_name(None, "../../etc/passwd"), "passwd");
        assert_eq!(display_name(Some("  Report  "), "x.txt"), "Report");
        assert_eq!(display_name(Some("   "), ""), "unnamed");
    }
}
