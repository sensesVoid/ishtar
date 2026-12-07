//! `memory.search` (low) and `memory.remember` (medium,
//! approval-gated). Reads go through the read-only `MemoryPort`;
//! writes go only through [`ApprovedMemoryWriter`], whose production
//! implementation ([`AuditedMemoryRemember`]) routes through the
//! audited MEM-05 `MemoryAdminService` — never the sidecar directly.

use std::sync::Arc;

use async_trait::async_trait;
use ishtar_core::ports::{
    ApprovedMemoryWriter, MemoryError, MemoryPort, Risk, ToolContext, ToolDescriptor, ToolError,
    ToolExecutor, ToolOutput,
};
use ishtar_core::services::{MemoryAdminError, MemoryAdminService, RememberMemoryRequest};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::args::{decode, memory_scope};
use crate::builtins::descriptor;

/// Maximum `memory.search` hits per call.
pub const MAX_MEMORY_SEARCH_LIMIT: u64 = 20;
/// Maximum `memory.remember` statement length (mirrors MEM-05).
pub const MAX_MEMORY_STATEMENT_CHARS: usize = 2_000;

// ---------------------------------------------------------------------
// memory.search
// ---------------------------------------------------------------------

pub struct SearchTool {
    descriptor: ToolDescriptor,
    memory: Option<Arc<dyn MemoryPort>>,
}

impl SearchTool {
    pub fn new(memory: Option<Arc<dyn MemoryPort>>) -> Self {
        Self {
            descriptor: descriptor(
                "memory.search",
                "Search memory",
                "Recall/search Mem_Gods memory for the agent scope (execution project by default, or global when requested).",
                json!({
                    "type": "object",
                    "properties": {
                        "query": {"type": "string", "minLength": 1, "maxLength": 2000},
                        "limit": {"type": "integer", "minimum": 1, "maximum": MAX_MEMORY_SEARCH_LIMIT},
                        "scope": {"type": "string", "enum": ["global", "project"]}
                    },
                    "required": ["query"],
                    "additionalProperties": false
                }),
                json!({
                    "type": "object",
                    "properties": {
                        "scope": {"type": "string"},
                        "items": {
                            "type": "array",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "kind": {"type": "string"},
                                    "id": {"type": "integer"},
                                    "text": {"type": "string"},
                                    "statement": {"type": "string"},
                                    "score": {"type": "number"},
                                    "scope": {"type": "string"}
                                },
                                "required": ["kind", "id", "text", "score", "scope"],
                                "additionalProperties": false
                            }
                        },
                        "count": {"type": "integer", "minimum": 0}
                    },
                    "required": ["scope", "items", "count"],
                    "additionalProperties": false
                }),
                Risk::Low,
            ),
            memory,
        }
    }
}

#[derive(Deserialize)]
struct SearchArgs {
    query: String,
    #[serde(default)]
    limit: Option<u64>,
    #[serde(default)]
    scope: Option<String>,
}

#[async_trait]
impl ToolExecutor for SearchTool {
    fn descriptor(&self) -> &ToolDescriptor {
        &self.descriptor
    }

    async fn execute(&self, ctx: ToolContext, args: Value) -> Result<ToolOutput, ToolError> {
        let Some(memory) = &self.memory else {
            return Err(ToolError::Unavailable("memory is not wired".to_owned()));
        };
        let args: SearchArgs = decode(&args)?;
        let scope = memory_scope(args.scope.as_deref(), ctx.project_id)?;
        let limit = args.limit.unwrap_or(10).min(MAX_MEMORY_SEARCH_LIMIT);
        let items = memory
            .search(scope, &args.query, limit)
            .await
            .map_err(map_memory_error)?;
        let items: Vec<Value> = items
            .into_iter()
            .map(|item| {
                let mut object = json!({
                    "kind": item.kind,
                    "id": item.id,
                    "text": item.text,
                    "score": item.score,
                    "scope": item.scope,
                });
                if let Some(statement) = item.statement {
                    object["statement"] = json!(statement);
                }
                object
            })
            .collect();
        let count = items.len();
        Ok(ToolOutput::new(json!({
            "scope": scope.label(),
            "items": items,
            "count": count,
        })))
    }
}

// ---------------------------------------------------------------------
// memory.remember
// ---------------------------------------------------------------------

pub struct RememberTool {
    descriptor: ToolDescriptor,
    writer: Option<Arc<dyn ApprovedMemoryWriter>>,
}

impl RememberTool {
    pub fn new(writer: Option<Arc<dyn ApprovedMemoryWriter>>) -> Self {
        Self {
            descriptor: descriptor(
                "memory.remember",
                "Remember fact",
                "Write a human-approved fact to Mem_Gods (audited MEM-05 path). Refuses without an exact-payload approval.",
                json!({
                    "type": "object",
                    "properties": {
                        "statement": {"type": "string", "minLength": 1, "maxLength": MAX_MEMORY_STATEMENT_CHARS},
                        "kind": {"type": "string", "maxLength": 64},
                        "scope": {"type": "string", "enum": ["global", "project"]}
                    },
                    "required": ["statement"],
                    "additionalProperties": false
                }),
                json!({
                    "type": "object",
                    "properties": {
                        "fact_id": {"type": "integer"},
                        "scope": {"type": "string"},
                        "kind": {"type": "string"},
                        "created": {"type": "boolean"}
                    },
                    "required": ["fact_id", "scope", "kind", "created"],
                    "additionalProperties": false
                }),
                Risk::Medium,
            ),
            writer,
        }
    }
}

