//! Production adapters (AGT-04 + AGT-05): `TaskTransitionPort` over
//! [`PgTaskRepository`], `ToolCallSink` over [`PgToolCallRepository`],
//! session-id recording around [`EventStoreEventSink`], and
//! `ApprovalRequestSink` over [`PgApprovalRepository`] (native
//! OpenCode permission → exact-payload approval; runner emits no
//! duplicate `approval.requested`; no auto-reply).

use std::sync::Arc;

use async_trait::async_trait;
use ishtar_core::ports::ToolRepository;
use ishtar_database::{PgExecutionRepository, PgTaskRepository, PgToolCallRepository};
use serde_json::Value;
use uuid::Uuid;

use crate::events::{EventStoreEventSink, NewExecutionEvent};
use crate::runner::{
    ExecutionEventSink, TaskPhase, TaskTransitionPort, ToolCallRecord, ToolCallSink,
};

/// `TaskTransitionPort` backed by Postgres `tasks`.
#[derive(Clone)]
pub struct PgTaskTransitionPort {
    repo: PgTaskRepository,
}

impl PgTaskTransitionPort {
    pub fn new(repo: PgTaskRepository) -> Self {
        Self { repo }
    }
}

#[async_trait]
impl TaskTransitionPort for PgTaskTransitionPort {
    async fn transition(
        &self,
        task_id: Uuid,
        to: TaskPhase,
        detail: Value,
    ) -> Result<(), ishtar_domain::task::TaskError> {
        let target = to.task_status();
        match self.repo.transition(task_id, target, detail).await {
            Ok(_) => Ok(()),
            // Runner terminal `CANCELLED` on an already-cancelled
            // task is a no-op, not an error; likewise failure after a
            // concurrent cancel must not overwrite `CANCELLED`.
            Err(err)
                if target == ishtar_domain::task::TaskStatus::Cancelled
                    && err.is_already_cancelled() =>
            {
                Ok(())
            }
            Err(err) => Err(err),
        }
    }
}

/// `ToolCallSink` persisting actual started/completed/failed calls to
/// `tool_calls`, merging started + completed/failed by OpenCode
/// tool-call id when present. `risk` comes from the registered tool
/// when available; honest `unknown` fallback. Nothing fabricated.
#[derive(Clone)]
pub struct PgToolCallSink {
    repo: PgToolCallRepository,
    tools: Arc<dyn ToolRepository>,
    execution_id: Uuid,
}

impl PgToolCallSink {
    pub fn new(
        repo: PgToolCallRepository,
        tools: Arc<dyn ToolRepository>,
        execution_id: Uuid,
    ) -> Self {
        Self {
            repo,
            tools,
            execution_id,
        }
    }

    async fn risk_for(&self, tool_key: &str) -> Option<String> {
        match self.tools.find_by_key(tool_key).await {
            Ok(Some(tool)) => Some(tool.descriptor.risk.as_str().to_owned()),
            Ok(None) => None,
            Err(error) => {
                tracing::warn!(tool_key = %tool_key, error = %error, "tool risk lookup failed");
                None
            }
        }
    }
}

#[async_trait]
impl ToolCallSink for PgToolCallSink {
    async fn record(&self, call: ToolCallRecord) {
        let risk = self.risk_for(&call.tool_key).await;
        let result = match call.status.as_str() {
            "started" | "called" => self
                .repo
                .record_started(
                    self.execution_id,
                    &call.tool_key,
                    call.args.clone(),
                    risk,
                    call.tool_call_id.clone(),
                )
                .await
                .map(|_| ()),
            "completed" => self
                .repo
                .record_completed(
                    self.execution_id,
                    &call.tool_key,
                    call.args.clone(),
                    call.result.clone(),
                    call.tool_call_id.clone(),
                    risk,
                )
                .await
                .map(|_| ()),
            "failed" => self
                .repo
                .record_failed(
                    self.execution_id,
                    &call.tool_key,
                    call.args.clone(),
                    call.error.clone(),
                    call.tool_call_id.clone(),
                    risk,
                )
                .await
                .map(|_| ()),
            "denied" => self
                .repo
                .record_denied(
                    self.execution_id,
                    &call.tool_key,
                    call.args.clone(),
                    call.error.clone(),
                    call.tool_call_id.clone(),
                    risk,
                )
                .await
                .map(|_| ()),
            // Only actual events; no fabricated calls.
            other => {
                tracing::debug!(status = %other, "ignoring unrecognized tool-call status");
                Ok(())
            }
        };
        if let Err(error) = result {
            // Safe ids only; never args/result/token/prompt content.
            tracing::warn!(
                execution_id = %self.execution_id,
                tool_key = %call.tool_key,
                status = %call.status,
                error = %error,
                "failed to persist tool call"
            );
        }
    }
}

/// [`ExecutionEventSink`] that persists events durably through
/// [`EventStoreEventSink`] and records `execution.started`'s
/// `opencode_session_id` on the execution row. Safe ids only.
#[derive(Clone)]
pub struct PgExecutionEventSink {
    inner: EventStoreEventSink,
    executions: PgExecutionRepository,
}

impl PgExecutionEventSink {
    pub fn new(inner: EventStoreEventSink, executions: PgExecutionRepository) -> Self {
        Self { inner, executions }
    }
}

#[async_trait]
impl ExecutionEventSink for PgExecutionEventSink {
    async fn emit(&self, event: NewExecutionEvent) {
        // Capture session id before handing off; no payload logging.
        let session_id = if event.r#type == "execution.started" {
            event
                .data
                .get("opencode_session_id")
                .and_then(Value::as_str)
                .map(str::to_owned)
        } else {
            None
        };
        let execution_id = event
            .data
            .get("execution_id")
            .and_then(Value::as_str)
            .and_then(|raw| Uuid::parse_str(raw).ok())
            .unwrap_or(event.aggregate_id);
        self.inner.emit(event).await;
        if let Some(session_id) = session_id
            && let Err(error) = self
                .executions
                .set_opencode_session_id(execution_id, &session_id)
                .await
        {
            tracing::warn!(execution_id = %execution_id, error = %error, "failed to record opencode session id");
        }
    }
}
