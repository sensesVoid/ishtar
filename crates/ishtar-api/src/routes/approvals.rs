//! AGT-05 approval inbox: list / get / decision.
//!
//! `POST /api/v1/approvals/{id}/decision`
//! `{decision: "approve_once" | "reject", reason?}`;
//! `approve_always` is rejected. `decided_by` is always the local
//! user; it can never be model-controlled. Reasons are bounded +
//! secret-safe; `_execution_token`, secrets, raw prompts are never
//! recorded. Replays on already-decided approvals return current
//! status; no duplicate `approval.decided`, no second execution.
//! Native OpenCode approvals call verified `reply_permission`
//! (`approve_once→once`, `reject→reject`; `expired→reject`) with
//! `request_id` (possibly nested in original event `payload`) +
//! `opencode_session_id`; MCP-created approvals wake the in-process
//! per-approval channel and are never paired with a native reply
//! unless a native `request_id` exists. Task `WAITING_APPROVAL→
//! RUNNING`; rejection/expiry don't mark `FAILED`; cancelled tasks
//! no-op; no-op when no `WAITING_APPROVAL`. Missing request id /
//! session on a native approval → `invalid_transition`, never a
//! pretend reply.

use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, Query, State};
use ishtar_core::ports::approvals::safe_reason;
use ishtar_core::ports::{
    Approval, ApprovalDecision, ApprovalRepository, ApprovalStatus, ModelGateway,
};
use ishtar_domain::task::{TaskFilter, TaskStatus};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::error::ApiError;
use crate::state::AppState;

/// Local single-user `decided_by` value (checkpoint); never
/// model-controlled; request bodies cannot override it.
pub const LOCAL_USER: &str = "user";

/// `GET /approvals?status=pending&cursor=&limit=`
#[derive(Debug, Default, Deserialize)]
pub struct ListApprovalsParams {
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub cursor: Option<String>,
    #[serde(default)]
    pub limit: Option<i64>,
}

/// `POST /approvals/{id}/decision`
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DecisionRequest {
    /// `approve_once` | `reject`
    pub decision: String,
    #[serde(default)]
    pub reason: Option<String>,
}

fn require_approvals(state: &AppState) -> Result<Arc<dyn ApprovalRepository>, ApiError> {
    state.approvals().ok_or_else(|| {
        ApiError::Unavailable("approvals are unavailable (not configured)".to_owned())
    })
}

fn validation(field: &str, message: impl Into<String>) -> ApiError {
    ApiError::coded(
        422,
        "validation_error",
        message.into(),
        json!({ "field": field }),
    )
}

fn not_found() -> ApiError {
    ApiError::coded(404, "not_found", "approval not found", json!({}))
}

fn invalid_transition(message: impl Into<String>, details: Value) -> ApiError {
    ApiError::coded(409, "invalid_transition", message.into(), details)
}

fn repo_error(error: ishtar_core::ports::RepoError) -> ApiError {
    match error {
        ishtar_core::ports::RepoError::NotFound => not_found(),
        ishtar_core::ports::RepoError::Validation(message) => validation("approval", message),
        ishtar_core::ports::RepoError::Conflict(message) => invalid_transition(message, json!({})),
        ishtar_core::ports::RepoError::VersionConflict { expected, current } => ApiError::coded(
            409,
            "version_conflict",
            format!("version conflict: expected {expected}, current version is {current}"),
            json!({ "expected_version": expected, "current_version": current }),
        ),
        ishtar_core::ports::RepoError::Database(message) => {
            tracing::error!(error = %message, "approval repository error");
            ApiError::Internal(anyhow::anyhow!("approval repository error"))
        }
    }
}

/// `GET /api/v1/approvals`
pub async fn list(
    State(state): State<AppState>,
    Query(params): Query<ListApprovalsParams>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let repo = require_approvals(&state)?;
    let status = match params
        .status
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        None => None,
        Some(raw) => match raw {
            "all" => None,
            other => Some(ApprovalStatus::parse(other).ok_or_else(|| {
                validation("status", format!("unknown approval status {other:?}"))
            })?),
        },
    };
    let limit = params.limit.unwrap_or(50).clamp(1, 500);
    let page = repo
        .list(status, params.cursor, limit)
        .await
        .map_err(repo_error)?;
    Ok(Json(
        json!({ "items": page.items, "next_cursor": page.next_cursor }),
    ))
}

