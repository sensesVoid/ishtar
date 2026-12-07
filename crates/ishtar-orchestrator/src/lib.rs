//! ISHTAR execution orchestrator (AGT-03): compiles the agent prompt,
//! creates a dedicated OpenCode session per execution, maps gateway
//! events onto ISHTAR events/statuses, and validates the outcome.
//!
//! AGT-04 owns task persistence/state transitions and AGT-05 owns
//! permission decisions; this crate drives both through injected
//! ports ([`TaskTransitionPort`], [`ApprovalRequestSink`]) and never
//! auto-approves a permission request.

pub mod adapters;
pub mod approvals;
pub mod events;
pub mod prompt;
pub mod runner;
pub mod tasks;
pub mod validation;

pub use adapters::{PgExecutionEventSink, PgTaskTransitionPort, PgToolCallSink};
pub use approvals::PgApprovalSink;
pub use events::{
    EventContext, EventStoreEventSink, MappedEvent, NewExecutionEvent, PermissionRequestInfo,
    map_event, permission_request,
};
pub use prompt::{
    MAX_INSTRUCTION_VALUE_CHARS, PromptInput, compile_prompt, instruction_entries, skill_index,
};
pub use runner::{
    ApprovalRequestRecord, ApprovalRequestSink, Budgets, CancelledApprovalRequest, ClaimedStart,
    ExecutionEventSink, ExecutionOutcome, NoopSinks, OutcomeStatus, RunTaskRequest, RunnerDeps,
    TaskPhase, TaskTransitionPort, ToolCallRecord, ToolCallSink, interrupt_execution,
    run_claimed_task, run_task,
};
pub use tasks::{CreateTask, TaskService};
pub use validation::{CapturedArtifact, ValidationInput, ValidationOutcome, validate_execution};
