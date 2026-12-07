//! Tool execution port (AGT-02, ADR-002): the seam between ISHTAR's
//! control plane and the tools an agent may call during execution.
//!
//! ISHTAR owns the registry (Postgres `tools` projection + the in-code
//! built-ins in `ishtar-tools`), assignment (`agent_tools`), policy, and
//! approvals; OpenCode runs the inner model/tool loop. Tools registered
//! here are **not** permitted merely by existing: availability is
//! deny-by-default until an agent is assigned the tool and the
//! permission engine (AGT-05) allows the call. Approval-gated tools
//! (`memory.remember`, `filesystem.write`, `shell.exec`) additionally
//! refuse to run unless the caller asserts an exact-payload approval
//! via [`ToolContext::approval_granted`].

use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;
use uuid::Uuid;

use super::RepoError;
use super::memory::{MemoryError, RememberedFact, ScopeRef};

/// Risk level of a tool call. Stable strings stored in `tools.risk`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Risk {
    #[default]
    Low,
    Medium,
    High,
    Critical,
}

impl Risk {
    pub fn as_str(self) -> &'static str {
        match self {
            Risk::Low => "low",
            Risk::Medium => "medium",
            Risk::High => "high",
            Risk::Critical => "critical",
        }
    }

    /// Parse a stored risk string. Unknown values fall back to
    /// [`Risk::High`] so a corrupt/newer row fails closed (a stricter
    /// approval posture), never open.
    pub fn from_db(value: &str) -> Self {
        Self::parse(value).unwrap_or(Risk::High)
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "low" => Some(Risk::Low),
            "medium" => Some(Risk::Medium),
            "high" => Some(Risk::High),
            "critical" => Some(Risk::Critical),
            _ => None,
        }
    }
}

impl std::fmt::Display for Risk {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Serialize for Risk {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for Risk {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        Risk::parse(&value)
            .ok_or_else(|| serde::de::Error::custom(format!("unknown risk {value:?}")))
    }
}

/// The static contract of one tool: its stable key, human-facing
/// metadata, JSON Schema contracts for arguments and results, risk,
/// and execution timeout. Registry projection rows (the `tools`
/// table) add identity/`enabled`/`handler` around this shape; see
/// [`ToolRecord`].
#[derive(Clone, Debug, PartialEq)]
pub struct ToolDescriptor {
    /// Stable machine key, e.g. `artifact.create`.
    pub key: String,
    /// Human-facing name.
    pub name: String,
    /// What the tool does (shown to models/users; never a permission).
    pub description: String,
    /// JSON Schema every argument object must satisfy.
    pub input_schema: Value,
    /// JSON Schema every successful result must satisfy.
    pub output_schema: Value,
    pub risk: Risk,
    /// Per-call execution deadline.
    pub timeout: Duration,
}

impl ToolDescriptor {
    /// Timeout as persisted in `tools.timeout_ms`.
    pub fn timeout_ms(&self) -> u64 {
        u64::try_from(self.timeout.as_millis()).unwrap_or(u64::MAX)
    }
}

impl Serialize for ToolDescriptor {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut state = serializer.serialize_struct("ToolDescriptor", 7)?;
        state.serialize_field("key", &self.key)?;
        state.serialize_field("name", &self.name)?;
        state.serialize_field("description", &self.description)?;
        state.serialize_field("input_schema", &self.input_schema)?;
        state.serialize_field("output_schema", &self.output_schema)?;
        state.serialize_field("risk", &self.risk)?;
        state.serialize_field("timeout_ms", &self.timeout_ms())?;
        state.end()
    }
}

impl<'de> Deserialize<'de> for ToolDescriptor {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Raw {
            key: String,
            name: String,
            description: String,
            input_schema: Value,
            output_schema: Value,
            risk: Risk,
            timeout_ms: u64,
        }
        let raw = Raw::deserialize(deserializer)?;
        Ok(ToolDescriptor {
            key: raw.key,
            name: raw.name,
            description: raw.description,
            input_schema: raw.input_schema,
            output_schema: raw.output_schema,
            risk: raw.risk,
            timeout: Duration::from_millis(raw.timeout_ms),
        })
    }
}

