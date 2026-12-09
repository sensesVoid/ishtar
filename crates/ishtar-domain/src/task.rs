//! Task outer-lifecycle domain (AGT-04): persistent status machine,
//! identity, budgets, and usage. No I/O.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;
use uuid::Uuid;

/// Maximum objective length (database + application check).
pub const MAX_OBJECTIVE_CHARS: usize = 8000;

/// Outer task lifecycle status. Serialized DB/wire uppercase
/// (`SCREAMING_SNAKE_CASE`); unknown values are rejected, never
/// silently mapped.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum TaskStatus {
    #[default]
    Created,
    Planning,
    Ready,
    Running,
    WaitingApproval,
    WaitingDependency,
    Validating,
    Completed,
    Failed,
    Cancelled,
    Expired,
}

impl TaskStatus {
    /// Every known status, in lifecycle order.
    pub const ALL: [TaskStatus; 11] = [
        TaskStatus::Created,
        TaskStatus::Planning,
        TaskStatus::Ready,
        TaskStatus::Running,
        TaskStatus::WaitingApproval,
        TaskStatus::WaitingDependency,
        TaskStatus::Validating,
        TaskStatus::Completed,
        TaskStatus::Failed,
        TaskStatus::Cancelled,
        TaskStatus::Expired,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            TaskStatus::Created => "CREATED",
            TaskStatus::Planning => "PLANNING",
            TaskStatus::Ready => "READY",
            TaskStatus::Running => "RUNNING",
            TaskStatus::WaitingApproval => "WAITING_APPROVAL",
            TaskStatus::WaitingDependency => "WAITING_DEPENDENCY",
            TaskStatus::Validating => "VALIDATING",
            TaskStatus::Completed => "COMPLETED",
            TaskStatus::Failed => "FAILED",
            TaskStatus::Cancelled => "CANCELLED",
            TaskStatus::Expired => "EXPIRED",
        }
    }

    /// Parse a known status strictly (case-insensitive on input; output
    /// is always the uppercase wire form). Unknown values are rejected.
    pub fn parse(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        let upper = trimmed.to_ascii_uppercase();
        match upper.as_str() {
            "CREATED" => Some(TaskStatus::Created),
            "PLANNING" => Some(TaskStatus::Planning),
            "READY" => Some(TaskStatus::Ready),
            "RUNNING" => Some(TaskStatus::Running),
            "WAITING_APPROVAL" => Some(TaskStatus::WaitingApproval),
            "WAITING_DEPENDENCY" => Some(TaskStatus::WaitingDependency),
            "VALIDATING" => Some(TaskStatus::Validating),
            "COMPLETED" => Some(TaskStatus::Completed),
            "FAILED" => Some(TaskStatus::Failed),
            "CANCELLED" => Some(TaskStatus::Cancelled),
            "EXPIRED" => Some(TaskStatus::Expired),
            _ => None,
        }
    }

    /// Parse a DB-stored value; unknown values are an error, never a
    /// silent fallback.
    pub fn from_db(value: &str) -> Result<Self, TaskError> {
        Self::parse(value)
            .ok_or_else(|| TaskError::Database(format!("unknown task status {value:?}")))
    }

    /// Terminal states: `COMPLETED`, `CANCELLED`. `FAILED` / `EXPIRED`
    /// are recoverable only through explicit retry; see
    /// [`TaskStateMachine::can_transition`].
    pub fn is_terminal(self) -> bool {
        matches!(self, TaskStatus::Completed | TaskStatus::Cancelled)
    }
}

impl std::fmt::Display for TaskStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for TaskStatus {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::parse(value).ok_or_else(|| format!("unknown task status {value:?}"))
    }
}

/// Explicit transition table (AGT-04 checkpoint; no other transitions).
pub struct TaskStateMachine;

impl TaskStateMachine {
    pub fn can_transition(from: TaskStatus, to: TaskStatus) -> bool {
        use TaskStatus::*;
        match from {
            Created => matches!(to, Planning | Cancelled | Expired),
            Planning => matches!(to, Ready | Failed | Cancelled),
            Ready => matches!(to, Running | Cancelled | Expired),
            Running => matches!(
                to,
                WaitingApproval | WaitingDependency | Validating | Failed | Cancelled | Expired
            ),
            WaitingApproval => matches!(to, Running | Failed | Cancelled | Expired),
            WaitingDependency => matches!(to, Running | Failed | Cancelled | Expired),
            Validating => matches!(to, Completed | Failed | Cancelled),
            Failed => matches!(to, Ready), // retry only; creates a new execution
            Expired => matches!(to, Ready), // retry only; creates a new execution
            Completed | Cancelled => false,
        }
    }

