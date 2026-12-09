//! `TaskService` (AGT-04): task lifecycle use cases over
//! [`PgTaskRepository`], [`PgExecutionRepository`],
//! [`PgToolCallRepository`]. Transaction + event atomicity lives in
//! the repositories; this layer validates inputs, shapes responses,
//! and keeps cancellation/retry semantics in one place.

use ishtar_database::{PgExecutionRepository, PgTaskRepository, PgToolCallRepository};
use ishtar_domain::task::{Execution, NewTask, Task, TaskError, TaskFilter, TaskStatus, ToolCall};
use ishtar_protocol::EventEnvelope;
use serde_json::Value;
use uuid::Uuid;

/// Maximum accepted objective length (chars); DB enforces too.
pub const MAX_OBJECTIVE_CHARS: usize = ishtar_domain::task::MAX_OBJECTIVE_CHARS;

/// Input to create a task.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CreateTask {
    pub project_id: Option<Uuid>,
    pub agent_id: Uuid,
    pub objective: String,
    pub success_criteria: Value,
    pub budget: Value,
    pub priority: i32,
    pub idempotency_key: Option<String>,
}

/// Task lifecycle service.
#[derive(Clone)]
pub struct TaskService {
    tasks: PgTaskRepository,
    executions: PgExecutionRepository,
    tool_calls: PgToolCallRepository,
}

impl TaskService {
    pub fn new(
        tasks: PgTaskRepository,
        executions: PgExecutionRepository,
        tool_calls: PgToolCallRepository,
    ) -> Self {
        Self {
            tasks,
            executions,
            tool_calls,
        }
    }

    pub fn tasks(&self) -> &PgTaskRepository {
        &self.tasks
    }

    pub async fn create(&self, input: CreateTask) -> Result<Task, TaskError> {
        let objective = NewTask::validate_objective(&input.objective)?;
        let success_criteria = if input.success_criteria.is_null() {
            serde_json::json!({})
        } else {
            input.success_criteria.clone()
        };
        let budget = if input.budget.is_null() {
            serde_json::json!({})
        } else {
            input.budget.clone()
        };
        self.tasks
            .create(NewTask {
                project_id: input.project_id,
                agent_id: input.agent_id,
                parent_task_id: None,
                objective,
                success_criteria,
                budget,
                priority: input.priority,
                idempotency_key: input
                    .idempotency_key
                    .as_deref()
                    .map(str::trim)
                    .filter(|key| !key.is_empty())
                    .map(str::to_owned),
            })
            .await
    }

    pub async fn get(&self, task_id: Uuid) -> Result<Task, TaskError> {
        self.tasks.get(task_id).await?.ok_or(TaskError::NotFound)
    }

    pub async fn list(&self, filter: TaskFilter) -> Result<Vec<Task>, TaskError> {
        self.tasks.list(filter).await
    }

    /// Execution history with date window + cursor pagination (AUT-05).
    pub async fn history(
        &self,
        filter: TaskFilter,
        from: Option<chrono::DateTime<chrono::Utc>>,
        to: Option<chrono::DateTime<chrono::Utc>>,
        cursor: Option<String>,
        limit: i64,
    ) -> Result<ishtar_database::TaskHistoryPage, TaskError> {
        self.tasks.history(filter, from, to, cursor, limit).await
    }

    pub async fn cancel(
        &self,
        task_id: Uuid,
        expected_version: Option<i32>,
    ) -> Result<Task, TaskError> {
        self.tasks.cancel(task_id, expected_version).await
    }

    pub async fn retry(
        &self,
        task_id: Uuid,
        expected_version: Option<i32>,
    ) -> Result<Task, TaskError> {
        self.tasks.retry(task_id, expected_version).await
    }

    pub async fn events(&self, task_id: Uuid, after: i64) -> Result<Vec<EventEnvelope>, TaskError> {
        self.tasks.events_after(task_id, after, 1_000).await
    }

    pub async fn executions(&self, task_id: Uuid) -> Result<Vec<Execution>, TaskError> {
        // Confirm task exists for a clean 404.
        let _ = self.get(task_id).await?;
        self.executions.list(task_id).await
    }

    pub async fn execution(&self, execution_id: Uuid) -> Result<Execution, TaskError> {
        self.executions
            .get(execution_id)
            .await?
            .ok_or(TaskError::NotFound)
    }

    pub async fn tool_calls(&self, execution_id: Uuid) -> Result<Vec<ToolCall>, TaskError> {
        // Confirm execution exists for a clean 404.
        let _ = self.execution(execution_id).await?;
        self.tool_calls.list(execution_id).await
    }

    /// Find the currently-running execution's OpenCode session id, if
    /// any (cancel interrupt discovery).
    pub async fn running_opencode_session(
        &self,
        task_id: Uuid,
    ) -> Result<Option<String>, TaskError> {
        let executions = self.executions.list(task_id).await?;
        Ok(executions
            .into_iter()
            .rev()
            .find(|execution| {
                execution.status == ishtar_domain::task::ExecutionStatus::Running
                    && execution.opencode_session_id.is_some()
            })
            .and_then(|execution| execution.opencode_session_id))
    }

    /// Re-export known statuses for API validation.
    pub fn known_status(raw: &str) -> Option<TaskStatus> {
        TaskStatus::parse(raw)
    }
}