/// Execution-scoped context for one tool call. Built by the execution
/// layer (AGT-03) from the verified execution token and the agent
/// assignment; tools must never widen it from arguments (e.g. a
/// `project_id` argument can never override [`Self::project_id`] for
/// workspace-scoped tools).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ToolContext {
    /// Agent performing the call, when execution-scoped.
    pub agent_id: Option<Uuid>,
    /// Task being executed, when applicable.
    pub task_id: Option<Uuid>,
    /// Execution attempt id, when applicable.
    pub execution_id: Option<Uuid>,
    /// Project the execution belongs to. Workspace- and
    /// project-scoped tools require this; they reject when absent.
    pub project_id: Option<Uuid>,
    /// Chat session the call originates from, when applicable.
    pub session_id: Option<Uuid>,
    /// Mem_Gods skill ids assigned to the executing agent version.
    /// `get_skill` refuses any id not in this list.
    pub assigned_skill_ids: Vec<i64>,
    /// True only when the permission/approval layer (AGT-05) has
    /// granted this exact call (exact-payload approval). Registration
    /// or assignment alone never sets this.
    pub approval_granted: bool,
    /// True only when the caller resolved that this tool is assigned
    /// to the executing agent **and** the assignment is enabled.
    /// Deny-by-default: the default is `false`, so `shell.exec`
    /// (which requires agent + instance enablement) stays disabled
    /// unless a caller deliberately asserts both.
    pub agent_tool_enabled: bool,
}

impl ToolContext {
    /// Context for one agent's execution, deny-by-default for
    /// approvals. `agent_tool_enabled` starts `true` here because the
    /// constructor is used by the execution layer *after* resolving
    /// the assignment for the specific tool being dispatched; direct
    /// callers that have not resolved assignment should use
    /// [`ToolContext::default`] and set fields explicitly.
    pub fn new(agent_id: Uuid) -> Self {
        Self {
            agent_id: Some(agent_id),
            agent_tool_enabled: true,
            ..Self::default()
        }
    }

    pub fn with_project(mut self, project_id: Uuid) -> Self {
        self.project_id = Some(project_id);
        self
    }

    pub fn with_task(mut self, task_id: Uuid) -> Self {
        self.task_id = Some(task_id);
        self
    }

    pub fn with_skills(mut self, skill_ids: Vec<i64>) -> Self {
        self.assigned_skill_ids = skill_ids;
        self
    }

    /// Assert an exact-payload approval was granted for this call.
    pub fn with_approval(mut self) -> Self {
        self.approval_granted = true;
        self
    }
}

/// Result of one tool execution. `truncated` marks that the producer
/// (or the registry output cap) cut the value down; the registry
/// flag is authoritative and survives re-validation.
#[derive(Clone, Debug, PartialEq)]
pub struct ToolOutput {
    pub value: Value,
    pub truncated: bool,
}

impl ToolOutput {
    pub fn new(value: Value) -> Self {
        Self {
            value,
            truncated: false,
        }
    }

    pub fn truncated(value: Value) -> Self {
        Self {
            value,
            truncated: true,
        }
    }
}

