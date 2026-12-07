//! `project.read` (low): project metadata and instructions for the
//! execution's project (or an explicitly named one).

use std::sync::Arc;

use async_trait::async_trait;
use ishtar_core::ports::{
    ProjectRepository, Risk, ToolContext, ToolDescriptor, ToolError, ToolExecutor, ToolOutput,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::args::{decode, map_repo_error, parse_uuid};
use crate::builtins::descriptor;

pub struct ReadProjectTool {
    descriptor: ToolDescriptor,
    projects: Option<Arc<dyn ProjectRepository>>,
}

impl ReadProjectTool {
    pub fn new(projects: Option<Arc<dyn ProjectRepository>>) -> Self {
        Self {
            descriptor: descriptor(
                "project.read",
                "Read project",
                "Read project metadata and instructions for the execution's project (or the named project).",
                json!({
                    "type": "object",
                    "properties": {
                        "project_id": {"type": "string"}
                    },
                    "additionalProperties": false
                }),
                json!({
                    "type": "object",
                    "properties": {
                        "project_id": {"type": "string"},
                        "name": {"type": "string"},
                        "description": {"type": ["string", "null"]},
                        "instructions": {"type": "string"},
                        "status": {"type": "string"},
                        "created_at": {"type": "string"},
                        "updated_at": {"type": "string"}
                    },
                    "required": ["project_id", "name", "description", "instructions", "status", "created_at", "updated_at"],
                    "additionalProperties": false
                }),
                Risk::Low,
            ),
            projects,
        }
    }
}

#[derive(Deserialize)]
struct ReadArgs {
    #[serde(default)]
    project_id: Option<String>,
}

#[async_trait]
impl ToolExecutor for ReadProjectTool {
    fn descriptor(&self) -> &ToolDescriptor {
        &self.descriptor
    }

    async fn execute(&self, ctx: ToolContext, args: Value) -> Result<ToolOutput, ToolError> {
        let Some(projects) = &self.projects else {
            return Err(ToolError::Unavailable(
                "project repository is not wired".to_owned(),
            ));
        };
        let args: ReadArgs = decode(&args)?;
        let project_id = match &args.project_id {
            Some(raw) => parse_uuid(raw, "project_id")?,
            None => ctx.project_id.ok_or_else(|| {
                ToolError::InvalidArgs(
                    "project_id is required when the execution has no project".to_owned(),
                )
            })?,
        };
        let project = projects
            .get(project_id)
            .await
            .map_err(|error| map_repo_error("project_not_found", error))?
            .ok_or_else(|| ToolError::coded("project_not_found", "project not found"))?;
        Ok(ToolOutput::new(json!({
            "project_id": project.id,
            "name": project.name,
            "description": project.description,
            "instructions": project.instructions,
            "status": project.status.as_str(),
            "created_at": project.created_at,
            "updated_at": project.updated_at,
        })))
    }
}
