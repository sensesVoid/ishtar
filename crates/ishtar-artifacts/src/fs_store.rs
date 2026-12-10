//! Filesystem [`BlobStore`] (ADR-009, COR-06).
//!
//! Layout under the data dir:
//! `artifacts/<project_id or "unfiled">/<artifact_id>/v<n>/<slug>`
//!
//! Writes stream to a temp file in the destination directory while hashing
//! (SHA-256), enforce the byte ceiling mid-stream, then atomically rename
//! into place. Reads canonicalise the target and require it to stay under
//! the canonical data dir, so `..` segments and symlinks escaping the root
//! are rejected.

use std::path::{Component, Path, PathBuf};

use async_trait::async_trait;
use ishtar_core::ports::{BlobError, BlobRef, BlobStore, PutBlobRequest};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use uuid::Uuid;

use crate::blob_store::slugify_filename;

/// Streaming buffer for `put` (64 KiB).
const CHUNK: usize = 64 * 1024;

/// Blob store rooted at `ISHTAR_DATA_DIR`.
#[derive(Clone, Debug)]
pub struct FsBlobStore {
    root: PathBuf,
}

impl FsBlobStore {
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    /// The store root as configured (not canonicalised).
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Canonical root, creating it first (the store owns its directory tree).
    async fn canonical_root(&self) -> Result<PathBuf, BlobError> {
        tokio::fs::create_dir_all(&self.root)
            .await
            .map_err(io_err)?;
        tokio::fs::canonicalize(&self.root).await.map_err(io_err)
    }

    /// Join a validated relative path onto the root and verify containment.
    ///
    /// Rejects absolute paths, `..`/`/`-rooted components and empty paths
    /// lexically, then canonicalises (which resolves symlinks) and requires
    /// the result to stay under the canonical root. A symlink as the final
    /// component is rejected outright.
    async fn resolve_relative(&self, storage_path: &str) -> Result<PathBuf, BlobError> {
        let relative = relative_path(storage_path)?;
        let root = self.canonical_root().await?;
        let candidate = root.join(&relative);

        // Reject a symlinked final component even if it points back inside.
        if let Ok(metadata) = tokio::fs::symlink_metadata(&candidate).await
            && metadata.file_type().is_symlink()
        {
            return Err(BlobError::InvalidPath(format!(
                "{storage_path} is a symlink"
            )));
        }

        let canonical = tokio::fs::canonicalize(&candidate).await.map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                BlobError::NotFound(storage_path.to_owned())
            } else {
                io_err(error)
            }
        })?;
        if !canonical.starts_with(&root) {
            return Err(BlobError::InvalidPath(format!(
                "{storage_path} escapes the data directory"
            )));
        }
        Ok(canonical)
    }
}

fn io_err(error: std::io::Error) -> BlobError {
    BlobError::Io(error.to_string())
}

/// Validate a store-relative path lexically: must be non-empty, relative,
/// and free of `..`, root, and prefix components.
fn relative_path(storage_path: &str) -> Result<PathBuf, BlobError> {
    let mut path = PathBuf::new();
    let mut components = 0usize;
    for component in Path::new(storage_path.replace('\\', "/").as_str()).components() {
        match component {
            Component::Normal(part) => {
                path.push(part);
                components += 1;
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(BlobError::InvalidPath(format!(
                    "{storage_path} is not a safe relative path"
                )));
            }
        }
    }
    if components == 0 {
        return Err(BlobError::InvalidPath(
            "storage path must not be empty".to_owned(),
        ));
    }
    Ok(path)
}

#[async_trait]
impl BlobStore for FsBlobStore {
    async fn put(&self, mut request: PutBlobRequest) -> Result<BlobRef, BlobError> {
        let slug = slugify_filename(&request.filename);
        let project_segment = request
            .project_id
            .map_or_else(|| "unfiled".to_owned(), |id| id.to_string());
        // Display path persisted in Postgres: always forward slashes.
        let storage_path = format!(
            "artifacts/{project_segment}/{}/v{}/{}",
            request.artifact_id, request.version, slug
        );

        let root = self.canonical_root().await?;
        let parent = root
            .join("artifacts")
            .join(&project_segment)
            .join(request.artifact_id.to_string())
            .join(format!("v{}", request.version));
        tokio::fs::create_dir_all(&parent).await.map_err(io_err)?;
        // The freshly created (or pre-existing) parent must still be inside
        // the root once canonicalised — this catches a symlinked directory
        // component planted under the root.
        let canonical_parent = tokio::fs::canonicalize(&parent).await.map_err(io_err)?;
        if !canonical_parent.starts_with(&root) {
            return Err(BlobError::InvalidPath(
                "generated parent directory escapes the data directory".to_owned(),
            ));
        }

        let temp_path = parent.join(format!(".tmp-{}", Uuid::now_v7()));
        let max_bytes = request.max_bytes;
        let write_result = stream_to_temp(&mut request, &temp_path, max_bytes).await;
        let (sha256, size) = match write_result {
            Ok(outcome) => outcome,
            Err(error) => {
                let _ = tokio::fs::remove_file(&temp_path).await;
                return Err(error);
            }
        };

        if let Some(expected) = &request.expected_sha256
            && !expected.eq_ignore_ascii_case(&sha256)
        {
            let _ = tokio::fs::remove_file(&temp_path).await;
            return Err(BlobError::HashMismatch {
                expected: expected.clone(),
                actual: sha256,
            });
        }

        let final_path = parent.join(&slug);
        if final_path.exists() {
            let _ = tokio::fs::remove_file(&temp_path).await;
            return Err(BlobError::Io(format!(
                "blob already exists at {storage_path}"
            )));
        }
        tokio::fs::rename(&temp_path, &final_path)
            .await
            .map_err(io_err)?;

        Ok(BlobRef {
            storage_path,
            sha256,
            size,
        })
    }