/// Errors returned by tool execution. `code()` is the stable machine
/// code persisted on tool-call records and shown to callers; messages
/// must never carry secrets or unbounded upstream payloads.
#[derive(Clone, Debug, thiserror::Error, PartialEq)]
pub enum ToolError {
    /// Registry lookup missed (no such tool key).
    #[error("tool not found: {0}")]
    NotFound(String),
    /// Arguments failed schema validation or tool-level checks.
    #[error("invalid arguments: {0}")]
    InvalidArgs(String),
    /// The tool needs an exact-payload human approval that has not
    /// been granted (AGT-05 owns granting).
    #[error("approval required for tool {0}")]
    ApprovalRequired(String),
    /// The tool is disabled (instance- and/or agent-level).
    #[error("tool disabled: {0}")]
    Disabled(String),
    /// A backing dependency is not wired/available (provider,
    /// memory, task store before AGT-04, …).
    #[error("tool unavailable: {0}")]
    Unavailable(String),
    /// Execution exceeded the descriptor timeout.
    #[error("tool timed out after {timeout_ms} ms")]
    Timeout {
        /// Descriptor deadline that expired, in milliseconds.
        timeout_ms: u64,
    },
    /// The tool produced output that violates its output schema.
    #[error("invalid tool output: {0}")]
    InvalidOutput(String),
    /// A fine-grained denial/failure with a stable code
    /// (`skill_not_assigned`, `ssrf_blocked`, …).
    #[error("{message}")]
    Coded {
        /// Stable machine code for this failure.
        code: String,
        /// Human-readable detail (sanitized, bounded).
        message: String,
    },
    /// Any other execution failure.
    #[error("tool failed: {0}")]
    Failed(String),
}

impl ToolError {
    pub fn code(&self) -> &str {
        match self {
            ToolError::NotFound(_) => "tool_not_found",
            ToolError::InvalidArgs(_) => "invalid_args",
            ToolError::ApprovalRequired(_) => "approval_required",
            ToolError::Disabled(_) => "tool_disabled",
            ToolError::Unavailable(_) => "tool_unavailable",
            ToolError::Timeout { .. } => "tool_timeout",
            ToolError::InvalidOutput(_) => "invalid_output",
            ToolError::Coded { code, .. } => code,
            ToolError::Failed(_) => "tool_failed",
        }
    }

    /// Build a fine-grained coded error.
    pub fn coded(code: &str, message: impl Into<String>) -> Self {
        ToolError::Coded {
            code: code.to_owned(),
            message: message.into(),
        }
    }
}

/// One executable tool. Implementations hold their descriptor and
/// their (port-only) dependencies; registration never grants
/// permission — the execution layer still enforces assignment and
/// policy per call.
#[async_trait]
pub trait ToolExecutor: Send + Sync {
    fn descriptor(&self) -> &ToolDescriptor;

    /// Whether a fresh registry projection row for this tool starts
    /// enabled. Built-ins default to enabled; `shell.exec` overrides
    /// to `false` (Phase 4 ships it disabled). Re-registration never
    /// flips an existing row's `enabled` (see `ToolRepository`).
    fn default_enabled(&self) -> bool {
        true
    }

    async fn execute(&self, ctx: ToolContext, args: Value) -> Result<ToolOutput, ToolError>;
}

/// One row of the `tools` registry projection: identity plus the
/// descriptor, the handler name (built-ins use their key), and the
/// instance-level `enabled` flag operators can toggle without
/// touching code.
#[derive(Clone, Debug, PartialEq)]
pub struct ToolRecord {
    pub id: Uuid,
    pub descriptor: ToolDescriptor,
    /// Handler identifier persisted in `tools.handler`.
    pub handler: String,
    /// Instance-level enable flag (projection only; executors like
    /// `shell.exec` enforce their own gates regardless).
    pub enabled: bool,
    pub created_at: chrono::DateTime<chrono::Utc>,
}

impl ToolRecord {
    pub fn key(&self) -> &str {
        &self.descriptor.key
    }
}

/// Input to upsert one registry projection row. `enabled` applies
/// only on first insert; conflicts on `key` preserve the stored
/// `enabled` (registration does not own the operator toggle) and
/// never delete `agent_tools` assignments.
#[derive(Clone, Debug, PartialEq)]
pub struct NewToolRecord {
    pub descriptor: ToolDescriptor,
    /// Handler identifier (`tools.handler`).
    pub handler: String,
    /// Initial `enabled` value for a brand-new row.
    pub enabled: bool,
}

