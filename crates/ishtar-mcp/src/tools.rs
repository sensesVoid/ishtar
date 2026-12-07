//! The ISHTAR MCP tool gate (AGT-03): execution-token verification,
//! agent-assignment enforcement, and dispatch into the AGT-02 registry.
//!
//! `tools/list` visibility is **not** security (the plan is explicit):
//! the model can attempt any catalog tool, so every `tools/call` is
//! gated here, in this order:
//!
//! 1. `_execution_token` is extracted and verified **before** anything
//!    else — before tool lookup, before schema validation, before the
//!    executor sees arguments. Bad or expired tokens are `unauthorized`.
//! 2. The token is stripped from the arguments; it never reaches schema
//!    validation, the executor, audit records, or tool-call persistence.
//! 3. Assignment: the token's agent must have an enabled `agent_tools`
//!    row for the tool (`tool_not_assigned` otherwise), and the agent
//!    itself must exist and be `active` when an agent repository is
//!    wired.
//! 4. High/critical-risk tools are refused with `approval_required`
//!    before execution. AGT-05 owns the permission engine and exact-
//!    payload approvals; until it lands, deny-by-default is the safe
//!    posture (approval-gated *built-ins* additionally self-check
//!    `approval_granted=false`, so medium-risk tools that require
//!    approval still refuse inside the executor).
//! 5. Dispatch through [`ToolRegistry::execute`] (schema-validated)
//!    with a deny-by-default [`ToolContext`] built from the verified
//!    claims — project, assigned skills, and ids come from the signed
//!    token / agent row, never from model arguments.

use std::sync::Arc;

use chrono::Utc;
use ishtar_core::ports::{
    AgentRepository, Risk, ToolContext, ToolDescriptor, ToolError, ToolOutput, ToolRepository,
};
use ishtar_tools::ToolRegistry;
use serde_json::Value;

use crate::token::{ExecutionClaims, TokenSigner};

/// Argument the model must include on every ISHTAR MCP tool call.
pub const EXECUTION_TOKEN_ARG: &str = "_execution_token";

/// A gate rejection with the stable code MCP callers see.
#[derive(Clone, Debug, PartialEq)]
pub struct GateError {
    pub code: String,
    pub message: String,
}

impl GateError {
    fn new(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: code.to_owned(),
            message: message.into(),
        }
    }

    /// Structured payload for the MCP error result (never contains the
    /// token or the raw arguments).
    pub fn to_value(&self) -> Value {
        serde_json::json!({ "code": self.code, "message": self.message, "error": self.code })
    }
}

impl std::fmt::Display for GateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for GateError {}

/// The execution gate behind the MCP server. Cheap to clone shares.
#[derive(Clone)]
pub struct McpToolGateway {
    registry: Arc<ToolRegistry>,
    repo: Arc<dyn ToolRepository>,
    agents: Option<Arc<dyn AgentRepository>>,
    signer: TokenSigner,
}

impl McpToolGateway {
    pub fn new(
        registry: Arc<ToolRegistry>,
        repo: Arc<dyn ToolRepository>,
        signer: TokenSigner,
    ) -> Self {
        Self {
            registry,
            repo,
            agents: None,
            signer,
        }
    }

    /// Wire the agent repository: calls re-check that the token's agent
    /// still exists and is `active`, and `get_skill` receives the
    /// agent's currently assigned skill ids from that row.
    pub fn with_agents(mut self, agents: Arc<dyn AgentRepository>) -> Self {
        self.agents = Some(agents);
        self
    }

    /// The full registered catalog (descriptors as stored in the
    /// registry — un-augmented; the MCP layer adds `_execution_token`
    /// to the presented schemas).
    pub fn catalog(&self) -> Vec<ToolDescriptor> {
        self.registry.list().iter().map(|d| (*d).clone()).collect()
    }

    /// Verify an execution token string at the current time.
    pub fn verify_token(&self, token: &str) -> Result<ExecutionClaims, GateError> {
        self.signer
            .verify(token, Utc::now().timestamp())
            .map_err(|error| GateError::new(error.code(), error.to_string()))
    }

    /// Verify `token` at an explicit instant (tests/clock seams).
    pub fn verify_token_at(
        &self,
        token: &str,
        now_unix: i64,
    ) -> Result<ExecutionClaims, GateError> {
        self.signer
            .verify(token, now_unix)
            .map_err(|error| GateError::new(error.code(), error.to_string()))
    }

    /// Dispatch one MCP `tools/call` at the current time.
    pub async fn call_tool(&self, name: &str, args: Value) -> Result<ToolOutput, GateError> {
        self.call_tool_at(name, args, Utc::now().timestamp()).await
    }

