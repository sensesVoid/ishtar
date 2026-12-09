//! Execution orchestrator (AGT-03): one task attempt, end to end.
//!
//! Flow (plan step order): transition `PLANNING` → resolve skills
//! (retired/missing fails before any OpenCode call) → recall memory
//! (required-scope failure fails; otherwise degrades) → compile the
//! prompt → create the dedicated OpenCode session → set instructions →
//! subscribe → transition `READY`/`RUNNING` → `gateway.prompt` →
//! consume mapped events until a terminal state → validate →
//! `COMPLETED`/`FAILED` (or `CANCELLED` on interrupt/cancel).
//!
//! Ownership seams (later work packages plug in without reshaping
//! this): task-status persistence is the injected
//! [`TaskTransitionPort`] (AGT-04 owns `TaskStatus` and the `tasks`
//! table — this module emits transitions, it does not write them),
//! `permission.asked` becomes an [`ApprovalRequestSink`] record plus
//! a `WAITING_APPROVAL` transition (AGT-05 creates/decides approvals
//! and replies to OpenCode — this module never auto-approves), tool
//! calls go to a [`ToolCallSink`], and artifacts captured from tool
//! results are returned in the [`ExecutionOutcome`] (AGT-04/AUT-04
//! persist `artifact_links`; no link table exists yet).

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use chrono::Utc;
use ishtar_core::ports::{
    CreateGatewaySession, GatewayError, GatewayEvent, GatewayEventKind, GatewayPrompt, MemoryPort,
    MemoryRetrievalRepository, ModelGateway, ModelRef, NewMemoryRetrieval, RecallRequest,
    SkillRepository,
};
use ishtar_core::services::{render_memory_block, retrieval_scope_label};
use ishtar_domain::agent::{Agent, AgentStatus, MemoryScope};
use ishtar_mcp::TokenSigner;
use serde_json::{Map, Value, json};
use tokio::sync::broadcast;
use uuid::Uuid;

use crate::events::{
    EventContext, NewExecutionEvent, error_text, map_event, message_part_event_key, payload_delta,
    payload_final_text, payload_tool_input, payload_tool_output, permission_request, tool_call_id,
    tool_key,
};
use crate::prompt::{PromptInput, compile_prompt, instruction_entries, skill_index};
use crate::validation::{CapturedArtifact, ValidationInput, extract_artifacts, validate_execution};

/// Default per-execution deadline when the agent sets none (1 hour);
/// token lifetime is the lesser of 15 minutes and this deadline.
pub const DEFAULT_MAX_DURATION: Duration = Duration::from_secs(3600);
/// Poll interval for cancellation-flag checks while awaiting events.
const CANCEL_POLL: Duration = Duration::from_millis(200);

/// Outer task phases the orchestrator drives. AGT-04 owns the
/// persisted `TaskStatus` enum; these strings are its wire form.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TaskPhase {
    Planning,
    Ready,
    Running,
    WaitingApproval,
    Validating,
    Completed,
    Failed,
    Cancelled,
}

impl TaskPhase {
    pub fn as_str(self) -> &'static str {
        match self {
            TaskPhase::Planning => "PLANNING",
            TaskPhase::Ready => "READY",
            TaskPhase::Running => "RUNNING",
            TaskPhase::WaitingApproval => "WAITING_APPROVAL",
            TaskPhase::Validating => "VALIDATING",
            TaskPhase::Completed => "COMPLETED",
            TaskPhase::Failed => "FAILED",
            TaskPhase::Cancelled => "CANCELLED",
        }
    }

    /// Map onto the persisted [`TaskStatus`](ishtar_domain::task::TaskStatus).
    pub fn task_status(self) -> ishtar_domain::task::TaskStatus {
        use ishtar_domain::task::TaskStatus;
        match self {
            TaskPhase::Planning => TaskStatus::Planning,
            TaskPhase::Ready => TaskStatus::Ready,
            TaskPhase::Running => TaskStatus::Running,
            TaskPhase::WaitingApproval => TaskStatus::WaitingApproval,
            TaskPhase::Validating => TaskStatus::Validating,
            TaskPhase::Completed => TaskStatus::Completed,
            TaskPhase::Failed => TaskStatus::Failed,
            TaskPhase::Cancelled => TaskStatus::Cancelled,
        }
    }
}

/// Terminal outcome status of one execution.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutcomeStatus {
    Completed,
    Failed,
    Cancelled,
}

impl OutcomeStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            OutcomeStatus::Completed => "COMPLETED",
            OutcomeStatus::Failed => "FAILED",
            OutcomeStatus::Cancelled => "CANCELLED",
        }
    }

    pub fn phase(self) -> TaskPhase {
        match self {
            OutcomeStatus::Completed => TaskPhase::Completed,
            OutcomeStatus::Failed => TaskPhase::Failed,
            OutcomeStatus::Cancelled => TaskPhase::Cancelled,
        }
    }
}

/// Injected task-lifecycle port (AGT-04 implements persistence,
/// versioning, and the `task.status_changed` event).
#[async_trait]
pub trait TaskTransitionPort: Send + Sync {
    /// Apply one checked transition. `Err(InvalidTransition)` for an
    /// already-cancelled task on the cancelled path is a no-op; other
    /// repository errors are surfaced, never silently swallowed.
    async fn transition(
        &self,
        task_id: Uuid,
        to: TaskPhase,
        detail: Value,
    ) -> Result<(), ishtar_domain::task::TaskError>;
}

/// Injected ISHTAR-event sink (the durable `EventStore` adapter in
/// `events.rs` is the production implementation).
#[async_trait]
pub trait ExecutionEventSink: Send + Sync {
    async fn emit(&self, event: NewExecutionEvent);
}

/// One tool call observed during execution (persisted by AGT-04's
/// `tool_calls` table through this sink).
#[derive(Clone, Debug, PartialEq)]
pub struct ToolCallRecord {
    /// OpenCode tool-call id, when the event carried one.
    pub tool_call_id: Option<String>,
    pub tool_key: String,
    pub args: Option<Value>,
    pub result: Option<Value>,
    /// `started` | `called` | `completed` | `failed`.
    pub status: String,
    pub error: Option<String>,
}