/// One `agent_tools` assignment joined with its tool key.
#[derive(Clone, Debug, PartialEq)]
pub struct AgentToolAssignment {
    pub agent_id: Uuid,
    pub tool_id: Uuid,
    pub tool_key: String,
    /// Per-agent tool configuration (`agent_tools.config`).
    pub config: Value,
    /// Whether this assignment is enabled for the agent.
    pub enabled: bool,
}

/// Persistence port for the tool registry projection and agent tool
/// assignments. The in-code registry (`ishtar-tools`) is the source
/// of tool behaviour; these rows exist for UI/assignment (AGT-07)
/// and the execution gate (AGT-03).
#[async_trait]
pub trait ToolRepository: Send + Sync {
    /// Insert or refresh one projection row by key. Refresh updates
    /// name/description/schemas/risk/handler/timeout but preserves
    /// `id`, `created_at`, and the stored `enabled` flag.
    async fn upsert(&self, new: NewToolRecord) -> Result<ToolRecord, RepoError>;

    /// List projection rows (key order), optionally only enabled ones.
    async fn list(&self, enabled_only: bool) -> Result<Vec<ToolRecord>, RepoError>;

    /// Fetch one projection row by stable key.
    async fn find_by_key(&self, key: &str) -> Result<Option<ToolRecord>, RepoError>;

    /// Toggle the instance-level flag for one tool.
    async fn set_enabled(&self, key: &str, enabled: bool) -> Result<ToolRecord, RepoError>;

    /// Assign (or re-assign/update config for) a tool to an agent.
    async fn assign(
        &self,
        agent_id: Uuid,
        tool_id: Uuid,
        config: Value,
        enabled: bool,
    ) -> Result<AgentToolAssignment, RepoError>;

    /// Remove an assignment. Returns whether a row was removed.
    async fn unassign(&self, agent_id: Uuid, tool_id: Uuid) -> Result<bool, RepoError>;

    /// List one agent's assignments (tool-key order).
    async fn list_agent_tools(&self, agent_id: Uuid)
    -> Result<Vec<AgentToolAssignment>, RepoError>;

    /// Fetch one agent's assignment for a tool key, when present.
    async fn agent_tool(
        &self,
        agent_id: Uuid,
        tool_key: &str,
    ) -> Result<Option<AgentToolAssignment>, RepoError>;
}

/// One web-search hit as returned by a [`WebSearchProvider`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WebSearchResult {
    pub title: String,
    pub url: String,
    pub snippet: String,
}

/// Web search port for the `web.search` tool. There is **no**
/// verified OpenCode web-search method on `ModelGateway` (checked
/// AGT-02), so results come only through this injected provider;
/// the shipped default is an explicitly unavailable provider rather
/// than an invented backend or a scraper.
#[async_trait]
pub trait WebSearchProvider: Send + Sync {
    async fn search(&self, query: &str, limit: usize) -> Result<Vec<WebSearchResult>, String>;
}

/// Response of one non-redirect-following HTTP GET (see
/// [`WebFetcher`]). `headers` is lower-cased name/value pairs.
#[derive(Clone, Debug, PartialEq)]
pub struct FetchResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    /// Body bytes, already capped by the fetcher (2 MiB for
    /// `web.fetch`); `truncated` marks a capped body.
    pub body: Vec<u8>,
    pub truncated: bool,
}

/// Single-request HTTP fetch port for `web.fetch`. Implementations
/// must not follow redirects themselves: the tool re-validates every
/// redirect hop against its SSRF guard before the next request.
#[async_trait]
pub trait WebFetcher: Send + Sync {
    async fn get(&self, url: &str) -> Result<FetchResponse, String>;
}

/// Snapshot of a task's outer-lifecycle status for `task.status`.
#[derive(Clone, Debug, PartialEq)]
pub struct TaskStatusSnapshot {
    pub task_id: Uuid,
    /// Outer status string (AGT-04 owns the enum; carried verbatim).
    pub status: String,
    /// Owning agent, when known. The tool refuses snapshots whose
    /// owner differs from the executing agent.
    pub agent_id: Option<Uuid>,
    pub project_id: Option<Uuid>,
}

