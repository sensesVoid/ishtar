//! `task.status` (low): status of a task the agent owns. The
//! `tasks` table lands in AGT-04, so the shipped port is
//! [`UnavailableTaskStatusPort`]; AGT-04 wires the real store-backed
//! implementation against [`TaskStatusPort`] without changing this
//! tool. Ownership is double-checked here: a snapshot whose owner
//! differs from the executing agent is refused.

use std::sync::Arc;

use async_trait::async_trait;
use ishtar_core::ports::{
    Risk, TaskStatusPort, ToolContext, ToolDescriptor, ToolError, ToolExecutor, ToolOutput,
};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::args::{bound, decode, parse_uuid};
use crate::builtins::descriptor;

/// AGT-02 placeholder port: deliberately unavailable (no `tasks`
/// table until AGT-04) rather than a fabricated status source.
pub struct UnavailableTaskStatusPort;

#[async_trait]
impl TaskStatusPort for UnavailableTaskStatusPort {
    async fn task_status(
        &self,
        _task_id: Uuid,
        _agent_id: Option<Uuid>,
    ) -> Result<Option<ishtar_core::ports::TaskStatusSnapshot>, String> {
        Err("task status becomes available with the AGT-04 task store".to_owned())
    }
}

pub struct TaskStatusTool {
    descriptor: ToolDescriptor,
    tasks: Arc<dyn TaskStatusPort>,
}

impl TaskStatusTool {
    pub fn new(tasks: Arc<dyn TaskStatusPort>) -> Self {
        Self {
            descriptor: descriptor(
                "task.status",
                "Task status",
                "Read the status of a task owned by the executing agent.",
                json!({
                    "type": "object",
                    "properties": {
                        "task_id": {"type": "string"}
                    },
                    "additionalProperties": false
                }),
                json!({
                    "type": "object",
                    "properties": {
                        "task_id": {"type": "string"},
                        "status": {"type": "string"},
                        "agent_id": {"type": ["string", "null"]},
                        "project_id": {"type": ["string", "null"]}
                    },
                    "required": ["task_id", "status", "agent_id", "project_id"],
                    "additionalProperties": false
                }),
                Risk::Low,
            ),
            tasks,
        }
    }
}

#[derive(Deserialize)]
struct StatusArgs {
    #[serde(default)]
    task_id: Option<String>,
}

#[async_trait]
impl ToolExecutor for TaskStatusTool {
    fn descriptor(&self) -> &ToolDescriptor {
        &self.descriptor
    }

    async fn execute(&self, ctx: ToolContext, args: Value) -> Result<ToolOutput, ToolError> {
        let args: StatusArgs = decode(&args)?;
        let task_id = match &args.task_id {
            Some(raw) => parse_uuid(raw, "task_id")?,
            None => ctx.task_id.ok_or_else(|| {
                ToolError::InvalidArgs(
                    "task_id is required when the execution has no task".to_owned(),
                )
            })?,
        };
        let snapshot = self
            .tasks
            .task_status(task_id, ctx.agent_id)
            .await
            .map_err(|error| ToolError::Unavailable(bound(error)))?
            .ok_or_else(|| ToolError::coded("task_not_found", "task not found"))?;
        if let (Some(owner), Some(agent)) = (snapshot.agent_id, ctx.agent_id)
            && owner != agent
        {
            return Err(ToolError::coded(
                "task_not_owned",
                "task belongs to a different agent",
            ));
        }
        Ok(ToolOutput::new(json!({
            "task_id": snapshot.task_id,
            "status": snapshot.status,
            "agent_id": snapshot.agent_id,
            "project_id": snapshot.project_id,
        })))
    }
}