/// Injected tool-call persistence sink.
#[async_trait]
pub trait ToolCallSink: Send + Sync {
    async fn record(&self, call: ToolCallRecord);
}

/// An OpenCode `permission.asked` translated into an approval request
/// for the sink (AGT-05 owns persistence, exact-payload binding, the
/// decision API, and replying to OpenCode; runner never replies).
#[derive(Clone, Debug, PartialEq)]
pub struct ApprovalRequestRecord {
    pub request_id: Option<String>,
    pub action: Option<String>,
    pub tool_key: Option<String>,
    pub target: Option<String>,
    /// Exact permission args when the event carries them; `{}`
    /// otherwise (never invented). `_execution_token` scrubbed.
    pub args: Value,
    /// The raw OpenCode permission payload (local audit content;
    /// `_execution_token` scrubbed).
    pub payload: Value,
    pub opencode_session_id: String,
    pub execution_id: Uuid,
    pub task_id: Uuid,
    pub agent_id: Uuid,
    /// OpenCode tool-call id when the permission event carries one.
    pub opencode_call_id: Option<String>,
    /// `native` | `mcp` channels; native OpenCode permission.
    pub native: bool,
    pub mcp: bool,
    pub channel: Option<String>,
}

/// Injected approval sink.
#[async_trait]
pub trait ApprovalRequestSink: Send + Sync {
    /// Persist (or merely record) one permission request; returns the
    /// approval id when the sink created a row.
    async fn permission_asked(&self, request: ApprovalRequestRecord) -> Option<Uuid>;

    /// AGT-05 cancellation/disconnection: pending approvals for a
    /// cancelled task end (no `WAITING_APPROVAL` left; no duplicate
    /// event; no-op when already decided). `reason` is bounded +
    /// secret-safe. Returns cancelled native permission requests
    /// that can be answered `reject` when ids are known.
    async fn cancel_for_task(
        &self,
        _task_id: Uuid,
        _reason: Option<String>,
    ) -> Vec<CancelledApprovalRequest> {
        Vec::new()
    }
}

/// One cancelled native permission request that can be answered
/// `reject`, when its `request_id` + `opencode_session_id` are known.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CancelledApprovalRequest {
    pub native: bool,
    pub mcp: bool,
    pub request_id: Option<String>,
    pub opencode_session_id: Option<String>,
}

/// No-op sinks for compositions that persist nothing yet (tests, and
/// the pre-AGT-04 worker).
#[derive(Clone, Copy, Debug, Default)]
pub struct NoopSinks;

#[async_trait]
impl TaskTransitionPort for NoopSinks {
    async fn transition(
        &self,
        _task_id: Uuid,
        _to: TaskPhase,
        _detail: Value,
    ) -> Result<(), ishtar_domain::task::TaskError> {
        Ok(())
    }
}

#[async_trait]
impl ExecutionEventSink for NoopSinks {
    async fn emit(&self, _event: NewExecutionEvent) {}
}

#[async_trait]
impl ToolCallSink for NoopSinks {
    async fn record(&self, _call: ToolCallRecord) {}
}

#[async_trait]
impl ApprovalRequestSink for NoopSinks {
    async fn permission_asked(&self, _request: ApprovalRequestRecord) -> Option<Uuid> {
        None
    }

    async fn cancel_for_task(
        &self,
        _task_id: Uuid,
        _reason: Option<String>,
    ) -> Vec<CancelledApprovalRequest> {
        Vec::new()
    }
}

/// Parsed agent/task budgets. Keys follow the AGT-01 accepted limit
/// names (`max_tool_calls`, `max_duration_ms`/`duration_ms`/
/// `timeout_ms`/`max_runtime_ms`, `max_tokens`/`token_budget`/
/// `tokens`, `max_cost_usd`/`max_cost`/`cost_usd`/`budget_usd`);
/// the task budget object overrides the agent limits key-by-key.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Budgets {
    pub max_tool_calls: Option<u64>,
    pub max_duration_ms: Option<u64>,
    pub max_tokens: Option<u64>,
    pub max_cost_usd: Option<f64>,
}

impl Budgets {
    pub fn parse(agent_limits: &Value, task_budget: &Value) -> Self {
        let get = |key: &str| task_budget.get(key).or_else(|| agent_limits.get(key));
        let int = |keys: &[&str]| keys.iter().find_map(|key| get(key).and_then(Value::as_u64));
        Self {
            max_tool_calls: int(&["max_tool_calls", "tool_calls"]),
            max_duration_ms: int(&[
                "max_duration_ms",
                "duration_ms",
                "timeout_ms",
                "max_runtime_ms",
            ]),
            max_tokens: int(&["max_tokens", "token_budget", "tokens"]),
            max_cost_usd: ["max_cost_usd", "max_cost", "cost_usd", "budget_usd"]
                .iter()
                .find_map(|key| get(key).and_then(Value::as_f64)),
        }
    }

    /// Effective deadline: the configured duration, else the default.
    pub fn max_duration(&self) -> Duration {
        self.max_duration_ms
            .map(Duration::from_millis)
            .filter(|duration| !duration.is_zero())
            .unwrap_or(DEFAULT_MAX_DURATION)
    }
}

/// Dependencies of [`run_task`]. All ports are injected; `memory` /
/// `retrievals` / `signer` are optional so unit compositions can run
/// skill-free, memory-free executions (recall then degrades in the
/// documented way, and MCP calls stay unauthorized without a signer).
pub struct RunnerDeps {
    pub gateway: Arc<dyn ModelGateway>,
    pub skills: Arc<dyn SkillRepository>,
    pub memory: Option<Arc<dyn MemoryPort>>,
    pub retrievals: Option<Arc<dyn MemoryRetrievalRepository>>,
    pub transitions: Arc<dyn TaskTransitionPort>,
    pub events: Arc<dyn ExecutionEventSink>,
    pub tool_calls: Arc<dyn ToolCallSink>,
    pub approvals: Arc<dyn ApprovalRequestSink>,
    pub signer: Option<TokenSigner>,
}