/// Task status port for the `task.status` tool. The `tasks` table
/// lands in AGT-04, so AGT-02 ships an unavailable implementation;
/// AGT-04 wires the real store-backed port without changing the
/// tool.
#[async_trait]
pub trait TaskStatusPort: Send + Sync {
    async fn task_status(
        &self,
        task_id: Uuid,
        agent_id: Option<Uuid>,
    ) -> Result<Option<TaskStatusSnapshot>, String>;
}

/// Approval-attested memory write port for the `memory.remember`
/// tool. Implementations must route through the audited MEM-05
/// write path (correction + audit + event + idempotency), never
/// write Mem_Gods directly; the tool only calls this after the
/// approval layer grants the exact call.
#[async_trait]
pub trait ApprovedMemoryWriter: Send + Sync {
    async fn remember_approved(
        &self,
        scope: ScopeRef,
        statement: &str,
        kind: &str,
        source: &str,
        idempotency_key: &str,
    ) -> Result<RememberedFact, MemoryError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn risk_round_trips_and_unknown_fails_closed() {
        for (text, risk) in [
            ("low", Risk::Low),
            ("medium", Risk::Medium),
            ("high", Risk::High),
            ("critical", Risk::Critical),
        ] {
            assert_eq!(Risk::parse(text), Some(risk));
            assert_eq!(risk.as_str(), text);
            assert_eq!(serde_json::to_value(risk).unwrap(), serde_json::json!(text));
        }
        assert_eq!(Risk::parse("bogus"), None);
        assert_eq!(Risk::from_db("bogus"), Risk::High);
    }

    #[test]
    fn descriptor_serializes_timeout_as_ms() {
        let descriptor = ToolDescriptor {
            key: "web.fetch".to_owned(),
            name: "Web fetch".to_owned(),
            description: "Fetch".to_owned(),
            input_schema: serde_json::json!({"type": "object"}),
            output_schema: serde_json::json!({"type": "object"}),
            risk: Risk::Medium,
            timeout: Duration::from_millis(12_500),
        };
        let value = serde_json::to_value(&descriptor).unwrap();
        assert_eq!(value["timeout_ms"], 12_500);
        let parsed: ToolDescriptor = serde_json::from_value(value).unwrap();
        assert_eq!(parsed, descriptor);
    }

    #[test]
    fn context_defaults_are_deny_by_default() {
        let ctx = ToolContext::default();
        assert!(!ctx.approval_granted);
        assert!(!ctx.agent_tool_enabled);
        assert!(ctx.project_id.is_none());
        let agent = Uuid::now_v7();
        let ctx = ToolContext::new(agent).with_project(Uuid::now_v7());
        assert_eq!(ctx.agent_id, Some(agent));
        assert!(ctx.agent_tool_enabled);
        assert!(!ctx.approval_granted);
    }

    #[test]
    fn error_codes_are_stable() {
        assert_eq!(ToolError::NotFound("x".into()).code(), "tool_not_found");
        assert_eq!(ToolError::InvalidArgs("x".into()).code(), "invalid_args");
        assert_eq!(
            ToolError::ApprovalRequired("shell.exec".into()).code(),
            "approval_required"
        );
        assert_eq!(ToolError::Disabled("x".into()).code(), "tool_disabled");
        assert_eq!(
            ToolError::Unavailable("x".into()).code(),
            "tool_unavailable"
        );
        assert_eq!(ToolError::Timeout { timeout_ms: 5 }.code(), "tool_timeout");
        assert_eq!(
            ToolError::InvalidOutput("x".into()).code(),
            "invalid_output"
        );
        assert_eq!(
            ToolError::coded("ssrf_blocked", "no").code(),
            "ssrf_blocked"
        );
        assert_eq!(ToolError::Failed("x".into()).code(), "tool_failed");
    }
}
