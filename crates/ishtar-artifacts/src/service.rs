//! Artifact metadata service (COR-06).
//!
//! Uploads stream through the [`BlobStore`] port into generated paths and
//! are then recorded — artifact + first version, or artifact + new version —
//! in a single repository transaction that also appends the domain event
//! (the repository publishes it after commit). If the transaction fails,
//! the freshly written blob is removed so no orphan bytes are left behind.

use std::io::Cursor;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use ishtar_core::ports::{
    ArtifactCreator, ArtifactRepository, BlobError, BlobStore, CreatedArtifact, MAX_BLOB_BYTES,
    ProjectRepository, PutBlobRequest, RepoError,
};
use ishtar_domain::artifact::{
    Artifact, ArtifactLink, ArtifactVersion, NewArtifact, NewArtifactVersion, PurgedArtifact,
};
use tokio::io::AsyncReadExt;
use uuid::Uuid;

use crate::blob_store::basename;
use crate::preview::PreviewData;
use crate::quota;

/// Environment variable for the soft-delete retention window (days).
pub const RETENTION_ENV: &str = "ISHTAR_ARTIFACT_RETENTION_DAYS";
/// Default days a soft-deleted artifact is kept before purge.
pub const DEFAULT_RETENTION_DAYS: i64 = 30;
/// Maximum description length in characters.
pub const MAX_DESCRIPTION_CHARS: usize = 10_000;
/// Maximum tags per artifact.
pub const MAX_TAGS: usize = 20;
/// Maximum length of one tag in characters.
pub const MAX_TAG_CHARS: usize = 64;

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
    /// Free-text description (full-text searchable); blank becomes `None`.
    pub description: Option<String>,
    /// Tags (normalized: trimmed, lowercased, deduped; max 20 × 64 chars).
    pub tags: Vec<String>,
}

