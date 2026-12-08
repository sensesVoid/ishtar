//! Approval persistence port (AGT-05): exact-payload approvals,
//! atomic decisions, replay safety, audit + `approval.*` events.
//!
//! Payloads are scrubbed of `_execution_token` before persistence or
//! event emission; no secrets are logged. `payload_hash` binds
//! `{agent_id, task_id, tool, args, target}` canonical JSON (see
//! [`crate::permission::payload_hash`]).

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use super::RepoError;
use super::Risk;

/// Approval lifecycle status (checkpoint statuses; no `approve_always`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalStatus {
    #[default]
    Pending,
    Approved,
    Rejected,
    Expired,
}

impl ApprovalStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            ApprovalStatus::Pending => "pending",
            ApprovalStatus::Approved => "approved",
            ApprovalStatus::Rejected => "rejected",
            ApprovalStatus::Expired => "expired",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "pending" => Some(ApprovalStatus::Pending),
            "approved" => Some(ApprovalStatus::Approved),
            "rejected" => Some(ApprovalStatus::Rejected),
            "expired" => Some(ApprovalStatus::Expired),
            _ => None,
        }
    }
}

/// Human decision on one pending approval. `approve_always` is
/// deliberately not offered in v1.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalDecision {
    ApproveOnce,
    Reject,
}

impl ApprovalDecision {
    pub fn as_str(self) -> &'static str {
        match self {
            ApprovalDecision::ApproveOnce => "approve_once",
            ApprovalDecision::Reject => "reject",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "approve_once" => Some(ApprovalDecision::ApproveOnce),
            "reject" => Some(ApprovalDecision::Reject),
            _ => None,
        }
    }

    /// Native OpenCode permission reply value (`once` | `reject`).
    pub fn opencode_reply(self) -> &'static str {
        match self {
            ApprovalDecision::ApproveOnce => "once",
            ApprovalDecision::Reject => "reject",
        }
    }

    pub fn resulting_status(self) -> ApprovalStatus {
        match self {
            ApprovalDecision::ApproveOnce => ApprovalStatus::Approved,
            ApprovalDecision::Reject => ApprovalStatus::Rejected,
        }
    }
}

/// Maximum `reason` length (bounded + secret-safe).
pub const MAX_APPROVAL_REASON_CHARS: usize = 2_000;

/// Sanitize a human `reason`: bounded; dropped entirely when it
/// appears to contain secrets or `_execution_token`. Never rejects
/// the decision itself.
pub fn safe_reason(raw: Option<String>) -> Option<String> {
    let raw = raw?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.contains("_execution_token")
        || trimmed.contains("execution_token")
        || crate::services::suspected_secret_class(trimmed).is_some()
    {
        return None;
    }
    let mut out = String::new();
    for ch in trimmed.chars() {
        if out.chars().count() >= MAX_APPROVAL_REASON_CHARS {
            break;
        }
        out.push(ch);
    }
    if out.is_empty() { None } else { Some(out) }
}

/// One persisted approval.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Approval {
    pub id: Uuid,
    pub task_id: Uuid,
    pub execution_id: Option<Uuid>,
    pub tool_call_id: Option<Uuid>,
    /// Agent requesting the call (immutable; from the task).
    pub agent_id: Uuid,
    /// Stable tool key (`action`); `tool_key` in events == `action`.
    pub action: String,
    pub payload_hash: String,
    /// Full exact call payload (MCP `args`, scrubbed of
    /// `_execution_token`; plus safe `target`/request metadata only
    /// when needed) as stored at request time. Never mutated.
    pub payload: Value,
    /// Conservative resource/target derived from args (or supplied by
    /// the permission source); `None` when unknown.
    pub target: Option<String>,
    pub risk: Risk,
    pub status: ApprovalStatus,
    pub requested_at: DateTime<Utc>,
    pub decided_at: Option<DateTime<Utc>>,
    pub decided_by: Option<String>,
    pub reason: Option<String>,
    pub expires_at: DateTime<Utc>,
    /// `approval_id` (mirrors `id`).
    pub approval_id: Uuid,
    /// `native` | `mcp` channels.
    pub native: bool,
    pub mcp: bool,
    /// e.g. `native_opencode`, `mcp`, …
    pub channel: Option<String>,
    /// Native OpenCode permission `request_id` (may originally have
    /// been nested in `payload`); `None` for MCP-created approvals.
    pub request_id: Option<String>,
    /// Native OpenCode session id (needed for `reply_permission`).
    pub opencode_session_id: Option<String>,
}