/// Input to [`run_task`]: one task attempt.
pub struct RunTaskRequest {
    pub task_id: Uuid,
    pub execution_id: Uuid,
    pub agent: Agent,
    pub project_id: Option<Uuid>,
    /// Project instructions/context text, when the task has a project.
    pub project_context: Option<String>,
    pub objective: String,
    pub success_criteria: Value,
    /// Task budget object (overrides agent limits key-by-key).
    pub budget: Value,
    /// Set to interrupt the execution (checked while awaiting events,
    /// and honoured by the gateway `ExecutionInterrupted` event).
    pub cancel: Option<Arc<AtomicBool>>,
}

/// Terminal result of one execution.
#[derive(Clone, Debug, PartialEq)]
pub struct ExecutionOutcome {
    pub task_id: Uuid,
    pub execution_id: Uuid,
    pub status: OutcomeStatus,
    /// Accumulated final assistant text (never contains the token).
    pub final_summary: String,
    /// Artifacts created by tool calls, for AGT-04/AUT-04 linking.
    pub artifacts: Vec<CapturedArtifact>,
    /// Latest accumulated usage object.
    pub usage: Value,
    pub tool_calls: Vec<ToolCallRecord>,
    /// Structured error `{code, message, ...}` when not completed.
    pub error: Option<Value>,
    /// OpenCode session id created for this execution, when created.
    pub opencode_session_id: Option<String>,
}

/// Which checked starting point a claimed task enters at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClaimedStart {
    /// Claimed `CREATED -> PLANNING`; runner continues `PLANNING ->
    /// READY -> RUNNING`.
    Planning,
    /// Claimed `READY -> RUNNING` (manual retry); runner starts
    /// consuming at `RUNNING`.
    Running,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RunMode {
    Fresh,
    ClaimedPlanning,
    ClaimedRunning,
}

/// Run one task execution end to end (`CREATED` path). Always returns
/// an outcome — failures (including pre-flight skill/memory/gateway
/// errors) are encoded in it, never panicked or swallowed, and the
/// matching terminal transition is emitted through the transition
/// port.
pub async fn run_task(deps: &RunnerDeps, request: RunTaskRequest) -> ExecutionOutcome {
    run_internal(deps, request, RunMode::Fresh).await
}

/// Run one already-claimed task execution. `start` records which
/// checked claim the worker applied (`CREATED -> PLANNING` or
/// `READY -> RUNNING`); the runner skips transitions that are already
/// applied and must not attempt `READY->PLANNING`, `CREATED->...`, or
/// `READY->READY`. Preflight failures fail from the current `PLANNING`
/// / `RUNNING` state; cancellation short-circuits further transitions.
pub async fn run_claimed_task(
    deps: &RunnerDeps,
    request: RunTaskRequest,
    start: ClaimedStart,
) -> ExecutionOutcome {
    let mode = match start {
        ClaimedStart::Planning => RunMode::ClaimedPlanning,
        ClaimedStart::Running => RunMode::ClaimedRunning,
    };
    run_internal(deps, request, mode).await
}

fn cancel_requested(request: &RunTaskRequest) -> bool {
    request
        .cancel
        .as_ref()
        .is_some_and(|flag| flag.load(Ordering::SeqCst))
}

async fn emit_transition(
    deps: &RunnerDeps,
    task_id: Uuid,
    to: TaskPhase,
    detail: Value,
) -> Result<(), ishtar_domain::task::TaskError> {
    deps.transitions.transition(task_id, to, detail).await
}

fn repository_error_value(error: &ishtar_domain::task::TaskError, code: &str) -> Value {
    json!({
        "code": code,
        "message": error.to_string(),
    })
}