/// Full-text + faceted search parameters (AUT-04).
#[derive(Clone, Debug, Default)]
pub struct ArtifactSearchParams {
    /// Free-text terms matched against name + description.
    pub query: String,
    /// Tags that must all be present (normalized before use).
    pub tags: Vec<String>,
    pub mime: Option<String>,
    pub project_id: Option<Uuid>,
    /// Inclusive `created_at` lower bound.
    pub from: Option<DateTime<Utc>>,
    /// Inclusive `created_at` upper bound.
    pub to: Option<DateTime<Utc>>,
    /// Page size (clamped to 1..=1000; 0 means the default page).
    pub limit: usize,
    pub offset: usize,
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
    #[error(
        "project quota exceeded: used {used_bytes} bytes, incoming {incoming_bytes} bytes, limit {limit_bytes} bytes"
    )]
    QuotaExceeded {
        limit_bytes: u64,
        used_bytes: i64,
        incoming_bytes: u64,
    },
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
            RepoError::VersionConflict { expected, current } => ArtifactServiceError::Conflict(
                format!("version conflict: expected {expected}, current {current}"),
            ),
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
    quota_bytes: u64,
    retention_days: i64,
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
            quota_bytes: quota::quota_bytes_from_env(),
            retention_days: retention_days_from_env(),
        }
    }

    /// Override the upload ceiling (production default: 100 MB). Used by
    /// tests to exercise the 413 path without moving 100 MB around.
    pub fn with_max_bytes(mut self, max_bytes: u64) -> Self {
        self.max_bytes = max_bytes;
        self
    }

    /// Override the per-project quota (default: `ISHTAR_PROJECT_QUOTA_BYTES`
    /// or 5 GiB). Used by tests to exercise the 413 path.
    pub fn with_quota_bytes(mut self, quota_bytes: u64) -> Self {
        self.quota_bytes = quota_bytes;
        self
    }

    /// Override the soft-delete retention window in days (default:
    /// `ISHTAR_ARTIFACT_RETENTION_DAYS` or 30).
    pub fn with_retention_days(mut self, retention_days: i64) -> Self {
        self.retention_days = retention_days.max(0);
        self
    }

    pub fn max_bytes(&self) -> u64 {
        self.max_bytes
    }

    pub fn quota_bytes(&self) -> u64 {
        self.quota_bytes
    }

    pub fn retention_days(&self) -> i64 {
        self.retention_days
    }

    /// EXT-06 readiness probe delegating to the blob store check.
    pub async fn check(&self) -> Result<(), ArtifactServiceError> {
        Ok(self.blobs.check().await?)
    }

    /// Reject before writing when the project's stored bytes plus the
    /// incoming blob would exceed the configured quota. Unfiled
    /// artifacts are not charged to any project.
    async fn check_project_quota(
        &self,
        project_id: Option<Uuid>,
        incoming_bytes: usize,
    ) -> Result<(), ArtifactServiceError> {
        let Some(project_id) = project_id else {
            return Ok(());
        };
        let used = self.artifacts.get_project_size(project_id).await?;
        quota::check_quota(used, incoming_bytes as u64, self.quota_bytes).map_err(|exceeded| {
            ArtifactServiceError::QuotaExceeded {
                limit_bytes: exceeded.limit_bytes,
                used_bytes: exceeded.used_bytes,
                incoming_bytes: exceeded.incoming_bytes,
            }
        })
    }

    /// Store `input` as a new artifact with version 1.
    pub async fn upload(&self, input: UploadInput) -> Result<Artifact, ArtifactServiceError> {
        if let Some(project_id) = input.project_id
            && self.projects.get(project_id).await?.is_none()
        {
            return Err(ArtifactServiceError::NotFound);
        }
        check_size(input.data.len(), self.max_bytes)?;
        let description = normalize_description(input.description)?;
        let tags = normalize_tags(&input.tags)?;
        self.check_project_quota(input.project_id, input.data.len())
            .await?;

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
            description,
            tags,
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
        let mime = normalize_mime(&input.mime);
        self.append_version(&existing, input.filename, mime, input.data)
            .await
    }

    /// Restore an old version as a brand-new version: history is never
    /// mutated, so restoring v1 while current is v2 creates v3 whose
    /// bytes equal v1's.
    pub async fn restore_version(
        &self,
        artifact_id: Uuid,
        version: i32,
    ) -> Result<Artifact, ArtifactServiceError> {
        let existing = self.get(artifact_id).await?;
        let source = self
            .artifacts
            .get_version(artifact_id, version)
            .await?
            .ok_or(ArtifactServiceError::NotFound)?;
        let mut file = self.blobs.open(&source.storage_path).await?;
        let mut data = Vec::new();
        file.read_to_end(&mut data)
            .await
            .map_err(|error| ArtifactServiceError::Database(error.to_string()))?;
        check_size(data.len(), self.max_bytes)?;
        let filename = basename(&source.storage_path).to_owned();
        self.append_version(&existing, filename, existing.mime.clone(), data)
            .await
    }

    /// Shared tail of [`Self::add_version`] / [`Self::restore_version`]:
    /// quota-check, store the blob under the next version, then record
    /// it (deleting the blob if the transaction fails).
    async fn append_version(
        &self,
        existing: &Artifact,
        filename: String,
        mime: String,
        data: Vec<u8>,
    ) -> Result<Artifact, ArtifactServiceError> {
        self.check_project_quota(existing.project_id, data.len())
            .await?;
        let artifact_id = existing.id;
        let next = existing.current_version + 1;
        let blob = self
            .blobs
            .put(PutBlobRequest {
                project_id: existing.project_id,
                artifact_id,
                version: next,
                filename,
                expected_sha256: None,
                max_bytes: self.max_bytes,
                reader: Box::new(Cursor::new(data)),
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

    /// Search artifacts: full-text over name/description plus tag, MIME,
    /// project, and created-date filters. Soft-deleted rows never match.
    pub async fn search(
        &self,
        params: &ArtifactSearchParams,
    ) -> Result<Vec<Artifact>, ArtifactServiceError> {
        let tags = normalize_tags(&params.tags)?;
        let mime = params
            .mime
            .as_deref()
            .map(normalize_mime)
            .filter(|m| m != "application/octet-stream" || params.mime.is_some());
        let limit = match params.limit {
            0 => 100,
            n => n.min(1000),
        };
        Ok(self
            .artifacts
            .search(
                &params.query,
                &tags,
                mime.as_deref(),
                params.project_id,
                params.from,
                params.to,
                limit,
                params.offset,
            )
            .await?)
    }

    /// Update description and/or tags. `description: None` leaves the
    /// current value; `Some(None)` clears it; `Some(Some(text))` sets it.
    pub async fn update_metadata(
        &self,
        id: Uuid,
        description: Option<Option<String>>,
        tags: Option<Vec<String>>,
    ) -> Result<Artifact, ArtifactServiceError> {
        let _ = self.get(id).await?;
        let description = match description {
            None => None,
            Some(value) => Some(normalize_description(value)?),
        };
        let tags = match tags {
            None => None,
            Some(tags) => Some(normalize_tags(&tags)?),
        };
        self.artifacts
            .update_metadata(id, description, tags)
            .await?
            .ok_or(ArtifactServiceError::NotFound)
    }

    /// Add one tag (normalized; duplicates are a no-op).
    pub async fn add_tag(&self, id: Uuid, tag: &str) -> Result<Artifact, ArtifactServiceError> {
        let _ = self.get(id).await?;
        let normalized = normalize_tags(&[tag.to_owned()])?
            .into_iter()
            .next()
            .ok_or_else(|| ArtifactServiceError::Validation("tag must not be empty".to_owned()))?;
        self.artifacts
            .add_tag(id, &normalized)
            .await?
            .ok_or(ArtifactServiceError::NotFound)
    }

    /// Remove one tag (normalized; absent tags are a no-op).
    pub async fn remove_tag(&self, id: Uuid, tag: &str) -> Result<Artifact, ArtifactServiceError> {
        let _ = self.get(id).await?;
        let normalized = normalize_tags(&[tag.to_owned()])?
            .into_iter()
            .next()
            .ok_or_else(|| ArtifactServiceError::Validation("tag must not be empty".to_owned()))?;
        self.artifacts
            .remove_tag(id, &normalized)
            .await?
            .ok_or(ArtifactServiceError::NotFound)
    }

    /// Soft-delete an artifact (`deleted_at = now()`). Idempotent:
    /// deleting an already-deleted artifact returns it unchanged.
    pub async fn soft_delete(&self, id: Uuid) -> Result<Artifact, ArtifactServiceError> {
        if self.artifacts.soft_delete(id).await? {
            return self
                .artifacts
                .get_including_deleted(id)
                .await?
                .ok_or(ArtifactServiceError::NotFound);
        }
        match self.artifacts.get_including_deleted(id).await? {
            Some(artifact) => Ok(artifact),
            None => Err(ArtifactServiceError::NotFound),
        }
    }

    /// Restore a soft-deleted artifact by clearing `deleted_at`.
    pub async fn restore(&self, id: Uuid) -> Result<Artifact, ArtifactServiceError> {
        match self.artifacts.restore(id).await? {
            Some(artifact) => Ok(artifact),
            None => match self.artifacts.get_including_deleted(id).await? {
                Some(artifact) if artifact.deleted_at.is_none() => Err(
                    ArtifactServiceError::Conflict("artifact is not deleted".to_owned()),
                ),
                _ => Err(ArtifactServiceError::NotFound),
            },
        }
    }

    /// Purge soft-deleted artifacts older than the retention window
    /// that no live provenance link references. Returns each purged
    /// artifact with its blob paths (files are deleted by the caller /
    /// GC pass after the rows are gone).
    pub async fn purge_expired(&self) -> Result<Vec<PurgedArtifact>, ArtifactServiceError> {
        let cutoff = Utc::now() - chrono::Duration::days(self.retention_days);
        Ok(self.artifacts.purge_expired(cutoff).await?)
    }

    /// Link an artifact to a task, execution, and/or message for
    /// provenance. At least one target is required.
    pub async fn link_artifact(
        &self,
        artifact_id: Uuid,
        task_id: Option<Uuid>,
        execution_id: Option<Uuid>,
        message_id: Option<Uuid>,
        role: Option<String>,
    ) -> Result<ArtifactLink, ArtifactServiceError> {
        let role = role.unwrap_or_else(|| "output".to_owned());
        let role = role.trim().to_owned();
        if role.is_empty() || role.chars().count() > 64 {
            return Err(ArtifactServiceError::Validation(
                "role must be 1..64 characters".to_owned(),
            ));
        }
        if task_id.is_none() && execution_id.is_none() && message_id.is_none() {
            return Err(ArtifactServiceError::Validation(
                "a provenance link must reference a task, execution, or message".to_owned(),
            ));
        }
        let _ = self.get(artifact_id).await?;
        Ok(self
            .artifacts
            .create_link(artifact_id, task_id, execution_id, message_id, &role)
            .await?)
    }

    /// Provenance links for one live artifact, enriched with agent and
    /// execution run facts.
    pub async fn provenance(
        &self,
        artifact_id: Uuid,
    ) -> Result<Vec<ArtifactLink>, ArtifactServiceError> {
        let _ = self.get(artifact_id).await?;
        Ok(self.artifacts.get_links(artifact_id).await?)
    }

    /// Structured, capped preview payload for the current version (or a
    /// specific one). Unlike [`Self::open_preview`], non-previewable
    /// types resolve to a metadata payload instead of an error.
    pub async fn preview_data(
        &self,
        artifact_id: Uuid,
        version: Option<i32>,
    ) -> Result<PreviewData, ArtifactServiceError> {
        let opened = self.open(artifact_id, version, false).await?;
        let mut file = opened.file;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)
            .await
            .map_err(|error| ArtifactServiceError::Database(error.to_string()))?;
        Ok(crate::preview::build_preview(
            &opened.artifact.name,
            &opened.artifact.mime,
            opened.version.size,
            &opened.version.sha256,
            opened.version.version,
            &bytes,
        ))
    }

    /// Storage paths referenced by `artifact_versions` rows (GC).
    pub(crate) async fn referenced_version_paths(
        &self,
    ) -> Result<Vec<String>, ArtifactServiceError> {
        Ok(self.artifacts.list_all_version_paths().await?)
    }

    /// Store-relative paths of blobs currently on disk (GC).
    pub(crate) async fn stored_blob_paths(&self) -> Result<Vec<String>, ArtifactServiceError> {
        Ok(self.blobs.list_paths().await?)
    }

    /// Best-effort blob removal for GC / purge sweeps.
    pub(crate) async fn delete_blob_quietly(&self, storage_path: &str) {
        let _ = self.blobs.delete(storage_path).await;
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
                description: None,
                tags: Vec::new(),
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
                description: None,
                tags: Vec::new(),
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
        ArtifactServiceError::QuotaExceeded {
            limit_bytes,
            used_bytes,
            incoming_bytes,
        } => RepoError::Conflict(format!(
            "project quota exceeded: used {used_bytes} bytes, incoming {incoming_bytes} bytes, limit {limit_bytes} bytes"
        )),
        ArtifactServiceError::PreviewNotAllowed(mime) => {
            RepoError::Validation(format!("preview is not allowed for content type: {mime}"))
        }
        ArtifactServiceError::Database(message) => RepoError::Database(message),
    }
}

/// Retention window from the environment (default 30 days; negative or
/// unparsable values fall back to the default).
pub fn retention_days_from_env() -> i64 {
    std::env::var(RETENTION_ENV)
        .ok()
        .and_then(|value| value.trim().parse::<i64>().ok())
        .filter(|days| *days >= 0)
        .unwrap_or(DEFAULT_RETENTION_DAYS)
}

/// Normalize a description: trimmed, blank becomes `None`, capped at
/// [`MAX_DESCRIPTION_CHARS`] characters.
pub fn normalize_description(
    description: Option<String>,
) -> Result<Option<String>, ArtifactServiceError> {
    match description {
        None => Ok(None),
        Some(text) => {
            let text = text.trim().to_owned();
            if text.is_empty() {
                return Ok(None);
            }
            if text.chars().count() > MAX_DESCRIPTION_CHARS {
                return Err(ArtifactServiceError::Validation(format!(
                    "description must be at most {MAX_DESCRIPTION_CHARS} characters"
                )));
            }
            Ok(Some(text))
        }
    }
}

/// Normalize tags: trimmed, lowercased, blanks dropped, duplicates
/// removed (first occurrence wins). At most [`MAX_TAGS`] tags of at
/// most [`MAX_TAG_CHARS`] characters each.
pub fn normalize_tags(tags: &[String]) -> Result<Vec<String>, ArtifactServiceError> {
    let mut out: Vec<String> = Vec::new();
    for tag in tags {
        let tag = tag.trim().to_lowercase();
        if tag.is_empty() {
            continue;
        }
        if tag.chars().count() > MAX_TAG_CHARS {
            return Err(ArtifactServiceError::Validation(format!(
                "tag must be at most {MAX_TAG_CHARS} characters"
            )));
        }
        if tag.chars().any(char::is_control) {
            return Err(ArtifactServiceError::Validation(
                "tag must not contain control characters".to_owned(),
            ));
        }
        if !out.contains(&tag) {
            out.push(tag);
        }
    }
    if out.len() > MAX_TAGS {
        return Err(ArtifactServiceError::Validation(format!(
            "at most {MAX_TAGS} tags per artifact"
        )));
    }
    Ok(out)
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

    #[test]
    fn tags_normalize_lowercase_dedupe_and_bounds() {
        let tags = normalize_tags(&[
            "  Alpha ".to_owned(),
            "BETA".to_owned(),
            "alpha".to_owned(),
            " ".to_owned(),
        ])
        .unwrap();
        assert_eq!(tags, vec!["alpha".to_owned(), "beta".to_owned()]);

        let too_many: Vec<String> = (0..21).map(|i| format!("t{i}")).collect();
        assert!(normalize_tags(&too_many).is_err());
        assert!(normalize_tags(&["x".repeat(65)]).is_err());
        assert!(normalize_tags(&["ok".to_owned(), "x".repeat(64)]).is_ok());
    }

    #[test]
    fn description_blank_becomes_none_and_long_is_rejected() {
        assert_eq!(normalize_description(Some("  ".to_owned())).unwrap(), None);
        assert_eq!(normalize_description(None).unwrap(), None);
        assert!(normalize_description(Some("x".repeat(MAX_DESCRIPTION_CHARS + 1))).is_err());
    }
}
