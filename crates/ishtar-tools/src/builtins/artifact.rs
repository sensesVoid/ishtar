//! `artifact.create` / `artifact.list` (low risk, no approval).

use std::sync::Arc;

use async_trait::async_trait;
use ishtar_core::ports::{
    ArtifactCreator, Risk, ToolContext, ToolDescriptor, ToolError, ToolExecutor, ToolOutput,
};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::args::{decode, map_repo_error, parse_uuid};
use crate::builtins::descriptor;

/// Maximum artifact.create content length in characters.
pub const MAX_ARTIFACT_CONTENT_CHARS: usize = 1_048_576;

pub struct CreateArtifactTool {
    descriptor: ToolDescriptor,
    artifacts: Option<Arc<dyn ArtifactCreator>>,
}

impl CreateArtifactTool {
    pub fn new(artifacts: Option<Arc<dyn ArtifactCreator>>) -> Self {
        Self {
            descriptor: descriptor(
                "artifact.create",
                "Create artifact",
                "Create a draft artifact in the execution's project (or unfiled when the execution has no project) and return its id and version.",
                json!({
                    "type": "object",
                    "properties": {
                        "name": {"type": "string", "minLength": 1, "maxLength": 200},
                        "content": {"type": "string", "minLength": 1, "maxLength": MAX_ARTIFACT_CONTENT_CHARS},
                        "mime": {"type": "string", "maxLength": 255},
                        "kind": {"type": "string", "maxLength": 50}
                    },
                    "required": ["name", "content"],
                    "additionalProperties": false
                }),
                json!({
                    "type": "object",
                    "properties": {
                        "artifact_id": {"type": "string"},
                        "version": {"type": "integer", "minimum": 1},
                        "name": {"type": "string"},
                        "kind": {"type": "string"},
                        "mime": {"type": "string"},
                        "size": {"type": "integer", "minimum": 0},
                        "project_id": {"type": ["string", "null"]}
                    },
                    "required": ["artifact_id", "version", "name", "kind", "mime", "size", "project_id"],
                    "additionalProperties": false
                }),
                Risk::Low,
            ),
            artifacts,
        }
    }
}

#[derive(Deserialize)]
struct CreateArgs {
    name: String,
    content: String,
    #[serde(default)]
    mime: Option<String>,
    #[serde(default)]
    kind: Option<String>,
}

#[async_trait]
impl ToolExecutor for CreateArtifactTool {
    fn descriptor(&self) -> &ToolDescriptor {
        &self.descriptor
    }

    async fn execute(&self, ctx: ToolContext, args: Value) -> Result<ToolOutput, ToolError> {
        let Some(artifacts) = &self.artifacts else {
            return Err(ToolError::Unavailable(
                "artifact service is not wired".to_owned(),
            ));
        };
        let args: CreateArgs = decode(&args)?;
        // The project comes from the execution context, never from
        // arguments: an agent cannot file artifacts into a project
        // its execution does not belong to.
        let created = artifacts
            .create_artifact(
                ctx.project_id,
                &args.name,
                args.mime.as_deref().unwrap_or("text/plain"),
                args.kind.as_deref(),
                args.content.into_bytes(),
            )
            .await
            .map_err(|error| map_repo_error("artifact_not_found", error))?;
        let artifact = created.artifact;
        Ok(ToolOutput::new(json!({
            "artifact_id": artifact.id,
            "version": artifact.current_version,
            "name": artifact.name,
            "kind": artifact.kind,
            "mime": artifact.mime,
            "size": artifact.size,
            "project_id": artifact.project_id,
        })))
    }
}

pub struct ListArtifactsTool {
    descriptor: ToolDescriptor,
    artifacts: Option<Arc<dyn ArtifactCreator>>,
}

impl ListArtifactsTool {
    pub fn new(artifacts: Option<Arc<dyn ArtifactCreator>>) -> Self {
        Self {
            descriptor: descriptor(
                "artifact.list",
                "List artifacts",
                "List artifacts in the execution's project (or the explicitly named project when given).",
                json!({
                    "type": "object",
                    "properties": {
                        "project_id": {"type": "string"},
                        "limit": {"type": "integer", "minimum": 1, "maximum": 100}
                    },
                    "additionalProperties": false
                }),
                json!({
                    "type": "object",
                    "properties": {
                        "artifacts": {
                            "type": "array",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "artifact_id": {"type": "string"},
                                    "project_id": {"type": ["string", "null"]},
                                    "name": {"type": "string"},
                                    "kind": {"type": "string"},
                                    "mime": {"type": "string"},
                                    "size": {"type": "integer"},
                                    "version": {"type": "integer"}
                                },
                                "required": ["artifact_id", "project_id", "name", "kind", "mime", "size", "version"],
                                "additionalProperties": false
                            }
                        },
                        "count": {"type": "integer", "minimum": 0},
                        "truncated": {"type": "boolean"}
                    },
                    "required": ["artifacts", "count", "truncated"],
                    "additionalProperties": false
                }),
                Risk::Low,
            ),
            artifacts,
        }
    }
}

#[derive(Deserialize)]
struct ListArgs {
    #[serde(default)]
    project_id: Option<String>,
    #[serde(default)]
    limit: Option<u64>,
}

#[async_trait]
impl ToolExecutor for ListArtifactsTool {
    fn descriptor(&self) -> &ToolDescriptor {
        &self.descriptor
    }

    async fn execute(&self, ctx: ToolContext, args: Value) -> Result<ToolOutput, ToolError> {
        let Some(artifacts) = &self.artifacts else {
            return Err(ToolError::Unavailable(
                "artifact service is not wired".to_owned(),
            ));
        };
        let args: ListArgs = decode(&args)?;
        // An explicit project_id argument narrows the listing only
        // when it matches the execution project or the execution is
        // unfiled; cross-project listing is a scope escape.
        let project_id = match &args.project_id {
            Some(raw) => {
                let parsed: Uuid = parse_uuid(raw, "project_id")?;
                match ctx.project_id {
                    Some(ctx_project) if parsed == ctx_project => Some(parsed),
                    Some(_) => {
                        return Err(ToolError::coded(
                            "project_scope_mismatch",
                            "project_id does not match the execution project",
                        ));
                    }
                    None => Some(parsed),
                }
            }
            // No context project and no explicit one: refuse rather
            // than listing across projects (the port's `None` means
            // "all projects", which an agent execution must never get
            // by omission).
            None => Some(ctx.project_id.ok_or_else(|| {
                ToolError::InvalidArgs(
                    "project_id is required when the execution has no project".to_owned(),
                )
            })?),
        };
        let limit = args.limit.unwrap_or(100) as usize;
        let all = artifacts
            .list_artifacts(project_id)
            .await
            .map_err(|error| map_repo_error("artifact_not_found", error))?;
        let truncated = all.len() > limit;
        let artifacts: Vec<Value> = all
            .into_iter()
            .take(limit)
            .map(|artifact| {
                json!({
                    "artifact_id": artifact.id,
                    "project_id": artifact.project_id,
                    "name": artifact.name,
                    "kind": artifact.kind,
                    "mime": artifact.mime,
                    "size": artifact.size,
                    "version": artifact.current_version,
                })
            })
            .collect();
        let count = artifacts.len();
        Ok(ToolOutput::new(json!({
            "artifacts": artifacts,
            "count": count,
            "truncated": truncated,
        })))
    }
}