/// Input to create one pending approval + `approval.requested`.
#[derive(Clone, Debug)]
pub struct NewApproval {
    pub task_id: Uuid,
    pub execution_id: Option<Uuid>,
    pub tool_call_id: Option<Uuid>,
    pub agent_id: Uuid,
    pub action: String,
    pub payload_hash: String,
    pub payload: Value,
    pub target: Option<String>,
    pub risk: Risk,
    pub expires_at: DateTime<Utc>,
    pub native: bool,
    pub mcp: bool,
    pub channel: Option<String>,
    pub request_id: Option<String>,
    pub opencode_session_id: Option<String>,
    /// e.g. `request_id`, `payload_hash`, `execution_action`, `mcp`…
    /// informational; dedupe checks use request_id + payload_hash +
    /// execution + action.
    pub request_metadata: Option<Value>,
}

/// Result of [`ApprovalRepository::create`]; `created=false` means a
/// duplicate pending/decided request was returned (no second
/// `approval.requested`, no side effects).
#[derive(Clone, Debug)]
pub struct ApprovalCreateResult {
    pub approval: Approval,
    pub created: bool,
}

/// Result of an atomic decision; `changed=false` on replay (no
/// duplicate event/audit/side effects).
#[derive(Clone, Debug)]
pub struct ApprovalDecisionOutcome {
    pub approval: Approval,
    pub changed: bool,
}

/// Listing response `{items, next_cursor}`.
#[derive(Clone, Debug, Serialize)]
pub struct ApprovalList {
    pub items: Vec<Approval>,
    pub next_cursor: Option<String>,
}

/// Persistence + event port for approvals.
#[async_trait]
pub trait ApprovalRepository: Send + Sync {
    /// Insert pending row + `audit_logs` request + `approval.requested`
    /// in one transaction; publish after commit. Duplicate native
    /// OpenCode permission requests / replays return the existing
    /// approval with `created=false` and emit nothing.
    async fn create(&self, new: NewApproval) -> Result<ApprovalCreateResult, RepoError>;

    async fn get(&self, id: Uuid) -> Result<Option<Approval>, RepoError>;

    async fn list(
        &self,
        status: Option<ApprovalStatus>,
        cursor: Option<String>,
        limit: i64,
    ) -> Result<ApprovalList, RepoError>;

    /// Atomically `pending → approved/rejected` under row lock
    /// (`SELECT … FOR UPDATE`). Writes `decided_at`, `decided_by`,
    /// `reason`; `approval.decided` event + `audit_logs`
    /// (`approved`/`rejected`) in one transaction; publish after
    /// commit. Replays on already-decided return current + `changed=false`.
    /// Pending + expired → `expired` + `approval.expired` + `expired`
    /// audit; `changed=true`, no `approval.decided`. `decided_by`
    /// comes from the caller (local user), never model-controlled.
    async fn decide(
        &self,
        id: Uuid,
        decision: ApprovalDecision,
        reason: Option<String>,
        decided_by: String,
    ) -> Result<Option<ApprovalDecisionOutcome>, RepoError>;

    /// Pending + `expires_at <= now` → `expired` + `approval.expired`
    /// + `expired` audit + wake. Replay returns current + `changed=false`.
    async fn expire(&self, id: Uuid) -> Result<Option<ApprovalDecisionOutcome>, RepoError>;

    /// Sweep due pendings (expiry + cancelled tasks); returns ids
    /// changed. Emits `approval.expired` per row.
    async fn expire_due(&self, limit: i64) -> Result<Vec<Approval>, RepoError>;