    async fn open(&self, storage_path: &str) -> Result<tokio::fs::File, BlobError> {
        let path = self.resolve_relative(storage_path).await?;
        tokio::fs::File::open(&path).await.map_err(io_err)
    }

    async fn resolve(&self, storage_path: &str) -> Result<PathBuf, BlobError> {
        self.resolve_relative(storage_path).await
    }

    async fn delete(&self, storage_path: &str) -> Result<(), BlobError> {
        match self.resolve_relative(storage_path).await {
            Ok(path) => {
                tokio::fs::remove_file(&path).await.map_err(io_err)?;
                Ok(())
            }
            // Cleanup is best-effort: an already-missing (or unresolvable)
            // parent tree must not mask the caller's real error.
            Err(BlobError::NotFound(_)) => Ok(()),
            Err(_) => Ok(()),
        }
    }

    /// EXT-06: the root exists (created if needed), is a directory
    /// inside itself after canonicalisation, and accepts a probe
    /// file create+remove. No blob contents are touched.
    async fn check(&self) -> Result<(), BlobError> {
        let root = self.canonical_root().await?;
        let artifacts = root.join("artifacts");
        tokio::fs::create_dir_all(&artifacts)
            .await
            .map_err(io_err)?;
        let canonical = tokio::fs::canonicalize(&artifacts).await.map_err(io_err)?;
        if !canonical.starts_with(&root) {
            return Err(BlobError::InvalidPath(
                "artifact root escapes the data directory".to_owned(),
            ));
        }
        let probe = artifacts.join(format!(".readiness-probe-{}", Uuid::now_v7()));
        let created = async {
            let mut file = tokio::fs::File::create(&probe).await.map_err(io_err)?;
            use tokio::io::AsyncWriteExt;
            file.write_all(b"ok").await.map_err(io_err)?;
            file.flush().await.map_err(io_err)?;
            drop(file);
            tokio::fs::remove_file(&probe).await.map_err(io_err)?;
            Ok::<(), BlobError>(())
        }
        .await;
        if created.is_err() {
            let _ = tokio::fs::remove_file(&probe).await;
        }
        created
    }

    async fn list_paths(&self) -> Result<Vec<String>, BlobError> {
        let root = self.canonical_root().await?;
        let artifacts_root = root.join("artifacts");
        if !artifacts_root.exists() {
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        let mut stack = vec![artifacts_root];
        while let Some(dir) = stack.pop() {
            let mut entries = tokio::fs::read_dir(&dir).await.map_err(io_err)?;
            while let Some(entry) = entries.next_entry().await.map_err(io_err)? {
                let path = entry.path();
                // Never follow symlinks: a planted link is neither listed
                // as a stored blob nor traversed by GC.
                let metadata = match tokio::fs::symlink_metadata(&path).await {
                    Ok(metadata) => metadata,
                    Err(_) => continue,
                };
                if metadata.file_type().is_symlink() {
                    continue;
                }
                if metadata.is_dir() {
                    stack.push(path);
                    continue;
                }
                let name = entry.file_name().to_string_lossy().into_owned();
                if name.starts_with(".tmp-") {
                    continue;
                }
                if let Ok(relative) = path.strip_prefix(&root) {
                    out.push(
                        relative
                            .components()
                            .map(|c| c.as_os_str().to_string_lossy().into_owned())
                            .collect::<Vec<_>>()
                            .join("/"),
                    );
                }
            }
        }
        out.sort();
        Ok(out)
    }
}

/// Stream the request body into `temp_path`, hashing and enforcing the byte
/// ceiling as it goes. Returns `(hex_sha256, size)`.
async fn stream_to_temp(
    request: &mut PutBlobRequest,
    temp_path: &Path,
    max_bytes: u64,
) -> Result<(String, u64), BlobError> {
    let mut temp = tokio::fs::File::create(temp_path).await.map_err(io_err)?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; CHUNK];
    let mut total: u64 = 0;
    loop {
        let read = request.reader.read(&mut buffer).await.map_err(io_err)?;
        if read == 0 {
            break;
        }
        total += read as u64;
        if total > max_bytes {
            return Err(BlobError::TooLarge { limit: max_bytes });
        }
        let chunk = &buffer[..read];
        hasher.update(chunk);
        temp.write_all(chunk).await.map_err(io_err)?;
    }
    temp.flush().await.map_err(io_err)?;
    temp.sync_all().await.map_err(io_err)?;
    drop(temp);
    Ok((format!("{:x}", hasher.finalize()), total))
}
