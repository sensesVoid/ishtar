//! `get_skill` (low): the only way an agent obtains a skill body.
//! Checks the id is in the execution's assigned `skill_ids` before
//! loading anything, and refuses retired skills (their bodies are
//! never exposed). The body is returned as data in the tool result;
//! it is never placed in inventories, prompts, or the registry.

use std::sync::Arc;

use async_trait::async_trait;
use ishtar_core::ports::{
    Risk, SkillLookup, SkillRepository, ToolContext, ToolDescriptor, ToolError, ToolExecutor,
    ToolOutput,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::args::decode;
use crate::builtins::descriptor;

pub struct GetSkillTool {
    descriptor: ToolDescriptor,
    skills: Option<Arc<dyn SkillRepository>>,
}

impl GetSkillTool {
    pub fn new(skills: Option<Arc<dyn SkillRepository>>) -> Self {
        Self {
            descriptor: descriptor(
                "get_skill",
                "Get skill",
                "Load the body of an assigned Mem_Gods skill. Unassigned and retired skills are refused.",
                json!({
                    "type": "object",
                    "properties": {
                        "skill_id": {"type": "integer"}
                    },
                    "required": ["skill_id"],
                    "additionalProperties": false
                }),
                json!({
                    "type": "object",
                    "properties": {
                        "skill_id": {"type": "integer"},
                        "name": {"type": "string"},
                        "body": {"type": "string"},
                        "version": {"type": "integer"},
                        "trigger_keys": {"type": "array", "items": {"type": "string"}},
                        "pattern": {"type": ["string", "null"]}
                    },
                    "required": ["skill_id", "name", "body", "version", "trigger_keys", "pattern"],
                    "additionalProperties": false
                }),
                Risk::Low,
            ),
            skills,
        }
    }
}

#[derive(Deserialize)]
struct GetSkillArgs {
    skill_id: i64,
}

#[async_trait]
impl ToolExecutor for GetSkillTool {
    fn descriptor(&self) -> &ToolDescriptor {
        &self.descriptor
    }

    async fn execute(&self, ctx: ToolContext, args: Value) -> Result<ToolOutput, ToolError> {
        let args: GetSkillArgs = decode(&args)?;
        // Assignment check first: an unassigned id must not even
        // load (and must not confirm whether such a skill exists).
        if !ctx.assigned_skill_ids.contains(&args.skill_id) {
            return Err(ToolError::coded(
                "skill_not_assigned",
                "skill is not assigned to this agent",
            ));
        }
        let Some(skills) = &self.skills else {
            return Err(ToolError::Unavailable(
                "skill repository is not wired".to_owned(),
            ));
        };
        match skills.lookup(args.skill_id).await {
            Ok(SkillLookup::Active(detail)) => Ok(ToolOutput::new(json!({
                "skill_id": detail.id,
                "name": detail.name,
                "body": detail.body,
                "version": detail.version,
                "trigger_keys": detail.trigger_keys,
                "pattern": detail.pattern,
            }))),
            Ok(SkillLookup::Retired) => Err(ToolError::coded("skill_retired", "skill is retired")),
            Ok(SkillLookup::Missing) => Err(ToolError::coded("skill_not_found", "skill not found")),
            Err(error) if error.is_unavailable() => {
                Err(ToolError::Unavailable("memory unavailable".to_owned()))
            }
            Err(_) => Err(ToolError::Failed("skill lookup failed".to_owned())),
        }
    }
}
