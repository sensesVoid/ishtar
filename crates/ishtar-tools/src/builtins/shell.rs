//! `shell.exec` (critical, approval-gated, **disabled by default**).
//!
//! Returns `tool_disabled` unless *both* the instance enable
//! (wired by the composition root; Phase 4 ships `false`) and the
//! agent assignment enable are set, and refuses without an
//! exact-payload approval after that. When every gate passes it runs
//! an argv array directly (no shell, no expansion) in the project
//! workspace sandbox with a scrubbed environment and the descriptor
//! timeout (applied by the registry; the child is killed on drop).

use std::path::PathBuf;
use std::process::Stdio;

use async_trait::async_trait;
use ishtar_core::ports::{Risk, ToolContext, ToolDescriptor, ToolError, ToolExecutor, ToolOutput};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::AsyncReadExt;
use tokio::process::Command;

use crate::args::decode;
use crate::builtins::descriptor;
use crate::builtins::filesystem::relative_path;
use crate::builtins::project_workspace_root;

/// Maximum stdout/stderr bytes retained per stream.
pub const MAX_SHELL_OUTPUT_BYTES: usize = 256 * 1024;
/// Maximum argv entries.
pub const MAX_SHELL_ARGV: usize = 32;

pub struct ShellExecTool {
    descriptor: ToolDescriptor,
    data_dir: PathBuf,
    /// Instance-level enable. Registration with `false` (Phase 4)
    /// means this tool can never execute in that process.
    instance_enabled: bool,
}

impl ShellExecTool {
    pub fn new(data_dir: PathBuf, instance_enabled: bool) -> Self {
        Self {
            descriptor: descriptor(
                "shell.exec",
                "Execute command",
                "Execute an argv array (no shell expansion) in the project workspace sandbox. Disabled by default; requires instance + agent enablement and an exact-payload approval.",
                json!({
                    "type": "object",
                    "properties": {
                        "argv": {
                            "type": "array",
                            "minItems": 1,
                            "maxItems": MAX_SHELL_ARGV,
                            "items": {"type": "string", "minLength": 1, "maxLength": 1024}
                        },
                        "cwd": {"type": "string", "maxLength": 1024}
                    },
                    "required": ["argv"],
                    "additionalProperties": false
                }),
                json!({
                    "type": "object",
                    "properties": {
                        "argv": {"type": "array", "items": {"type": "string"}},
                        "exit_code": {"type": ["integer", "null"]},
                        "stdout": {"type": "string"},
                        "stderr": {"type": "string"},
                        "truncated": {"type": "boolean"}
                    },
                    "required": ["argv", "exit_code", "stdout", "stderr", "truncated"],
                    "additionalProperties": false
                }),
                Risk::Critical,
            ),
            data_dir,
            instance_enabled,
        }
    }

    pub fn instance_enabled(&self) -> bool {
        self.instance_enabled
    }
}

#[derive(Deserialize)]
struct ShellArgs {
    argv: Vec<String>,
    #[serde(default)]
    cwd: Option<String>,
}

#[async_trait]
impl ToolExecutor for ShellExecTool {
    fn descriptor(&self) -> &ToolDescriptor {
        &self.descriptor
    }

    fn default_enabled(&self) -> bool {
        // The registry projection row starts disabled too; the
        // executor gate above is the real control.
        false
    }

    async fn execute(&self, ctx: ToolContext, args: Value) -> Result<ToolOutput, ToolError> {
        // Double enablement, fail closed, checked before anything
        // else (including approval state) so a disabled tool leaks
        // nothing about arguments.
        if !self.instance_enabled || !ctx.agent_tool_enabled {
            return Err(ToolError::Disabled("shell.exec".to_owned()));
        }
        if !ctx.approval_granted {
            return Err(ToolError::ApprovalRequired("shell.exec".to_owned()));
        }
        let Some(project_id) = ctx.project_id else {
            return Err(ToolError::InvalidArgs(
                "a project in the execution context is required for shell.exec".to_owned(),
            ));
        };
        let args: ShellArgs = decode(&args)?;
        if args.argv.is_empty() || args.argv.len() > MAX_SHELL_ARGV {
            return Err(ToolError::InvalidArgs(
                "argv must have 1..=32 entries".to_owned(),
            ));
        }

        let workspace = project_workspace_root(&self.data_dir, project_id);
        tokio::fs::create_dir_all(&workspace)
            .await
            .map_err(|_| ToolError::Failed("sandbox workspace unavailable".to_owned()))?;
        let canonical_workspace = tokio::fs::canonicalize(&workspace)
            .await
            .map_err(|_| ToolError::Failed("sandbox workspace unavailable".to_owned()))?;
        let cwd = match &args.cwd {
            Some(raw) => {
                let relative = relative_path(raw)?;
                let candidate = canonical_workspace.join(&relative);
                let canonical = tokio::fs::canonicalize(&candidate).await.map_err(|error| {
                    if error.kind() == std::io::ErrorKind::NotFound {
                        ToolError::coded("file_not_found", "cwd does not exist in workspace")
                    } else {
                        ToolError::Failed("cwd unavailable".to_owned())
                    }
                })?;
                if !canonical.starts_with(&canonical_workspace) || !canonical.is_dir() {
                    return Err(ToolError::InvalidArgs(
                        "cwd must be a directory inside the project workspace".to_owned(),
                    ));
                }
                canonical
            }
            None => canonical_workspace.clone(),
        };

        let mut command = Command::new(&args.argv[0]);
        command
            .args(&args.argv[1..])
            .current_dir(&cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            // Env scrub: nothing inherited except what the OS loader
            // needs; secrets in the parent environment never reach
            // the child (and therefore never its output).
            .env_clear()
            .kill_on_drop(true);
        for key in ["PATH", "SystemRoot", "TEMP", "TMP"] {
            if let Ok(value) = std::env::var(key) {
                command.env(key, value);
            }
        }
        let mut child = command.spawn().map_err(|_| {
            ToolError::Failed("could not start the requested executable".to_owned())
        })?;
        let mut stdout_pipe = child.stdout.take();
        let mut stderr_pipe = child.stderr.take();
        let stdout_task = tokio::spawn(async move {
            let mut buffer = Vec::new();
            if let Some(pipe) = stdout_pipe.as_mut() {
                let _ = pipe
                    .take(MAX_SHELL_OUTPUT_BYTES as u64)
                    .read_to_end(&mut buffer)
                    .await;
            }
            buffer
        });
        let stderr_task = tokio::spawn(async move {
            let mut buffer = Vec::new();
            if let Some(pipe) = stderr_pipe.as_mut() {
                let _ = pipe
                    .take(MAX_SHELL_OUTPUT_BYTES as u64)
                    .read_to_end(&mut buffer)
                    .await;
            }
            buffer
        });
        let status = child
            .wait()
            .await
            .map_err(|_| ToolError::Failed("command did not complete".to_owned()))?;
        let stdout = stdout_task.await.unwrap_or_default();
        let stderr = stderr_task.await.unwrap_or_default();
        let truncated =
            stdout.len() >= MAX_SHELL_OUTPUT_BYTES || stderr.len() >= MAX_SHELL_OUTPUT_BYTES;
        let output = ToolOutput::new(json!({
            "argv": args.argv,
            "exit_code": status.code(),
            "stdout": String::from_utf8_lossy(&stdout).into_owned(),
            "stderr": String::from_utf8_lossy(&stderr).into_owned(),
            "truncated": truncated,
        }));
        Ok(if truncated {
            ToolOutput::truncated(output.value)
        } else {
            output
        })
    }
}