async fn run_internal(
    deps: &RunnerDeps,
    request: RunTaskRequest,
    mode: RunMode,
) -> ExecutionOutcome {
    let task_id = request.task_id;
    let execution_id = request.execution_id;
    let agent = &request.agent;
    let mut outcome = ExecutionOutcome {
        task_id,
        execution_id,
        status: OutcomeStatus::Failed,
        final_summary: String::new(),
        artifacts: Vec::new(),
        usage: json!({}),
        tool_calls: Vec::new(),
        error: None,
        opencode_session_id: None,
    };

    // Cancellation short-circuit: already-cancelled tasks never reach
    // preflight or OpenCode; no further transitions are attempted
    // beyond the (no-op) terminal `CANCELLED`.
    if cancel_requested(&request) {
        return cancelled(deps, &mut outcome).await;
    }

    match mode {
        RunMode::Fresh => {
            if let Err(error) = emit_transition(deps, task_id, TaskPhase::Planning, json!({})).await
            {
                return repository_failure(&mut outcome, error);
            }
        }
        RunMode::ClaimedPlanning | RunMode::ClaimedRunning => {}
    }

    // Agent status gate: paused/disabled agents never reach OpenCode.
    if agent.status != AgentStatus::Active {
        if cancel_requested(&request) {
            return cancelled(deps, &mut outcome).await;
        }
        return fail(
            deps,
            &mut outcome,
            "agent_not_active",
            format!("agent is {}", agent.status.as_str()),
        )
        .await;
    }

    // Skills: resolve summaries only; missing/retired fails the task
    // BEFORE any OpenCode call (plan test). Bodies are never loaded.
    let resolved = match deps.skills.resolve(&agent.skill_ids).await {
        Ok(resolved) => resolved,
        Err(error) => {
            if cancel_requested(&request) {
                return cancelled(deps, &mut outcome).await;
            }
            let code = if error.is_unavailable() {
                "memory_unavailable"
            } else {
                error.code()
            };
            return fail(deps, &mut outcome, code, error.to_string()).await;
        }
    };
    if !resolved.missing.is_empty() || !resolved.retired.is_empty() {
        if cancel_requested(&request) {
            return cancelled(deps, &mut outcome).await;
        }
        let mut detail = serde_json::Map::new();
        detail.insert("missing".to_owned(), json!(resolved.missing));
        detail.insert("retired".to_owned(), json!(resolved.retired));
        return fail_value(
            deps,
            &mut outcome,
            json!({
                "code": "invalid_skill_refs",
                "message": "agent references missing or retired skills",
                "details": detail,
            }),
        )
        .await;
    }
    let skills = resolved.found;

    // Memory recall: query = objective (plan). Skill bodies are
    // excluded (include_skills=false) — the compact index + get_skill
    // are the only skill paths. Required scope fails the task when
    // recall is unavailable; other scopes degrade to no memory.
    let required = agent.memory_scope == MemoryScope::Required;
    let mut memory_block: Option<String> = None;
    if let Some(memory) = &deps.memory {
        let recall = memory
            .recall(RecallRequest {
                project_id: request.project_id,
                query: request.objective.clone(),
                budget_tokens: None,
                include_skills: false,
            })
            .await;
        match recall {
            Ok(packet) => {
                // Provenance row first (MEM-03 rule: memory is only
                // injected when its retrieval row exists — when a
                // repository is wired; persistence failure degrades
                // rather than injecting unprovenanced memory).
                let mut inject = true;
                if let Some(retrievals) = &deps.retrievals {
                    let new = NewMemoryRetrieval {
                        session_id: None,
                        task_id: Some(task_id),
                        project_id: request.project_id,
                        scope: retrieval_scope_label(&packet, request.project_id),
                        query: request.objective.clone(),
                        items: packet.items.clone(),
                        tokens: packet.tokens,
                        degraded: packet.degraded,
                    };
                    match retrievals.create(new).await {
                        Ok(row) => {
                            let _ = deps
                                .events
                                .emit(NewExecutionEvent {
                                    r#type: "memory.retrieved".to_owned(),
                                    aggregate_type: "task".to_owned(),
                                    aggregate_id: task_id,
                                    data: json!({
                                        "retrieval_id": row.id,
                                        "count": packet.items.len(),
                                        "tokens": packet.tokens,
                                        "degraded": packet.degraded,
                                        "task_id": task_id,
                                    }),
                                })
                                .await;
                        }
                        Err(error) => {
                            tracing::warn!(task_id = %task_id, error = %error, "failed to persist memory retrieval");
                            inject = false;
                        }
                    }
                }
                if inject && !packet.items.is_empty() {
                    memory_block = Some(render_memory_block(&packet));
                }
            }
            Err(error) => {
                tracing::warn!(task_id = %task_id, code = error.code(), "memory recall failed");
                if cancel_requested(&request) {
                    return cancelled(deps, &mut outcome).await;
                }
                if required {
                    return fail(deps, &mut outcome, error.code(), error.to_string()).await;
                }
            }
        }
    } else if required {
        if cancel_requested(&request) {
            return cancelled(deps, &mut outcome).await;
        }
        return fail(
            deps,
            &mut outcome,
            "memory_unavailable",
            "memory scope is required but no memory port is wired",
        )
        .await;
    }

    let budgets = Budgets::parse(&agent.limits, &request.budget);
    let deadline = budgets.max_duration();

    // Per-execution MCP token (prompt-only; never persisted/emitted).
    let execution_token = deps.signer.as_ref().map(|signer| {
        let ttl = (deadline.as_secs() as i64).clamp(1, ishtar_mcp::DEFAULT_TOKEN_TTL_SECS);
        signer.sign_for(
            execution_id,
            task_id,
            agent.id,
            request.project_id,
            Utc::now().timestamp(),
            ttl,
        )
    });

    let prompt_input = PromptInput {
        agent: &agent.config(),
        project_context: request.project_context.as_deref(),
        memory_block: memory_block.as_deref(),
        skills: &skills,
        objective: &request.objective,
        success_criteria: &request.success_criteria,
        execution_token: execution_token.as_deref(),
    };
    let compiled = compile_prompt(&prompt_input);
    let entries = instruction_entries(&prompt_input);

    // Cancellation before session creation.
    if cancel_requested(&request) {
        return cancelled(deps, &mut outcome).await;
    }

    // Dedicated OpenCode session with the agent's model.
    let model = agent_model(agent);
    let session = match deps
        .gateway
        .create_session(CreateGatewaySession {
            title: Some(format!("ishtar task {task_id} execution {execution_id}")),
            model: model.clone(),
            agent: None,
            metadata: json!({
                "ishtar_task_id": task_id,
                "ishtar_execution_id": execution_id,
                "ishtar_agent_id": agent.id,
            }),
        })
        .await
    {
        Ok(session) => session,
        Err(error) => {
            if cancel_requested(&request) {
                return cancelled(deps, &mut outcome).await;
            }
            return fail_gateway(deps, &mut outcome, &error).await;
        }
    };
    let opencode_session_id = session.id.clone();
    outcome.opencode_session_id = Some(opencode_session_id.clone());

    // Cancellation after session creation, before instructions.
    if cancel_requested(&request) {
        let _ = interrupt_execution(&*deps.gateway, &opencode_session_id).await;
        return cancelled(deps, &mut outcome).await;
    }

    if let Err(error) = deps
        .gateway
        .set_instructions(&opencode_session_id, entries)
        .await
    {
        if cancel_requested(&request) {
            let _ = interrupt_execution(&*deps.gateway, &opencode_session_id).await;
            return cancelled(deps, &mut outcome).await;
        }
        return fail_gateway(deps, &mut outcome, &error).await;
    }

    // Subscribe BEFORE prompting (broadcasts have no replay — COR-03).
    let mut receiver = deps.gateway.subscribe();

    match mode {
        RunMode::ClaimedRunning => {}
        RunMode::Fresh | RunMode::ClaimedPlanning => {
            if cancel_requested(&request) {
                let _ = interrupt_execution(&*deps.gateway, &opencode_session_id).await;
                return cancelled(deps, &mut outcome).await;
            }
            if let Err(error) = emit_transition(deps, task_id, TaskPhase::Ready, json!({})).await {
                return repository_failure(&mut outcome, error);
            }
            if cancel_requested(&request) {
                let _ = interrupt_execution(&*deps.gateway, &opencode_session_id).await;
                return cancelled(deps, &mut outcome).await;
            }
            if let Err(error) = emit_transition(deps, task_id, TaskPhase::Running, json!({})).await
            {
                return repository_failure(&mut outcome, error);
            }
        }
    }

    if cancel_requested(&request) {
        let _ = interrupt_execution(&*deps.gateway, &opencode_session_id).await;
        return cancelled(deps, &mut outcome).await;
    }

    let prompt_result = deps
        .gateway
        .prompt(
            &opencode_session_id,
            GatewayPrompt {
                text: compiled,
                model,
                agent: None,
                skills: Vec::new(),
                files: Vec::new(),
                idempotency_key: Uuid::now_v7(),
            },
        )
        .await;
    if let Err(error) = prompt_result {
        if cancel_requested(&request) {
            let _ = interrupt_execution(&*deps.gateway, &opencode_session_id).await;
            return cancelled(deps, &mut outcome).await;
        }
        return fail_gateway(deps, &mut outcome, &error).await;
    }

    let ctx = EventContext {
        execution_id,
        task_id,
        agent_id: agent.id,
        project_id: request.project_id,
    };

    let result = consume_until_terminal(ConsumeArgs {
        deps,
        request: &request,
        ctx: &ctx,
        budgets,
        deadline,
        opencode_session_id: &opencode_session_id,
        receiver: &mut receiver,
        outcome: &mut outcome,
    })
    .await;

    if cancel_requested(&request) {
        // Cancellation wins; short-circuit further transitions. The
        // interrupt itself was already issued by the consumer.
        return cancelled(deps, &mut outcome).await;
    }

    match result {
        Terminal::Succeeded => {
            if let Err(error) = emit_transition(
                deps,
                task_id,
                TaskPhase::Validating,
                json!({ "opencode_session_id": opencode_session_id }),
            )
            .await
            {
                return repository_failure(&mut outcome, error);
            }
            let validation = validate_execution(&ValidationInput {
                execution_succeeded: true,
                final_summary: &outcome.final_summary,
                artifacts: &outcome.artifacts,
                success_criteria: &request.success_criteria,
            });
            let artifact_ids = outcome
                .artifacts
                .iter()
                .map(|a| a.artifact_id)
                .collect::<Vec<_>>();
            if validation.ok {
                outcome.status = OutcomeStatus::Completed;
                outcome.error = None;
                let detail = json!({
                    "artifacts": artifact_ids,
                    "artifact_ids": artifact_ids,
                    "usage": outcome.usage.clone(),
                });
                if let Err(error) =
                    emit_transition(deps, task_id, TaskPhase::Completed, detail).await
                {
                    return repository_failure(&mut outcome, error);
                }
            } else {
                outcome.status = OutcomeStatus::Failed;
                outcome.error = Some(validation.error_value());
                if let Err(error) = emit_transition(
                    deps,
                    task_id,
                    TaskPhase::Failed,
                    json!({
                        "error": outcome.error.clone().unwrap_or(Value::Null),
                        "usage": outcome.usage.clone(),
                        "artifacts": artifact_ids,
                    }),
                )
                .await
                {
                    return repository_failure(&mut outcome, error);
                }
            }
        }
        Terminal::Failed(error) => {
            outcome.status = OutcomeStatus::Failed;
            outcome.error = Some(error.clone());
            if let Err(err) = emit_transition(
                deps,
                task_id,
                TaskPhase::Failed,
                json!({ "error": error, "usage": outcome.usage.clone() }),
            )
            .await
            {
                return repository_failure(&mut outcome, err);
            }
        }
        Terminal::Cancelled => {
            return cancelled(deps, &mut outcome).await;
        }
    }
    outcome
}

