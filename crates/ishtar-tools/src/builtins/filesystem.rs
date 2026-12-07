//! `filesystem.read` (medium) / `filesystem.write` (high,
//! approval-gated): project-workspace file access only.
//!
//! Every path resolves under `ISHTAR_DATA_DIR/workspaces/<project_id>`
//! (from the execution context, never from arguments). Traversal is
//! rejected lexically (`..`, absolute, drive/rooted), symlinked
//! components are rejected, and canonicalised results must stay
//! inside the canonical workspace root. Writes are atomic (temp file
//! in the destination directory + rename) and create parent
//! directories only inside the workspace. No shell is involved.

use std::path::{Component, Path, PathBuf};

use async_trait::async_trait;
use ishtar_core::ports::{Risk, ToolContext, ToolDescriptor, ToolError, ToolExecutor, ToolOutput};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::args::decode;
use crate::builtins::{descriptor, project_workspace_root};
use uuid::Uuid;

/// Maximum bytes returned by `filesystem.read` (matches the
/// registry output cap); larger files are truncated and marked.
pub const MAX_FILESYSTEM_READ_BYTES: u64 = 256 * 1024;
/// Maximum bytes accepted by `filesystem.write`.
pub const MAX_FILESYSTEM_WRITE_BYTES: usize = 1024 * 1024;

fn invalid_path(message: &str) -> ToolError {
    ToolError::InvalidArgs(message.to_owned())
}

fn io_failed() -> ToolError {
    ToolError::Failed("filesystem operation failed".to_owned())
}

/// Lexically validate a workspace-relative path and return its
/// normalized components. Rejects empty, absolute/rooted/drive
/// paths, and any `..` segment. Backslashes are treated as
/// separators so `..\escape` cannot slip past on Windows.
pub(crate) fn relative_path(raw: &str) -> Result<PathBuf, ToolError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(invalid_path("path must not be empty"));
    }
    // Drive-relative forms (`C:foo`, `C:\foo`) on Windows.
    let bytes = trimmed.as_bytes();
    if bytes.len() >= 2 && bytes[1] == b':' && bytes[0].is_ascii_alphabetic() {
        return Err(invalid_path("absolute paths are not allowed"));
    }
    let normalized = trimmed.replace('\\', "/");
    let mut path = PathBuf::new();
    let mut components = 0usize;
    for component in Path::new(&normalized).components() {
        match component {
            Component::Normal(part) => {
                path.push(part);
                components += 1;
            }
            Component::CurDir => {}
            Component::ParentDir => {
                return Err(invalid_path("path traversal is not allowed"));
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(invalid_path("absolute paths are not allowed"));
            }
        }
    }
    if components == 0 {
        return Err(invalid_path("path must name a file inside the workspace"));
    }
    Ok(path)
}

/// Display form of a normalized relative path (`/`-joined).
fn display_path(relative: &Path) -> String {
    relative
        .components()
        .filter_map(|component| match component {
            Component::Normal(part) => Some(part.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/")
}

async fn canonical_workspace(
    data_dir: &Path,
    project_id: Uuid,
    create: bool,
) -> Result<PathBuf, ToolError> {
    let root = project_workspace_root(data_dir, project_id);
    if create {
        tokio::fs::create_dir_all(&root)
            .await
            .map_err(|_| io_failed())?;
    }
    tokio::fs::canonicalize(&root).await.map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            ToolError::coded("file_not_found", "workspace does not exist")
        } else {
            io_failed()
        }
    })
}

/// Reject if any existing component of `candidate` (relative to the
/// canonical workspace root) is a symlink.
async fn reject_symlink_components(root: &Path, relative_parent: &Path) -> Result<(), ToolError> {
    let mut current = root.to_path_buf();
    for component in relative_parent.components() {
        let Component::Normal(part) = component else {
            continue;
        };
        current.push(part);
        if let Ok(metadata) = tokio::fs::symlink_metadata(&current).await
            && metadata.file_type().is_symlink()
        {
            return Err(invalid_path("symlinked paths are not allowed"));
        }
    }
    Ok(())
}

fn require_project(ctx: &ToolContext) -> Result<Uuid, ToolError> {
    ctx.project_id.ok_or_else(|| {
        invalid_path("a project in the execution context is required for filesystem access")
    })
}