    /// Checked transition helper: `Ok(to)` when allowed, otherwise
    /// [`InvalidTransition`].
    pub fn checked_transition(
        from: TaskStatus,
        to: TaskStatus,
    ) -> Result<TaskStatus, InvalidTransition> {
        if Self::can_transition(from, to) {
            Ok(to)
        } else {
            Err(InvalidTransition { from, to })
        }
    }

    /// Retry source states.
    pub fn can_retry(from: TaskStatus) -> bool {
        matches!(from, TaskStatus::Failed | TaskStatus::Expired)
    }

    /// Cancel source states (plus idempotent `CANCELLED` handled by the
    /// caller); every active state with a `CANCELLED` arrow.
    pub fn can_cancel(from: TaskStatus) -> bool {
        Self::can_transition(from, TaskStatus::Cancelled)
    }
}

/// Rejected transition; nothing was written.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
#[error("invalid transition: {from} -> {to}")]
pub struct InvalidTransition {
    pub from: TaskStatus,
    pub to: TaskStatus,
}

/// Errors returned by task persistence + lifecycle operations.
#[derive(Clone, Debug, PartialEq, Error)]
pub enum TaskError {
    #[error(transparent)]
    InvalidTransition(#[from] InvalidTransition),
    #[error("version conflict: expected {expected}, current {current}")]
    VersionConflict { expected: i32, current: i32 },
    #[error("task not found")]
    NotFound,
    #[error("invalid input: {0}")]
    Validation(String),
    #[error("database error: {0}")]
    Database(String),
}

impl TaskError {
    pub fn is_already_cancelled(&self) -> bool {
        match self {
            TaskError::InvalidTransition(invalid) => invalid.from == TaskStatus::Cancelled,
            _ => false,
        }
    }

    pub fn is_invalid_transition(&self) -> bool {
        matches!(self, TaskError::InvalidTransition(_))
    }

    pub fn is_version_conflict(&self) -> bool {
        matches!(self, TaskError::VersionConflict { .. })
    }

    pub fn is_not_found(&self) -> bool {
        matches!(self, TaskError::NotFound)
    }
}

/// A persisted task.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Task {
    pub id: Uuid,
    pub project_id: Option<Uuid>,
    pub agent_id: Uuid,
    pub parent_task_id: Option<Uuid>,
    pub objective: String,
    pub success_criteria: Value,
    pub plan: Option<Value>,
    pub status: TaskStatus,
    pub priority: i32,
    pub budget: Value,
    pub usage: Value,
    pub version: i32,
    pub idempotency_key: Option<String>,
    pub created_at: DateTime<Utc>,
    pub started_at: Option<DateTime<Utc>>,
    pub ended_at: Option<DateTime<Utc>>,
    pub error: Option<Value>,
}

/// Input to create a task; ids/timestamps are assigned by the store.
#[derive(Clone, Debug, PartialEq)]
pub struct NewTask {
    pub project_id: Option<Uuid>,
    pub agent_id: Uuid,
    pub parent_task_id: Option<Uuid>,
    pub objective: String,
    pub success_criteria: Value,
    pub budget: Value,
    pub priority: i32,
    pub idempotency_key: Option<String>,
}

impl NewTask {
    pub fn validate_objective(objective: &str) -> Result<String, TaskError> {
        let trimmed = objective.trim();
        let len = trimmed.chars().count();
        if !(1..=MAX_OBJECTIVE_CHARS).contains(&len) {
            return Err(TaskError::Validation(format!(
                "objective must be 1..{MAX_OBJECTIVE_CHARS} characters (got {len})"
            )));
        }
        Ok(trimmed.to_owned())
    }
}

/// Task list filters.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TaskFilter {
    pub status: Option<TaskStatus>,
    pub agent_id: Option<Uuid>,
    pub project_id: Option<Uuid>,
}

/// Execution status (`executions.status`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ExecutionStatus {
    Running,
    Succeeded,
    Failed,
    Interrupted,
}