fn repository_failure(
    outcome: &mut ExecutionOutcome,
    error: ishtar_domain::task::TaskError,
) -> ExecutionOutcome {
    let persistence = repository_error_value(&error, "repository_error");
    outcome.status = OutcomeStatus::Failed;
    // Keep any original error, attach persistence error; never hide
    // repository errors.
    match outcome.error.take() {
        Some(original) => {
            outcome.error = Some(json!({
                "code": "repository_error",
                "message": persistence["message"],
                "cause": original,
            }));
        }
        None => outcome.error = Some(persistence),
    }
    outcome.clone()
}

async fn cancelled(deps: &RunnerDeps, outcome: &mut ExecutionOutcome) -> ExecutionOutcome {
    outcome.status = OutcomeStatus::Cancelled;
    outcome.error = Some(json!({ "code": "cancelled", "message": "execution cancelled" }));
    let task_id = outcome.task_id;
    // AGT-05: no approvals left pending; cancellation/disconnection
    // observed; approvals already decided are no-ops; never leave
    // `WAITING_APPROVAL` forever. `approval_cancelled` for MCP; native
    // permission replies are answered `reject` by `PgApprovalSink`.
    let cancelled_approvals = deps
        .approvals
        .cancel_for_task(task_id, Some("cancelled".to_owned()))
        .await;
    for approval in cancelled_approvals {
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
            let _ = deps
                .gateway
                .reply_permission(&session_id, &request_id, "reject")
                .await;
        }
    }
    match emit_transition(deps, task_id, TaskPhase::Cancelled, json!({})).await {
        Ok(()) => {}
        Err(error) if error.is_already_cancelled() => {
            // Runner terminal `CANCELLED` on an already-cancelled
            // task is a no-op, not an error.
        }
        Err(error) if error.is_invalid_transition() => {
            // `CANCELLED` short-circuit: nothing further was applied.
            // An invalid transition from a terminal state other than
            // already-cancelled is surfaced, not hidden.
            let persistence = repository_error_value(&error, "repository_error");
            outcome.error = Some(json!({
                "code": "cancelled",
                "message": "execution cancelled",
                "persistence_error": persistence,
            }));
        }
        Err(error) => {
            let persistence = repository_error_value(&error, "repository_error");
            outcome.error = Some(json!({
                "code": "cancelled",
                "message": "execution cancelled",
                "persistence_error": persistence,
            }));
        }
    }
    outcome.clone()
}