#[derive(Deserialize)]
struct RememberArgs {
    statement: String,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    scope: Option<String>,
}

#[async_trait]
impl ToolExecutor for RememberTool {
    fn descriptor(&self) -> &ToolDescriptor {
        &self.descriptor
    }

    async fn execute(&self, ctx: ToolContext, args: Value) -> Result<ToolOutput, ToolError> {
        // Approval gate first: an unapproved call must not touch the
        // writer (or even resolve scope/wiring) at all.
        if !ctx.approval_granted {
            return Err(ToolError::ApprovalRequired("memory.remember".to_owned()));
        }
        let Some(writer) = &self.writer else {
            return Err(ToolError::Unavailable(
                "audited memory writer is not wired".to_owned(),
            ));
        };
        let args: RememberArgs = decode(&args)?;
        let scope = memory_scope(args.scope.as_deref(), ctx.project_id)?;
        let kind = args
            .kind
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or("fact")
            .to_owned();
        let source = ctx
            .agent_id
            .map_or_else(|| "agent".to_owned(), |id| format!("agent:{id}"));
        // Deterministic idempotency key: replaying the same approved
        // call (same execution + statement) replays the MEM-05 record
        // instead of duplicating the fact.
        let key_material = format!(
            "{}|{:?}|{:?}|{}|{}|{}",
            source,
            ctx.task_id,
            ctx.execution_id,
            scope.label(),
            kind,
            args.statement
        );
        let digest = Sha256::digest(key_material.as_bytes());
        let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
        let idempotency_key = format!("tool.memory.remember:{hex}");
        let remembered = writer
            .remember_approved(scope, &args.statement, &kind, &source, &idempotency_key)
            .await
            .map_err(map_memory_error)?;
        Ok(ToolOutput::new(json!({
            "fact_id": remembered.item.id,
            "scope": remembered.item.scope,
            "kind": remembered.item.kind,
            "created": remembered.created,
        })))
    }
}

/// Production [`ApprovedMemoryWriter`]: an approved agent fact is
/// written through the audited MEM-05 service as the local user (the
/// human approval is the authority; the agent id is recorded in the
/// reason/source, never as the actor — MEM-05 rejects agent actors
/// on its HTTP path by design).
#[derive(Clone)]
pub struct AuditedMemoryRemember {
    service: MemoryAdminService,
}

impl AuditedMemoryRemember {
    pub fn new(service: MemoryAdminService) -> Self {
        Self { service }
    }
}

#[async_trait]
impl ApprovedMemoryWriter for AuditedMemoryRemember {
    async fn remember_approved(
        &self,
        scope: ishtar_core::ports::ScopeRef,
        statement: &str,
        kind: &str,
        source: &str,
        idempotency_key: &str,
    ) -> Result<ishtar_core::ports::RememberedFact, MemoryError> {
        let outcome = self
            .service
            .remember(RememberMemoryRequest {
                scope,
                statement: statement.to_owned(),
                kind: Some(kind.to_owned()),
                reason: format!("approved agent memory write ({source})"),
                actor: None,
                idempotency_key: idempotency_key.to_owned(),
            })
            .await
            .map_err(|error| match error {
                MemoryAdminError::SecretDetected(class) => MemoryError::SecretDetected(class),
                MemoryAdminError::Validation(message)
                | MemoryAdminError::ScopeNotWritable(message) => {
                    MemoryError::InvalidParams(message)
                }
                MemoryAdminError::NotFound(message) => MemoryError::NotFound(message),
                MemoryAdminError::IdempotencyConflict => {
                    MemoryError::InvalidParams("idempotency conflict".to_owned())
                }
                MemoryAdminError::AgentActorRejected => {
                    MemoryError::InvalidParams("agent actor rejected".to_owned())
                }
                MemoryAdminError::MemoryWriteFailed(message) => MemoryError::Unavailable(message),
                MemoryAdminError::FactRetired(message)
                | MemoryAdminError::FactNotRetired(message) => MemoryError::InvalidParams(message),
                MemoryAdminError::Repo(_) => {
                    MemoryError::Storage("memory write bookkeeping failed".to_owned())
                }
            })?;
        Ok(ishtar_core::ports::RememberedFact {
            item: outcome.item,
            created: outcome.created,
        })
    }
}

pub(crate) fn map_memory_error(error: MemoryError) -> ToolError {
    match &error {
        MemoryError::Unavailable(_) | MemoryError::Timeout { .. } => {
            ToolError::Unavailable(error.code().to_owned())
        }
        MemoryError::SecretDetected(class) => {
            ToolError::coded("secret_detected", format!("secret detected ({class})"))
        }
        MemoryError::NotFound(_) => ToolError::coded("memory_not_found", error.to_string()),
        _ => ToolError::Failed(crate::args::bound(error.to_string())),
    }
}