/// `GET /api/v1/approvals/{id}`
pub async fn get(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Approval>, ApiError> {
    let id = Uuid::parse_str(id.trim()).map_err(|_| validation("id", "id must be a UUID"))?;
    let repo = require_approvals(&state)?;
    let approval = repo
        .get(id)
        .await
        .map_err(repo_error)?
        .ok_or_else(not_found)?;
    Ok(Json(approval))
}

/// Cancel all pending approvals for a cancelled task; wake MCP
/// waiters; answer native permission requests with `reject`. No
/// duplicate event; no-op when already decided. Best-effort.
pub async fn cancel_task_approvals(state: &AppState, task_id: Uuid) {
    let Some(repo) = state.approvals() else {
        return;
    };
    let cancelled = match repo
        .cancel_for_task(task_id, Some("cancelled".to_owned()))
        .await
    {
        Ok(cancelled) => cancelled,
        Err(_) => return,
    };
    for approval in cancelled {
        if approval.native
            && !approval.mcp
            && let (Some(request_id), Some(session_id)) = (
                approval.request_id.clone().filter(|r| !r.trim().is_empty()),
                approval
                    .opencode_session_id
                    .clone()
                    .filter(|s| !s.trim().is_empty()),
            )
        {
            let _ = state
                .gateway()
                .reply_permission(&session_id, &request_id, "reject")
                .await;
        }
        if let Some(mcp) = state.mcp_gateway() {
            mcp.wake_approval(approval.id, ishtar_mcp::ApprovalWake::Cancelled)
                .await;
        }
    }
}

/// Finalize one expired approval exactly once (AGT-05 re-inspection).
///
/// Every `pending → expired` transition — via the periodic sweeper,
/// `repo.get`/`list`/`decide` lazy expiry, or the MCP timer — emits
/// one `approval.expired` event + `expired` audit under the row lock
/// (`changed=true` only for the winner). Side effects are gated by
/// the atomic `request_metadata.expired_finalized` claim instead of
/// by who happened to expire the row first: only the claim winner
/// resumes the task (`WAITING_APPROVAL → RUNNING`, lenient), answers
/// a native OpenCode permission `reject` (`native && !mcp` with ids
/// present; missing ids never panic and never fake a reply), and
/// wakes the MCP waiter with `Expired`. Replays, concurrent
/// sweepers, and `approval.expired` bus consumers that lose the
/// claim do nothing. Cancelled/rejected approvals never claim.
/// Returns whether this caller claimed (and finalized) the row.
pub async fn finalize_expired_approval(state: &AppState, approval: &Approval) -> bool {
    if approval.status != ApprovalStatus::Expired {
        return false;
    }
    let Some(repo) = state.approvals() else {
        return false;
    };
    let claimed = match repo.claim_expired_finalization(approval.id).await {
        Ok(Some(claimed)) => claimed,
        Ok(None) => return false,
        Err(error) => {
            tracing::warn!(approval_id = %approval.id, error = %error, "expired finalization claim failed");
            return false;
        }
    };

    if let Some(tasks) = state.tasks() {
        let _ = tasks
            .tasks()
            .resume_waiting_approval(
                claimed.task_id,
                json!({
                    "approval_id": claimed.id,
                    "decision": "expired",
                    "tool_key": claimed.action,
                    "payload_hash": claimed.payload_hash,
                    "reason": claimed.reason,
                }),
            )
            .await;
    }

    if claimed.native
        && !claimed.mcp
        && let (Some(request_id), Some(session_id)) = (
            claimed.request_id.clone().filter(|r| !r.trim().is_empty()),
            claimed
                .opencode_session_id
                .clone()
                .filter(|s| !s.trim().is_empty()),
        )
    {
        let gateway: Arc<dyn ModelGateway> = state.gateway();
        if let Err(error) = gateway
            .reply_permission(&session_id, &request_id, "reject")
            .await
        {
            tracing::warn!(approval_id = %claimed.id, code = error.code(), "native permission reject failed");
        }
    }

    if let Some(mcp) = state.mcp_gateway() {
        mcp.wake_approval(claimed.id, ishtar_mcp::ApprovalWake::Expired)
            .await;
    }
    true
}

/// Sweep expired approvals and finalize each exactly once: first
/// `expire_due` (rows this call transitions), then reconciliation
/// over expired-but-unclaimed rows (expiries preempted by
/// `get`/`list`/`decide` and missed bus events). Returns how many
/// approvals this caller claimed and finalized. Best-effort:
/// repository errors are logged (safe ids only) and counted as 0.
pub async fn sweep_expired_approvals(state: &AppState, limit: i64) -> usize {
    let Some(repo) = state.approvals() else {
        return 0;
    };
    let mut finalized = 0usize;
    match repo.expire_due(limit).await {
        Ok(expired) => {
            for approval in &expired {
                if finalize_expired_approval(state, approval).await {
                    finalized += 1;
                }
            }
        }
        Err(error) => {
            tracing::warn!(error = %error, "approval expiry sweep failed");
        }
    }
    match repo.list_expired_unfinalized(limit).await {
        Ok(unfinalized) => {
            for approval in &unfinalized {
                if finalize_expired_approval(state, approval).await {
                    finalized += 1;
                }
            }
        }
        Err(error) => {
            tracing::warn!(error = %error, "expired finalization reconciliation failed");
        }
    }
    finalized
}

/// Api-restart recovery for `WAITING_APPROVAL` tasks (F1): the
/// approval waiter (in-process MCP channel, or the native OpenCode
/// permission wait behind the dead runner) did not survive the
/// previous API process, so a still-pending approval must never be
/// decidable against a dead waiter. For every task still
/// `WAITING_APPROVAL`:
///
/// 1. force-expire its pending approvals (all channels; exactly once
///    under the row lock — one `approval.expired` + `expired` audit
///    per row, regardless of `expires_at`), then claim the expired
///    finalization and **discard** the side effects: the periodic
///    sweep / bus consumer must never resume the task or call
///    `reply_permission` on the dead waiter afterwards;
/// 2. likewise claim any already-expired-but-unfinalized approvals
///    (orphans from a crash between expiry and finalization);
/// 3. fail the task `WAITING_APPROVAL → FAILED` with error code
///    `approval_expired` (`ended_at` set; retryable) — but only if
///    it is still `WAITING_APPROVAL` under the row lock, so a
///    concurrent decision/finalization/cancel always wins cleanly
///    and no duplicate `task.failed` is emitted.
///
/// Approved-but-unexecuted and rejected orphans are never
/// re-executed or replied to; their tasks fail by the same step 3.
/// Non-`WAITING_APPROVAL` tasks (incl. `RUNNING`, cancelled,
/// terminal) and their approvals are untouched; pure stale
/// `RUNNING` tasks remain the worker's `worker_restarted` recovery.
///
/// Startup-only: call once before serving (and before the expiry
/// sweep/bus consumer start). Like worker-restart recovery this
/// assumes a single local API process — a second API process
/// starting against the same database would expire the first
/// process's live waiters (failures are retryable, never unsafe
/// executions). Returns how many tasks this call failed.
pub async fn recover_waiting_approvals_on_restart(state: &AppState, limit: i64) -> usize {
    let (Some(repo), Some(tasks)) = (state.approvals(), state.tasks()) else {
        return 0;
    };
    let waiting = match tasks
        .list(TaskFilter {
            status: Some(TaskStatus::WaitingApproval),
            agent_id: None,
            project_id: None,
        })
        .await
    {
        Ok(waiting) => waiting,
        Err(error) => {
            tracing::warn!(error = %error, "restart approval recovery: listing waiting tasks failed");
            return 0;
        }
    };
    let per_task = limit.clamp(1, 500);
    let mut recovered = 0usize;
    for task in &waiting {
        let mut first_approval: Option<Uuid> = None;
        match repo
            .list_for_task(task.id, Some(ApprovalStatus::Pending), per_task)
            .await
        {
            Ok(pending) => {
                for approval in &pending {
                    if first_approval.is_none() {
                        first_approval = Some(approval.id);
                    }
                    match repo.expire_restart(approval.id).await {
                        Ok(Some(_)) => {
                            // Claim + discard: blocks sweep resume /
                            // native reply / MCP wake for this expiry.
                            let _ = repo.claim_expired_finalization(approval.id).await;
                        }
                        Ok(None) => {}
                        Err(error) => {
                            tracing::warn!(approval_id = %approval.id, error = %error, "restart approval expiry failed");
                        }
                    }
                }
            }
            Err(error) => {
                tracing::warn!(task_id = %task.id, error = %error, "restart approval listing failed");
            }
        }
        // Already-expired orphans: claim so no later sweep resumes the
        // task or replies to its dead waiter.
        if let Ok(expired) = repo
            .list_for_task(task.id, Some(ApprovalStatus::Expired), per_task)
            .await
        {
            for approval in &expired {
                if first_approval.is_none() {
                    first_approval = Some(approval.id);
                }
                let _ = repo.claim_expired_finalization(approval.id).await;
            }
        }
        let detail = json!({
            "error": {
                "code": "approval_expired",
                "message": "waiting approval did not survive restart; approval expired and task marked failed for retry",
            },
            "approval_id": first_approval,
            "restart_recovery": true,
        });
        match tasks.tasks().fail_waiting_approval(task.id, detail).await {
            Ok(true) => recovered += 1,
            Ok(false) => {}
            Err(error) => {
                tracing::warn!(task_id = %task.id, error = %error, "restart waiting-approval task failure failed");
            }
        }
    }
    recovered
}

/// `POST /api/v1/approvals/{id}/decision`
pub async fn decision(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<DecisionRequest>,
) -> Result<Json<Approval>, ApiError> {
    let id = Uuid::parse_str(id.trim()).map_err(|_| validation("id", "id must be a UUID"))?;
    let decision = ApprovalDecision::parse(&body.decision).ok_or_else(|| {
        validation(
            "decision",
            "decision must be \"approve_once\" or \"reject\" (approve_always is not offered)",
        )
    })?;
    let repo = require_approvals(&state)?;
    let reason = safe_reason(body.reason.clone());

    let outcome = repo
        .decide(id, decision, reason.clone(), LOCAL_USER.to_owned())
        .await
        .map_err(repo_error)?
        .ok_or_else(not_found)?;

    if !outcome.changed {
        return Ok(Json(outcome.approval));
    }

    let approval = outcome.approval.clone();
    let task_id = approval.task_id;

    // Expired via `decide`: exactly-once finalization through the
    // shared claim (native reject + resume + MCP wake), racing-safe
    // against the sweeper and `approval.expired` consumers.
    if approval.status == ApprovalStatus::Expired {
        finalize_expired_approval(&state, &approval).await;
        return Ok(Json(approval));
    }

    // Task `WAITING_APPROVAL → RUNNING`; lenient when not waiting /
    // cancelled; rejection/expiry don't mark FAILED; cancelled
    // externally no-op.
    if let Some(tasks) = state.tasks() {
        let _ = tasks
            .tasks()
            .resume_waiting_approval(
                task_id,
                json!({
                    "approval_id": approval.id,
                    "decision": decision.as_str(),
                    "tool_key": approval.action,
                    "payload_hash": approval.payload_hash,
                    "reason": approval.reason,
                }),
            )
            .await;
    }

    // Native OpenCode permission replies (only `once`/`reject`; no
    // `always`; no auto-reply on replay; MCP approvals only call
    // `reply_permission` when a native `request_id` exists).
    let native_reply_due = approval.native && !approval.mcp;
    let ishtar_mcp_channel =
        approval.channel.as_deref().is_some_and(|c| c == "mcp") || approval.mcp && !approval.native;
    let _ = ishtar_mcp_channel;
    if native_reply_due || (approval.native && approval.request_id.is_some()) {
        let request_id = approval.request_id.clone().filter(|r| !r.trim().is_empty());
        let session_id = approval
            .opencode_session_id
            .clone()
            .filter(|s| !s.trim().is_empty());
        let Some(request_id) = request_id else {
            return Err(invalid_transition(
                "native permission approval has no request_id; cannot reply",
                json!({ "approval_id": approval.id }),
            ));
        };
        let Some(session_id) = session_id else {
            return Err(invalid_transition(
                "native permission approval has no opencode_session_id; cannot reply",
                json!({ "approval_id": approval.id }),
            ));
        };
        let reply = match approval.status {
            ApprovalStatus::Approved => "once",
            ApprovalStatus::Rejected | ApprovalStatus::Expired => "reject",
            ApprovalStatus::Pending => {
                return Err(invalid_transition(
                    "approval not actionable",
                    json!({ "approval_id": approval.id }),
                ));
            }
        };
        let gateway: Arc<dyn ModelGateway> = state.gateway();
        gateway
            .reply_permission(&session_id, &request_id, reply)
            .await
            .map_err(|error| {
                invalid_transition(
                    "permission reply failed",
                    json!({ "approval_id": approval.id, "code": error.code() }),
                )
            })?;
    }

    // Wake per-approval MCP waiter (no-op when none); in-process.
    if let Some(mcp) = state.mcp_gateway() {
        mcp.wake_approval_status(approval.id, approval.status).await;
    }

    Ok(Json(approval))
}