/// Interrupt a running OpenCode session (cancel path for callers that
/// own the session id — AGT-04's cancel endpoint). Best-effort:
/// already-idle/gone sessions are success.
pub async fn interrupt_execution(
    gateway: &dyn ModelGateway,
    opencode_session_id: &str,
) -> Result<(), GatewayError> {
    match gateway.interrupt(opencode_session_id).await {
        Ok(()) => Ok(()),
        Err(GatewayError::NotFound(_) | GatewayError::Conflict(_)) => Ok(()),
        Err(error) => Err(error),
    }
}

fn agent_model(agent: &Agent) -> Option<ModelRef> {
    match (&agent.model_provider, &agent.model_id) {
        (Some(provider), Some(model))
            if !provider.trim().is_empty() && !model.trim().is_empty() =>
        {
            Some(ModelRef {
                provider_id: provider.clone(),
                model_id: model.clone(),
                variant: None,
            })
        }
        _ => None,
    }
}

async fn fail(
    deps: &RunnerDeps,
    outcome: &mut ExecutionOutcome,
    code: &str,
    message: impl Into<String>,
) -> ExecutionOutcome {
    fail_value(
        deps,
        outcome,
        json!({ "code": code, "message": message.into() }),
    )
    .await
}

async fn fail_gateway(
    deps: &RunnerDeps,
    outcome: &mut ExecutionOutcome,
    error: &GatewayError,
) -> ExecutionOutcome {
    fail_value(deps, outcome, error.stable_details()).await
}

async fn fail_value(
    deps: &RunnerDeps,
    outcome: &mut ExecutionOutcome,
    error: Value,
) -> ExecutionOutcome {
    outcome.status = OutcomeStatus::Failed;
    outcome.error = Some(error.clone());
    let detail = json!({
        "error": error,
        "usage": outcome.usage.clone(),
    });
    match deps
        .transitions
        .transition(outcome.task_id, TaskPhase::Failed, detail)
        .await
    {
        Ok(()) => {}
        Err(err) if err.is_already_cancelled() => {
            // `fail()` tolerates an already-cancelled task no-op: a
            // concurrent cancel already moved the task to `CANCELLED`;
            // it must not overwrite `CANCELLED` nor hide cancellation.
            outcome.status = OutcomeStatus::Cancelled;
            outcome.error = Some(json!({ "code": "cancelled", "message": "execution cancelled" }));
        }
        Err(err) => {
            // Never hide repository errors; keep the original error
            // plus the persistence error.
            let persistence = repository_error_value(&err, "repository_error");
            outcome.error = Some(json!({
                "code": error.get("code").and_then(Value::as_str).unwrap_or("task_failed").to_owned(),
                "message": error.get("message").and_then(Value::as_str).unwrap_or("task failed").to_owned(),
                "cause": error,
                "persistence_error": persistence,
            }));
        }
    }
    outcome.clone()
}

enum Terminal {
    Succeeded,
    Failed(Value),
    Cancelled,
}

struct ConsumeArgs<'a> {
    deps: &'a RunnerDeps,
    request: &'a RunTaskRequest,
    ctx: &'a EventContext,
    budgets: Budgets,
    deadline: Duration,
    opencode_session_id: &'a str,
    receiver: &'a mut broadcast::Receiver<GatewayEvent>,
    outcome: &'a mut ExecutionOutcome,
}