// ---------------------------------------------------------------------
// filesystem.read
// ---------------------------------------------------------------------

pub struct ReadFileTool {
    descriptor: ToolDescriptor,
    data_dir: PathBuf,
}

impl ReadFileTool {
    pub fn new(data_dir: PathBuf) -> Self {
        Self {
            descriptor: descriptor(
                "filesystem.read",
                "Read workspace file",
                "Read a text file under the execution project's workspace. Output is capped and marked when truncated.",
                json!({
                    "type": "object",
                    "properties": {
                        "path": {"type": "string", "minLength": 1, "maxLength": 1024}
                    },
                    "required": ["path"],
                    "additionalProperties": false
                }),
                json!({
                    "type": "object",
                    "properties": {
                        "path": {"type": "string"},
                        "content": {"type": "string"},
                        "size_bytes": {"type": "integer", "minimum": 0},
                        "truncated": {"type": "boolean"}
                    },
                    "required": ["path", "content", "size_bytes", "truncated"],
                    "additionalProperties": false
                }),
                Risk::Medium,
            ),
            data_dir,
        }
    }
}

#[derive(Deserialize)]
struct ReadArgs {
    path: String,
}

#[async_trait]
impl ToolExecutor for ReadFileTool {
    fn descriptor(&self) -> &ToolDescriptor {
        &self.descriptor
    }

    async fn execute(&self, ctx: ToolContext, args: Value) -> Result<ToolOutput, ToolError> {
        let project_id = require_project(&ctx)?;
        let args: ReadArgs = decode(&args)?;
        let relative = relative_path(&args.path)?;
        let root = canonical_workspace(&self.data_dir, project_id, false).await?;
        let candidate = root.join(&relative);

        let metadata = tokio::fs::symlink_metadata(&candidate)
            .await
            .map_err(|error| {
                if error.kind() == std::io::ErrorKind::NotFound {
                    ToolError::coded("file_not_found", "file not found in workspace")
                } else {
                    io_failed()
                }
            })?;
        if metadata.file_type().is_symlink() {
            return Err(invalid_path("symlinked paths are not allowed"));
        }
        let canonical = tokio::fs::canonicalize(&candidate)
            .await
            .map_err(|_| io_failed())?;
        if !canonical.starts_with(&root) {
            return Err(invalid_path("path escapes the project workspace"));
        }
        if !canonical.is_file() {
            return Err(invalid_path("path is not a file"));
        }
        let size = metadata.len();
        let truncated = size > MAX_FILESYSTEM_READ_BYTES;
        let file = tokio::fs::File::open(&canonical)
            .await
            .map_err(|_| io_failed())?;
        let mut buffer = Vec::new();
        file.take(MAX_FILESYSTEM_READ_BYTES)
            .read_to_end(&mut buffer)
            .await
            .map_err(|_| io_failed())?;
        let content = String::from_utf8_lossy(&buffer).into_owned();
        let output = ToolOutput::new(json!({
            "path": display_path(&relative),
            "content": content,
            "size_bytes": size,
            "truncated": truncated,
        }));
        Ok(if truncated {
            ToolOutput::truncated(output.value)
        } else {
            output
        })
    }
}

// ---------------------------------------------------------------------
// filesystem.write
// ---------------------------------------------------------------------

pub struct WriteFileTool {
    descriptor: ToolDescriptor,
    data_dir: PathBuf,
}

impl WriteFileTool {
    pub fn new(data_dir: PathBuf) -> Self {
        Self {
            descriptor: descriptor(
                "filesystem.write",
                "Write workspace file",
                "Write a file under the execution project's workspace (atomic rename; parents created only inside the workspace). Requires an exact-payload approval.",
                json!({
                    "type": "object",
                    "properties": {
                        "path": {"type": "string", "minLength": 1, "maxLength": 1024},
                        "content": {"type": "string", "maxLength": MAX_FILESYSTEM_WRITE_BYTES}
                    },
                    "required": ["path", "content"],
                    "additionalProperties": false
                }),
                json!({
                    "type": "object",
                    "properties": {
                        "path": {"type": "string"},
                        "size_bytes": {"type": "integer", "minimum": 0},
                        "overwritten": {"type": "boolean"}
                    },
                    "required": ["path", "size_bytes", "overwritten"],
                    "additionalProperties": false
                }),
                Risk::High,
            ),
            data_dir,
        }
    }
}