impl ExecutionStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            ExecutionStatus::Running => "RUNNING",
            ExecutionStatus::Succeeded => "SUCCEEDED",
            ExecutionStatus::Failed => "FAILED",
            ExecutionStatus::Interrupted => "INTERRUPTED",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.to_ascii_uppercase().as_str() {
            "RUNNING" => Some(ExecutionStatus::Running),
            "SUCCEEDED" => Some(ExecutionStatus::Succeeded),
            "FAILED" => Some(ExecutionStatus::Failed),
            "INTERRUPTED" => Some(ExecutionStatus::Interrupted),
            _ => None,
        }
    }

    pub fn from_db(value: &str) -> Result<Self, TaskError> {
        Self::parse(value)
            .ok_or_else(|| TaskError::Database(format!("unknown execution status {value:?}")))
    }
}

/// One execution attempt (`executions` row).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Execution {
    pub id: Uuid,
    pub task_id: Uuid,
    pub attempt: i32,
    pub status: ExecutionStatus,
    pub opencode_session_id: Option<String>,
    pub usage: Value,
    pub started_at: DateTime<Utc>,
    pub ended_at: Option<DateTime<Utc>>,
    pub error: Option<Value>,
}

/// Tool-call status (`tool_calls.status`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolCallStatus {
    Running,
    Succeeded,
    Failed,
    Denied,
}

impl ToolCallStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            ToolCallStatus::Running => "running",
            ToolCallStatus::Succeeded => "succeeded",
            ToolCallStatus::Failed => "failed",
            ToolCallStatus::Denied => "denied",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "running" => Some(ToolCallStatus::Running),
            "succeeded" => Some(ToolCallStatus::Succeeded),
            "failed" => Some(ToolCallStatus::Failed),
            "denied" => Some(ToolCallStatus::Denied),
            _ => None,
        }
    }

    pub fn from_db(value: &str) -> Result<Self, TaskError> {
        Self::parse(value)
            .ok_or_else(|| TaskError::Database(format!("unknown tool call status {value:?}")))
    }
}

/// One persisted tool call (`tool_calls` row).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: Uuid,
    pub execution_id: Uuid,
    pub tool_key: String,
    pub args: Value,
    pub result: Option<Value>,
    pub status: ToolCallStatus,
    pub risk: String,
    pub approval_id: Option<Uuid>,
    pub started_at: DateTime<Utc>,
    pub ended_at: Option<DateTime<Utc>>,
    pub error: Option<Value>,
    /// OpenCode tool-call id, when the event carried one (merge key).
    pub opencode_call_id: Option<String>,
    /// Owning MCP server name: `'ishtar'` for built-in gateway calls,
    /// the configured external server name for EXT-03 calls.
    #[serde(default = "default_server_name")]
    pub server_name: String,
}