/// Consume mapped events until a terminal gateway state, budget
/// breach, deadline, or cancellation. Updates `outcome` accumulation
/// (summary, artifacts, usage, tool calls) in place.
#[allow(clippy::too_many_lines)]
async fn consume_until_terminal(args: ConsumeArgs<'_>) -> Terminal {
    let deps = args.deps;
    let outcome = args.outcome;
    let started_at = tokio::time::Instant::now();
    let mut started_tool_calls: HashSet<String> = HashSet::new();
    let mut counted_tool_calls: HashSet<String> = HashSet::new();
    // AUT-06 reconnect replay dedupe: gateway event ids seen, plus
    // message/part keys and terminal tool-call keys for redeliveries
    // that arrive under fresh event ids.
    let mut seen_gateway_event_ids: HashSet<String> = HashSet::new();
    let mut seen_replay_keys: HashSet<String> = HashSet::new();
    let mut synthetic_call_counter = 0usize;
    let mut waiting_approval = false;
    let mut usage_totals: Map<String, Value> = Map::new();

    loop {
        if args
            .request
            .cancel
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::SeqCst))
        {
            let _ = interrupt_execution(&*deps.gateway, args.opencode_session_id).await;
            return Terminal::Cancelled;
        }
        if started_at.elapsed() >= args.deadline {
            let _ = interrupt_execution(&*deps.gateway, args.opencode_session_id).await;
            return Terminal::Failed(json!({
                "code": "budget_exceeded",
                "message": "execution duration budget exceeded",
                "details": { "budget": "max_duration" },
            }));
        }

        let received = tokio::time::timeout(CANCEL_POLL, args.receiver.recv()).await;
        let event = match received {
            Ok(Ok(event)) => event,
            Ok(Err(broadcast::error::RecvError::Lagged(skipped))) => {
                tracing::warn!(execution_id = %args.ctx.execution_id, skipped, "gateway event consumer lagged");
                continue;
            }
            Ok(Err(broadcast::error::RecvError::Closed)) => {
                return Terminal::Failed(json!({
                    "code": "gateway_stream_closed",
                    "message": "gateway event stream closed before execution completed",
                }));
            }
            Err(_) => continue, // poll tick: re-check cancel/deadline
        };

        // Filter to this execution's dedicated session.
        if event.session_id.as_deref() != Some(args.opencode_session_id) {
            continue;
        }

        // AUT-06 duplicate replay after reconnect (I-2): a nonempty
        // gateway event id is trusted — dedupe by that id alone, so
        // legitimately repeated chunks with distinct ids are never
        // dropped. Message/part and terminal tool-call keys are
        // recorded from every event but only *matched* for id-less
        // events (the ones that cannot prove they are new).
        let replay_key = message_part_event_key(&event.kind, &event.payload).or_else(|| {
            if matches!(
                event.kind,
                GatewayEventKind::ToolSucceeded | GatewayEventKind::ToolFailed
            ) {
                tool_call_id(&event.payload)
                    .map(|id| format!("tool-terminal:{:?}:{id}", event.kind))
            } else {
                None
            }
        });
        if let Some(event_id) = event.event_id.as_deref().filter(|id| !id.is_empty()) {
            if !seen_gateway_event_ids.insert(event_id.to_owned()) {
                continue;
            }
            if let Some(key) = replay_key {
                seen_replay_keys.insert(key);
            }
        } else if let Some(key) = replay_key
            && !seen_replay_keys.insert(key)
        {
            continue;
        }

        // Tool-budget accounting (unique calls; `called` must not
        // double-count a `started` call).
        let is_tool_event = matches!(
            event.kind,
            GatewayEventKind::ToolInputStarted
                | GatewayEventKind::ToolCalled
                | GatewayEventKind::ToolSucceeded
                | GatewayEventKind::ToolFailed
        );
        if is_tool_event {
            let call_key = tool_call_id(&event.payload).unwrap_or_else(|| {
                synthetic_call_counter += 1;
                format!("__call_{synthetic_call_counter}")
            });
            if matches!(
                event.kind,
                GatewayEventKind::ToolInputStarted | GatewayEventKind::ToolCalled
            ) && counted_tool_calls.insert(call_key.clone())
                && let Some(max) = args.budgets.max_tool_calls
                && (counted_tool_calls.len() as u64) > max
            {
                let _ = interrupt_execution(&*deps.gateway, args.opencode_session_id).await;
                return Terminal::Failed(json!({
                    "code": "budget_exceeded",
                    "message": "tool-call budget exceeded",
                    "details": { "budget": "max_tool_calls", "max_tool_calls": max },
                }));
            }
        }

        // Emit mapped ISHTAR events (deduping tool started/called).
        // `approval.requested` for `permission.asked` is emitted by
        // [`ApprovalRequestSink`]'s transaction instead — never a
        // duplicate runner-mapped event for native OpenCode.
        let is_permission_asked = matches!(event.kind, GatewayEventKind::PermissionAsked);
        let execution_succeeded = matches!(event.kind, GatewayEventKind::ExecutionSucceeded);
        let artifact_ids = if execution_succeeded {
            outcome
                .artifacts
                .iter()
                .map(|a| a.artifact_id)
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        for mut mapped in map_event(&event, args.ctx) {
            let is_duplicate_tool_start = mapped.r#type == "tool_call.started"
                && matches!(event.kind, GatewayEventKind::ToolCalled)
                && mapped
                    .data
                    .get("tool_call_id")
                    .and_then(Value::as_str)
                    .is_some_and(|id| started_tool_calls.contains(id));
            let is_duplicate_approval_requested =
                is_permission_asked && mapped.r#type == "approval.requested";
            if execution_succeeded && mapped.r#type == "execution.completed" {
                // Artifact ids captured from tool results + final usage
                // travel in `execution.completed` (no artifact-link
                // table; preserve `ExecutionOutcome.artifacts`).
                if let Some(object) = mapped.data.as_object_mut() {
                    object.insert("artifacts".to_owned(), json!(artifact_ids));
                    object.insert("artifact_ids".to_owned(), json!(artifact_ids));
                    object.insert("usage".to_owned(), outcome.usage.clone());
                    object.insert("summary".to_owned(), json!(outcome.final_summary));
                }
            }
            if !is_duplicate_tool_start && !is_duplicate_approval_requested {
                deps.events
                    .emit(NewExecutionEvent {
                        r#type: mapped.r#type.clone(),
                        aggregate_type: if mapped.r#type == "memory.retrieved" {
                            "task".to_owned()
                        } else {
                            "execution".to_owned()
                        },
                        aggregate_id: if mapped.r#type == "memory.retrieved" {
                            args.ctx.task_id
                        } else {
                            args.ctx.execution_id
                        },
                        data: mapped.data.clone(),
                    })
                    .await;
            }
        }

        match &event.kind {
            GatewayEventKind::TextDelta => {
                if let Some(delta) = payload_delta(&event.payload) {
                    outcome.final_summary.push_str(delta);
                }
            }
            GatewayEventKind::TextEnded => {
                if outcome.final_summary.trim().is_empty()
                    && let Some(text) = payload_final_text(&event.payload)
                {
                    outcome.final_summary = text.to_owned();
                }
            }
            GatewayEventKind::ToolInputStarted | GatewayEventKind::ToolCalled => {
                if let Some(id) = tool_call_id(&event.payload) {
                    started_tool_calls.insert(id);
                }
                record_tool_call(deps, outcome, &event, "started").await;
            }
            GatewayEventKind::ToolSucceeded => {
                if let Some(output) = payload_tool_output(&event.payload) {
                    for artifact in extract_artifacts(&output) {
                        if !outcome
                            .artifacts
                            .iter()
                            .any(|existing| existing.artifact_id == artifact.artifact_id)
                        {
                            outcome.artifacts.push(artifact);
                        }
                    }
                }
                record_tool_call(deps, outcome, &event, "completed").await;
            }
            GatewayEventKind::ToolFailed => {
                record_tool_call(deps, outcome, &event, "failed").await;
            }
            GatewayEventKind::PermissionAsked => {
                let info = permission_request(&event.payload);
                let approval_id = deps
                    .approvals
                    .permission_asked(ApprovalRequestRecord {
                        request_id: info.request_id.clone(),
                        action: info.action.clone(),
                        tool_key: info.tool_key.clone(),
                        target: info.target.clone(),
                        args: crate::events::permission_args(&event.payload),
                        payload: crate::events::scrub_execution_token(event.payload.clone()),
                        opencode_session_id: args.opencode_session_id.to_owned(),
                        execution_id: args.ctx.execution_id,
                        task_id: args.ctx.task_id,
                        agent_id: args.ctx.agent_id,
                        opencode_call_id: crate::events::permission_tool_call_id(&event.payload),
                        native: true,
                        mcp: false,
                        channel: Some("native_opencode".to_owned()),
                    })
                    .await;
                if args
                    .request
                    .cancel
                    .as_ref()
                    .is_some_and(|flag| flag.load(Ordering::SeqCst))
                {
                    return Terminal::Cancelled;
                }
                // `approval.requested` is emitted by the approval
                // sink's transaction; don't emit a duplicate mapped
                // event. No auto-reply: AGT-05 human decision answers
                // OpenCode.
                match emit_transition(
                    deps,
                    args.ctx.task_id,
                    TaskPhase::WaitingApproval,
                    json!({
                        "request_id": info.request_id,
                        "action": info.action,
                        "tool_key": info.tool_key,
                        "target": info.target,
                        "approval_id": approval_id,
                        "native": true,
                        "mcp": false,
                        "channel": "native_opencode",
                    }),
                )
                .await
                {
                    Ok(()) => {}
                    Err(error) if error.is_already_cancelled() => return Terminal::Cancelled,
                    // no `WAITING_APPROVAL` current; don't fail runner
                    Err(error) if error.is_invalid_transition() => {}
                    Err(error) => {
                        return Terminal::Failed(repository_error_value(
                            &error,
                            "repository_error",
                        ));
                    }
                }
                waiting_approval = true;
            }
            GatewayEventKind::PermissionReplied => {
                if args
                    .request
                    .cancel
                    .as_ref()
                    .is_some_and(|flag| flag.load(Ordering::SeqCst))
                {
                    return Terminal::Cancelled;
                }
                // Keep `PermissionReplied` handling; lenient when no
                // `WAITING_APPROVAL` currently (e.g. already resumed
                // by the AGT-05 decision API) and no-op when task was
                // cancelled externally. `waiting_approval` is local
                // bookkeeping, not a gate.
                let _ = waiting_approval;
                match emit_transition(deps, args.ctx.task_id, TaskPhase::Running, json!({})).await {
                    Ok(()) => {}
                    Err(error) if error.is_already_cancelled() => return Terminal::Cancelled,
                    Err(error) if error.is_invalid_transition() => {}
                    Err(error) => {
                        return Terminal::Failed(repository_error_value(
                            &error,
                            "repository_error",
                        ));
                    }
                }
                waiting_approval = false;
            }
            GatewayEventKind::UsageRecorded => {
                merge_usage(&event.payload, &mut usage_totals);
                outcome.usage = Value::Object(usage_totals.clone());
                if let Some(reason) = token_budget_breach(&usage_totals, args.budgets) {
                    let _ = interrupt_execution(&*deps.gateway, args.opencode_session_id).await;
                    return Terminal::Failed(json!({
                        "code": "budget_exceeded",
                        "message": "token/cost budget exceeded",
                        "details": { "budget": reason, "usage": outcome.usage.clone() },
                    }));
                }
            }
            GatewayEventKind::ExecutionSucceeded => return Terminal::Succeeded,
            GatewayEventKind::ExecutionFailed => {
                return Terminal::Failed(json!({
                    "code": "gateway_execution_failed",
                    "message": error_text(&event.payload)
                        .unwrap_or_else(|| "gateway execution failed".to_owned()),
                }));
            }
            GatewayEventKind::ExecutionInterrupted => return Terminal::Cancelled,
            GatewayEventKind::Unknown(raw) => {
                tracing::debug!(execution_id = %args.ctx.execution_id, event_type = %raw, "ignoring unknown gateway event");
            }
            GatewayEventKind::SessionCreated
            | GatewayEventKind::ExecutionStarted
            | GatewayEventKind::TextStarted
            | GatewayEventKind::ReasoningStarted
            | GatewayEventKind::ReasoningDelta
            | GatewayEventKind::ReasoningEnded => {}
        }
    }
}