    /// Dispatch one MCP `tools/call` at an explicit instant.
    pub async fn call_tool_at(
        &self,
        name: &str,
        args: Value,
        now_unix: i64,
    ) -> Result<ToolOutput, GateError> {
        // 1+2. Token first, stripped before anything downstream sees args.
        let (claims, args) = authenticate(name, args, &self.signer, now_unix)?;

        // 3. Assignment + agent state.
        let assignment = self
            .repo
            .agent_tool(claims.agent_id, name)
            .await
            .map_err(|_| GateError::new("tool_unavailable", "assignment lookup failed"))?;
        let Some(assignment) = assignment.filter(|a| a.enabled) else {
            return Err(GateError::new(
                "tool_not_assigned",
                "tool is not assigned to this agent",
            ));
        };
        let _ = assignment;

        let descriptor = self
            .registry
            .find(name)
            .ok_or_else(|| GateError::new("tool_not_found", "tool is not registered"))?
            .clone();

        let mut assigned_skill_ids: Vec<i64> = Vec::new();
        if let Some(agents) = &self.agents {
            let agent = agents
                .get(claims.agent_id)
                .await
                .map_err(|_| GateError::new("tool_unavailable", "agent lookup failed"))?
                .ok_or_else(|| GateError::new("tool_not_assigned", "agent not found"))?;
            if agent.status != ishtar_domain::agent::AgentStatus::Active {
                return Err(GateError::new("agent_not_active", "agent is not active"));
            }
            assigned_skill_ids = agent.skill_ids.clone();
        }

        // 4. Restricted operations fail closed until AGT-05's policy
        // engine + exact-payload approvals decide them.
        if matches!(descriptor.risk, Risk::High | Risk::Critical) {
            return Err(GateError::new(
                "approval_required",
                "tool requires approval",
            ));
        }

        // 5. Deny-by-default execution context from verified claims.
        let ctx = ToolContext {
            agent_id: Some(claims.agent_id),
            task_id: Some(claims.task_id),
            execution_id: Some(claims.execution_id),
            project_id: claims.project_id,
            assigned_skill_ids,
            approval_granted: false,
            agent_tool_enabled: true,
            ..ToolContext::default()
        };
        self.registry
            .execute(name, ctx, args)
            .await
            .map_err(|error| gate_error_from_tool(name, error))
    }
}

impl std::fmt::Debug for McpToolGateway {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpToolGateway").finish_non_exhaustive()
    }
}

/// Step 1+2 of the gate: authenticate the call from its arguments.
///
/// Returns the verified claims and the arguments with
/// `_execution_token` removed. Runs before tool lookup and before any
/// schema validation, so a bad token can never be masked by (or probe)
/// argument handling; the token also never reaches the executor.
pub fn authenticate(
    _tool_name: &str,
    args: Value,
    signer: &TokenSigner,
    now_unix: i64,
) -> Result<(ExecutionClaims, Value), GateError> {
    let unauthorized = |message: &str| GateError::new("unauthorized", message.to_owned());
    let mut object = match args {
        Value::Object(object) => object,
        _ => return Err(unauthorized("missing execution token")),
    };
    let Some(Value::String(token)) = object.remove(EXECUTION_TOKEN_ARG) else {
        return Err(unauthorized("missing execution token"));
    };
    let claims = signer
        .verify(&token, now_unix)
        .map_err(|error| unauthorized(&error.to_string()))?;
    Ok((claims, Value::Object(object)))
}

fn gate_error_from_tool(key: &str, error: ToolError) -> GateError {
    // ToolError messages are bounded and secret-free by contract
    // (AGT-02); the code is the stable surface.
    let _ = key;
    GateError::new(error.code(), error.to_string())
}

#[cfg(test)]
mod tests {
    use uuid::Uuid;

    use super::*;

    #[test]
    fn authenticate_strips_token_before_anything_else() {
        let signer = TokenSigner::new(b"k");
        let claims = ExecutionClaims {
            execution_id: Uuid::now_v7(),
            task_id: Uuid::now_v7(),
            agent_id: Uuid::now_v7(),
            project_id: None,
            exp: 2_000,
        };
        let token = signer.sign(&claims);
        let args = serde_json::json!({ EXECUTION_TOKEN_ARG: token, "skill_id": 7 });
        let (verified, stripped) = authenticate("get_skill", args, &signer, 1_000).unwrap();
        assert_eq!(verified, claims);
        assert_eq!(stripped, serde_json::json!({ "skill_id": 7 }));
        assert!(!stripped.to_string().contains(EXECUTION_TOKEN_ARG));
    }

    #[test]
    fn authenticate_rejects_missing_bad_and_expired_tokens_as_unauthorized() {
        let signer = TokenSigner::new(b"k");
        for args in [
            serde_json::json!({}),
            serde_json::json!({ EXECUTION_TOKEN_ARG: "junk" }),
            serde_json::json!({ EXECUTION_TOKEN_ARG: 42 }),
            serde_json::json!([]),
        ] {
            let error = authenticate("x", args, &signer, 0).unwrap_err();
            assert_eq!(error.code, "unauthorized");
        }
        let expired = signer.sign(&ExecutionClaims {
            execution_id: Uuid::now_v7(),
            task_id: Uuid::now_v7(),
            agent_id: Uuid::now_v7(),
            project_id: None,
            exp: 10,
        });
        let error = authenticate(
            "x",
            serde_json::json!({ EXECUTION_TOKEN_ARG: expired }),
            &signer,
            10,
        )
        .unwrap_err();
        assert_eq!(error.code, "unauthorized");
    }
}