fn default_server_name() -> String {
    "ishtar".to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL_PAIRS: [(TaskStatus, TaskStatus); 11] = [
        (TaskStatus::Created, TaskStatus::Created),
        (TaskStatus::Planning, TaskStatus::Planning),
        (TaskStatus::Ready, TaskStatus::Ready),
        (TaskStatus::Running, TaskStatus::Running),
        (TaskStatus::WaitingApproval, TaskStatus::WaitingApproval),
        (TaskStatus::WaitingDependency, TaskStatus::WaitingDependency),
        (TaskStatus::Validating, TaskStatus::Validating),
        (TaskStatus::Completed, TaskStatus::Completed),
        (TaskStatus::Failed, TaskStatus::Failed),
        (TaskStatus::Cancelled, TaskStatus::Cancelled),
        (TaskStatus::Expired, TaskStatus::Expired),
    ];

    fn allowed() -> Vec<(TaskStatus, TaskStatus)> {
        use TaskStatus::*;
        vec![
            (Created, Planning),
            (Created, Cancelled),
            (Created, Expired),
            (Planning, Ready),
            (Planning, Failed),
            (Planning, Cancelled),
            (Ready, Running),
            (Ready, Cancelled),
            (Ready, Expired),
            (Running, WaitingApproval),
            (Running, WaitingDependency),
            (Running, Validating),
            (Running, Failed),
            (Running, Cancelled),
            (Running, Expired),
            (WaitingApproval, Running),
            (WaitingApproval, Failed),
            (WaitingApproval, Cancelled),
            (WaitingApproval, Expired),
            (WaitingDependency, Running),
            (WaitingDependency, Failed),
            (WaitingDependency, Cancelled),
            (WaitingDependency, Expired),
            (Validating, Completed),
            (Validating, Failed),
            (Validating, Cancelled),
            (Failed, Ready),
            (Expired, Ready),
        ]
    }

    #[test]
    fn every_valid_transition_is_accepted() {
        for (from, to) in allowed() {
            assert!(
                TaskStateMachine::can_transition(from, to),
                "{from} -> {to} should be allowed"
            );
            assert_eq!(TaskStateMachine::checked_transition(from, to), Ok(to));
        }
    }

    #[test]
    fn every_invalid_transition_is_rejected() {
        let allowed = allowed();
        for from in TaskStatus::ALL {
            for to in TaskStatus::ALL {
                let expected = allowed.contains(&(from, to));
                let actual = TaskStateMachine::can_transition(from, to);
                assert_eq!(actual, expected, "{from} -> {to}: can_transition mismatch");
                if !expected {
                    let err = TaskStateMachine::checked_transition(from, to).unwrap_err();
                    assert_eq!(err.from, from);
                    assert_eq!(err.to, to);
                }
            }
        }
        // sanity: ALL_PAIRS unused guard
        let _ = ALL_PAIRS;
    }

    #[test]
    fn completed_and_cancelled_are_terminal() {
        for to in TaskStatus::ALL {
            assert!(!TaskStateMachine::can_transition(TaskStatus::Completed, to));
            assert!(!TaskStateMachine::can_transition(TaskStatus::Cancelled, to));
        }
    }

    #[test]
    fn failed_and_expired_only_leave_through_retry() {
        for to in TaskStatus::ALL {
            if to == TaskStatus::Ready {
                continue;
            }
            assert!(!TaskStateMachine::can_transition(TaskStatus::Failed, to));
            assert!(!TaskStateMachine::can_transition(TaskStatus::Expired, to));
        }
        assert!(TaskStateMachine::can_transition(
            TaskStatus::Failed,
            TaskStatus::Ready
        ));
        assert!(TaskStateMachine::can_transition(
            TaskStatus::Expired,
            TaskStatus::Ready
        ));
    }

    #[test]
    fn no_self_transitions() {
        for status in TaskStatus::ALL {
            assert!(!TaskStateMachine::can_transition(status, status));
        }
    }

    #[test]
    fn status_serializes_and_parses_uppercase() {
        assert_eq!(
            serde_json::to_string(&TaskStatus::WaitingApproval).unwrap(),
            "\"WAITING_APPROVAL\""
        );
        assert_eq!(TaskStatus::WaitingApproval.as_str(), "WAITING_APPROVAL");
        assert_eq!(
            TaskStatus::parse("WAITING_DEPENDENCY"),
            Some(TaskStatus::WaitingDependency)
        );
        assert_eq!(
            TaskStatus::parse("waiting_approval"),
            Some(TaskStatus::WaitingApproval)
        );
        assert_eq!(TaskStatus::parse("bogus"), None);
        assert_eq!(TaskStatus::parse(""), None);
        for status in TaskStatus::ALL {
            assert_eq!(TaskStatus::parse(status.as_str()), Some(status));
        }
    }

    #[test]
    fn cancel_sources_match_transition_table() {
        use TaskStatus::*;
        let cancellable = [
            Created,
            Planning,
            Ready,
            Running,
            WaitingApproval,
            WaitingDependency,
            Validating,
        ];
        for status in TaskStatus::ALL {
            assert_eq!(
                TaskStateMachine::can_cancel(status),
                cancellable.contains(&status),
                "{status}"
            );
        }
    }

    #[test]
    fn retry_sources_are_failed_and_expired() {
        for status in TaskStatus::ALL {
            let expected = matches!(status, TaskStatus::Failed | TaskStatus::Expired);
            assert_eq!(TaskStateMachine::can_retry(status), expected, "{status}");
        }
    }

    #[test]
    fn objective_validation_bounds() {
        assert!(NewTask::validate_objective("").is_err());
        assert!(NewTask::validate_objective("   ").is_err());
        assert!(NewTask::validate_objective("x").is_ok());
        assert!(NewTask::validate_objective(&"x".repeat(MAX_OBJECTIVE_CHARS)).is_ok());
        assert!(NewTask::validate_objective(&"x".repeat(MAX_OBJECTIVE_CHARS + 1)).is_err());
    }
}
