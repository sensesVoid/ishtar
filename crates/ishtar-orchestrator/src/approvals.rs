//! `PgApprovalSink` (AGT-05): native OpenCode `permission.asked` →
//! exact-payload approval. `request_id` (possibly nested in event
//! `payload`) + `opencode_session_id` are preserved for
//! `reply_permission(once|reject)`. `payload_hash` binds canonical
//! `{agent_id, task_id, tool, args, target}`; `_execution_token`
//! recursively scrubbed; `payload` full exact call payload (args for
//! this tool; `{}` when OpenCode didn't include args — nothing is
//! invented). No auto-approve. No duplicate `approval.requested`
//! (the repo emits it; runner filters its mapped copy). MCP-created
//! approvals are not paired with native `permission.asked`; API
//! approval wakes the in-process MCP waiter.

use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use ishtar_core::permission::{payload_hash, scrub_execution_token};
use ishtar_core::ports::{ApprovalRepository, NewApproval, Risk, ToolRepository};
use ishtar_database::PgApprovalRepository;
use serde_json::Value;
use uuid::Uuid;

use crate::runner::{ApprovalRequestRecord, ApprovalRequestSink};

/// Native OpenCode permission sink.
#[derive(Clone)]
pub struct PgApprovalSink {
    approvals: PgApprovalRepository,
    tools: Option<Arc<dyn ToolRepository>>,
}

impl PgApprovalSink {
    pub fn new(approvals: PgApprovalRepository) -> Self {
        Self {
            approvals,
            tools: None,
        }
    }

    pub fn with_tools(mut self, tools: Arc<dyn ToolRepository>) -> Self {
        self.tools = Some(tools);
        self
    }

    /// `expires_at = min(task_deadline_if_available, now + 15m)`.
    async fn expires_at(&self, task_id: Uuid) -> DateTime<Utc> {
        let now = Utc::now();
        let mut expires_at = now + chrono::Duration::minutes(15);
        let Some(pool) = Some(self.approvals.pool().clone()) else {
            return expires_at;
        };
        // task deadline from budget (conservative `max_duration_ms`)
        let row = sqlx::query_as::<_, (Value, Option<DateTime<Utc>>, Value)>(
            "SELECT t.budget, t.started_at, COALESCE(a.limits, '{}'::jsonb) \
             FROM tasks t LEFT JOIN agents a ON a.id = t.agent_id WHERE t.id = $1",
        )
        .bind(task_id)
        .fetch_optional(&pool)
        .await
        .ok()
        .flatten();
        let Some((task_budget, started_at, agent_limits)) = row else {
            return expires_at;
        };
        let pick_u64 = |keys: &[&str]| {
            keys.iter()
                .find_map(|key| task_budget.get(*key).and_then(Value::as_u64))
                .or_else(|| {
                    keys.iter()
                        .find_map(|key| agent_limits.get(*key).and_then(Value::as_u64))
                })
        };
        // explicit deadline fields
        for source in [&task_budget, &agent_limits] {
            for key in ["deadline", "expires_at", "end_at", "ended_at", "max_end_at"] {
                if let Some(text) = source.get(key).and_then(Value::as_str)
                    && let Ok(parsed) = DateTime::parse_from_rfc3339(text)
                {
                    let parsed = parsed.with_timezone(&Utc);
                    if parsed < expires_at {
                        expires_at = parsed;
                    }
                }
            }
        }
        if let Some(ms) = pick_u64(&[
            "max_duration_ms",
            "duration_ms",
            "timeout_ms",
            "max_runtime_ms",
        ]) && ms > 0
        {
            let started = started_at.unwrap_or(now);
            let deadline = started + chrono::Duration::milliseconds(ms as i64);
            if deadline < expires_at {
                expires_at = deadline;
            }
        }
        expires_at
    }

    async fn risk_for(&self, tool_key: &str) -> Risk {
        let Some(tools) = &self.tools else {
            return Risk::High;
        };
        match tools.find_by_key(tool_key).await {
            Ok(Some(record)) => record.descriptor.risk,
            _ => Risk::High, // conservative when unregistered/unknown
        }
    }

    async fn resolve_tool_call_id(
        &self,
        execution_id: Uuid,
        opencode_call_id: Option<&str>,
    ) -> Option<Uuid> {
        let opencode_call_id = opencode_call_id?.trim();
        if opencode_call_id.is_empty() {
            return None;
        }
        let pool = self.approvals.pool();
        sqlx::query_scalar::<_, Uuid>(
            "SELECT id FROM tool_calls WHERE execution_id = $1 AND opencode_call_id = $2",
        )
        .bind(execution_id)
        .bind(opencode_call_id)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten()
    }
}

#[async_trait]
impl ApprovalRequestSink for PgApprovalSink {
    async fn permission_asked(&self, request: ApprovalRequestRecord) -> Option<Uuid> {
        let args = scrub_execution_token(&request.args);
        let args = match args {
            Value::Object(_) => args,
            Value::Null => Value::Object(serde_json::Map::new()),
            other => other, // preserve what was provided; nothing invented
        };
        let action = request.action.clone().filter(|a| !a.trim().is_empty());
        let tool_key = request
            .tool_key
            .clone()
            .filter(|t| !t.trim().is_empty())
            .or_else(|| action.clone())
            .unwrap_or_else(|| "unknown".to_owned());
        let target = request.target.clone().filter(|t| !t.trim().is_empty());
        let hash = payload_hash(
            request.agent_id,
            request.task_id,
            &tool_key,
            &args,
            target.as_deref(),
        );
        let risk = self.risk_for(&tool_key).await;
        let expires_at = self.expires_at(request.task_id).await;
        let tool_call_id = self
            .resolve_tool_call_id(request.execution_id, request.opencode_call_id.as_deref())
            .await;

        let created = match self
            .approvals
            .create(NewApproval {
                task_id: request.task_id,
                execution_id: Some(request.execution_id),
                tool_call_id,
                agent_id: request.agent_id,
                action: tool_key.clone(),
                payload_hash: hash,
                payload: args,
                target,
                risk,
                expires_at,
                native: request.native,
                mcp: request.mcp,
                channel: request
                    .channel
                    .clone()
                    .or_else(|| Some("native_opencode".to_owned())),
                request_id: request.request_id.clone(),
                opencode_session_id: Some(request.opencode_session_id.clone()),
                request_metadata: None,
            })
            .await
        {
            Ok(created) => created,
            Err(error) => {
                tracing::warn!(error = %error, "failed to persist native permission approval");
                return None;
            }
        };
        Some(created.approval.id)
    }

    async fn cancel_for_task(
        &self,
        task_id: Uuid,
        reason: Option<String>,
    ) -> Vec<crate::runner::CancelledApprovalRequest> {
        let cancelled = match self
            .approvals
            .cancel_for_task(task_id, reason.or_else(|| Some("cancelled".to_owned())))
            .await
        {
            Ok(cancelled) => cancelled,
            Err(error) => {
                tracing::warn!(task_id = %task_id, error = %error, "failed to cancel pending approvals");
                return Vec::new();
            }
        };
        cancelled
            .into_iter()
            .map(|approval| crate::runner::CancelledApprovalRequest {
                native: approval.native,
                mcp: approval.mcp,
                request_id: approval.request_id,
                opencode_session_id: approval.opencode_session_id,
            })
            .collect()
    }
}