    /// Force-expire one pending approval regardless of `expires_at`
    /// (api-restart recovery only): `pending → expired` +
    /// `approval.expired` + `expired` audit under the row lock,
    /// exactly once. Replays on non-pending return current +
    /// `changed=false`. Default falls back to due-only
    /// [`Self::expire`]; the Postgres implementation overrides.
    async fn expire_restart(&self, id: Uuid) -> Result<Option<ApprovalDecisionOutcome>, RepoError> {
        self.expire(id).await
    }

    /// Approvals for one task, oldest first, optionally filtered by
    /// status (restart-recovery listing). Default: empty.
    async fn list_for_task(
        &self,
        _task_id: Uuid,
        _status: Option<ApprovalStatus>,
        _limit: i64,
    ) -> Result<Vec<Approval>, RepoError> {
        Ok(Vec::new())
    }

    /// Claim exactly-once side-effect finalization for one expired
    /// approval. Serialized by the row lock + atomic
    /// `request_metadata` marker (`expired_finalized`): only the
    /// caller that transitions the marker absent → present receives
    /// `Some(approval)` and performs the side effects (native
    /// `reject`, task resume, MCP wake); concurrent sweepers /
    /// `approval.expired` consumers / replays receive `None` and
    /// must do nothing. Returns `None` for pending/approved/
    /// rejected (incl. cancelled) approvals. Default: unsupported
    /// (`None`); the Postgres implementation overrides.
    async fn claim_expired_finalization(&self, _id: Uuid) -> Result<Option<Approval>, RepoError> {
        Ok(None)
    }

    /// Expired approvals whose finalization has not been claimed
    /// yet (reconciliation source for the claim path: covers
    /// expiries preempted by `get`/`list`/`decide` and missed bus
    /// events). Default: unsupported (empty).
    async fn list_expired_unfinalized(&self, _limit: i64) -> Result<Vec<Approval>, RepoError> {
        Ok(Vec::new())
    }

    /// Cancel pending approvals for a task (cancel / disconnect /
    /// request.cancel); records end appropriately (rejected w/
    /// `reason=cancelled`, event + audit), no duplicate event.
    async fn cancel_for_task(
        &self,
        task_id: Uuid,
        reason: Option<String>,
    ) -> Result<Vec<Approval>, RepoError>;

    /// Cancel one pending approval (MCP disconnect / cancelled).
    async fn cancel(
        &self,
        id: Uuid,
        reason: Option<String>,
    ) -> Result<Option<ApprovalDecisionOutcome>, RepoError>;
}

/// Task-side checks + transitions for the approval flow (MCP +
/// native). Kept narrow so `ishtar-mcp` needn't depend on the DB.
#[derive(Clone, Debug, Default)]
pub struct ApprovalTaskSnapshot {
    pub task_id: Uuid,
    pub agent_id: Uuid,
    pub status: String,
    pub budget: Value,
    pub usage: Value,
    pub started_at: Option<DateTime<Utc>>,
    /// `min(task deadline, now + 15m)` computed by the port when
    /// known; caller takes `min` with its own `now + 15m`.
    pub task_deadline: Option<DateTime<Utc>>,
    pub budget_exhausted: bool,
}

#[async_trait]
pub trait ApprovalTaskPort: Send + Sync {
    async fn snapshot(&self, task_id: Uuid) -> Result<Option<ApprovalTaskSnapshot>, String>;
    async fn task_status(&self, task_id: Uuid) -> Result<Option<String>, String>;
    /// `RUNNING→WAITING_APPROVAL`; no-op when already waiting or
    /// terminal/cancelled; never fails runner on invalid transitions.
    async fn enter_waiting_approval(&self, task_id: Uuid, detail: Value) -> Result<(), String>;
    /// `WAITING_APPROVAL→RUNNING`; no-op when not waiting /
    /// cancelled; never fails on invalid transitions.
    async fn resume_waiting_approval(&self, task_id: Uuid, detail: Value) -> Result<(), String>;
    /// Whether task was cancelled externally.
    async fn is_cancelled(&self, task_id: Uuid) -> bool;
}

/// Policy-row port for explicit permissions.
#[async_trait]
pub trait PermissionRepository: Send + Sync {
    /// All explicit permission rows for one agent.
    async fn list_for_agent(
        &self,
        agent_id: Uuid,
    ) -> Result<Vec<crate::permission::Permission>, RepoError>;
}