async fn record_tool_call(
    deps: &RunnerDeps,
    outcome: &mut ExecutionOutcome,
    event: &GatewayEvent,
    status: &str,
) {
    let record = ToolCallRecord {
        tool_call_id: tool_call_id(&event.payload),
        tool_key: tool_key(&event.payload).unwrap_or_default(),
        args: payload_tool_input(&event.payload),
        result: payload_tool_output(&event.payload),
        status: status.to_owned(),
        error: error_text(&event.payload),
    };
    outcome.tool_calls.push(record.clone());
    deps.tool_calls.record(record).await;
}

/// Accumulate numeric usage fields (best-effort accounting: OpenCode
/// usage can lag; keys are summed when numeric).
fn merge_usage(payload: &Value, totals: &mut Map<String, Value>) {
    let usage = payload.get("usage").unwrap_or(payload);
    let Some(object) = usage.as_object() else {
        return;
    };
    for (key, value) in object {
        if let Some(number) = value.as_f64() {
            let current = totals.get(key).and_then(Value::as_f64).unwrap_or(0.0);
            totals.insert(key.clone(), json!(current + number));
        }
    }
    if totals.is_empty() {
        totals.insert("raw".to_owned(), usage.clone());
    }
}

fn token_budget_breach(usage: &Map<String, Value>, budgets: Budgets) -> Option<String> {
    let number = |keys: &[&str]| {
        keys.iter()
            .find_map(|key| usage.get(*key).and_then(Value::as_f64))
    };
    if let Some(max) = budgets.max_tokens {
        let total = number(&["total_tokens", "totalTokens", "total"]).or_else(|| {
            let input = number(&["input_tokens", "inputTokens", "input"]).unwrap_or(0.0);
            let output = number(&["output_tokens", "outputTokens", "output"]).unwrap_or(0.0);
            (input + output > 0.0).then_some(input + output)
        });
        if let Some(total) = total
            && total > max as f64
        {
            return Some("max_tokens".to_owned());
        }
    }
    if let Some(max_cost) = budgets.max_cost_usd
        && let Some(cost) = number(&["cost_usd", "costUsd", "cost"])
        && cost > max_cost
    {
        return Some("max_cost_usd".to_owned());
    }
    None
}

/// Re-exported for composition roots: the compact skill index line
/// (used in worker startup diagnostics; never bodies).
pub fn skills_line(skills: &[ishtar_core::ports::SkillSummary]) -> String {
    skill_index(skills)
}