#[derive(Deserialize)]
struct WriteArgs {
    path: String,
    content: String,
}

#[async_trait]
impl ToolExecutor for WriteFileTool {
    fn descriptor(&self) -> &ToolDescriptor {
        &self.descriptor
    }

    async fn execute(&self, ctx: ToolContext, args: Value) -> Result<ToolOutput, ToolError> {
        // Approval gate first: no directories are created, no path
        // is resolved, nothing is written without it.
        if !ctx.approval_granted {
            return Err(ToolError::ApprovalRequired("filesystem.write".to_owned()));
        }
        let project_id = require_project(&ctx)?;
        let args: WriteArgs = decode(&args)?;
        let content = args.content.into_bytes();
        if content.len() > MAX_FILESYSTEM_WRITE_BYTES {
            return Err(ToolError::InvalidArgs(format!(
                "content exceeds the {MAX_FILESYSTEM_WRITE_BYTES}-byte limit"
            )));
        }
        let relative = relative_path(&args.path)?;
        let Some(filename) = relative.file_name().map(|name| name.to_owned()) else {
            return Err(invalid_path("path must name a file"));
        };
        let relative_parent = relative.parent().unwrap_or(Path::new("")).to_path_buf();

        let root = canonical_workspace(&self.data_dir, project_id, true).await?;
        // Symlink check before creating anything through the path,
        // then again implicitly via the canonical parent check.
        reject_symlink_components(&root, &relative_parent).await?;
        let parent = root.join(&relative_parent);
        tokio::fs::create_dir_all(&parent)
            .await
            .map_err(|_| io_failed())?;
        let canonical_parent = tokio::fs::canonicalize(&parent)
            .await
            .map_err(|_| io_failed())?;
        if !canonical_parent.starts_with(&root) {
            return Err(invalid_path("path escapes the project workspace"));
        }

        let destination = canonical_parent.join(&filename);
        let overwritten = match tokio::fs::symlink_metadata(&destination).await {
            Ok(metadata) => {
                if metadata.file_type().is_symlink() {
                    return Err(invalid_path("symlinked paths are not allowed"));
                }
                if metadata.is_dir() {
                    return Err(invalid_path("destination is a directory"));
                }
                true
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(_) => return Err(io_failed()),
        };

        let temp = canonical_parent.join(format!(".ishtar-tmp-{}", Uuid::now_v7()));
        let write_result: Result<(), ToolError> = async {
            let mut file = tokio::fs::File::create(&temp)
                .await
                .map_err(|_| io_failed())?;
            file.write_all(&content).await.map_err(|_| io_failed())?;
            file.flush().await.map_err(|_| io_failed())?;
            file.sync_all().await.map_err(|_| io_failed())?;
            drop(file);
            tokio::fs::rename(&temp, &destination)
                .await
                .map_err(|_| io_failed())?;
            Ok(())
        }
        .await;
        if let Err(error) = write_result {
            let _ = tokio::fs::remove_file(&temp).await;
            return Err(error);
        }

        Ok(ToolOutput::new(json!({
            "path": display_path(&relative),
            "size_bytes": content.len(),
            "overwritten": overwritten,
        })))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_paths_reject_traversal_and_absolute_forms() {
        for bad in [
            "",
            ".",
            "..",
            "../escape",
            "a/../../escape",
            "/etc/passwd",
            "\\windows\\escape",
            "..\\escape",
            "C:\\escape",
            "C:relative",
        ] {
            assert!(relative_path(bad).is_err(), "{bad:?} must be rejected");
        }
        assert_eq!(
            relative_path("a/b.txt").unwrap(),
            PathBuf::from("a").join("b.txt")
        );
        assert_eq!(relative_path("./a.txt").unwrap(), PathBuf::from("a.txt"));
        assert_eq!(
            relative_path("a\\b.txt").unwrap(),
            PathBuf::from("a").join("b.txt")
        );
    }
}
