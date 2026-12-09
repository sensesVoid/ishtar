//! ISHTAR persistent scheduler schema contracts + timezone-aware cron engine (AUT-01).

pub mod cron;
pub mod misfire;
pub mod recovery;
pub mod service;
pub mod workflow;
pub mod workflow_executor;
pub mod workflow_service;

pub use cron::{CronSchedule, ScheduleError};
pub use misfire::{
    DEFAULT_MAX_CATCH_UP, MISFIRE_GRACE_SECS, MisfirePlan, MisfirePolicy, is_misfired,
    max_catch_up_from, max_catch_up_from_env, missed_occurrences, plan_misfire,
};
pub use recovery::{
    HEARTBEAT_FRESH_SECS, PeerHeartbeatSnapshot, PgRecoveryRepository, StaleRecoverySnapshot,
    StartupRecoveryReport,
};
pub use service::{
    ClaimedJobRetry, ClaimedScheduledJob, JobRun, JobRunPage, NewScheduledJob,
    PgScheduleRepository, RetryPolicy, SchedulePage, SchedulePatch, ScheduleServiceError,
    ScheduledJob, error_code, is_transient_error_code, scheduled_task_idempotency_key,
    window_next_run,
};
pub use workflow::{
    ConditionOutcome, ConditionSpec, NewWorkflow, ParsedWorkflowDefinition, Workflow,
    WorkflowPatch, WorkflowRun, WorkflowServiceError, WorkflowStep, evaluate_condition,
    evaluate_condition_for_test, parse_condition, parsed_workflow, scrub_workflow_value,
    topological_indices, topological_step_ids, validate_workflow_definition, workflow_validation,
};
pub use workflow_service::{PgWorkflowRepository, WorkflowPage, WorkflowRunPage};
