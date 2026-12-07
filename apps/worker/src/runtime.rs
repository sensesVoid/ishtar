//! AGT-04 claiming loop + execution persistence + cancellation
//! watcher + worker-restart recovery. One execution per claim;
//! `FOR UPDATE SKIP LOCKED` claiming in `PgTaskRepository`; claimed
//! tasks run `run_claimed_task`. No subagents, no approvals (AGT-05),
//! no scheduler.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use ishtar_core::ports::ProjectRepository;
use ishtar_core::ports::{MemoryPort, MemoryRetrievalRepository, ModelGateway, SkillRepository};
use ishtar_database::{
    PgExecutionRepository, PgProjectRepository, PgTaskRepository, PgToolCallRepository,
    PgToolRepository,
};
use ishtar_domain::task::{ExecutionStatus, Task, TaskStatus};
use ishtar_events::EventBus;
use ishtar_orchestrator::{
    ClaimedStart, EventStoreEventSink, ExecutionEventSink, PgApprovalSink, PgExecutionEventSink,
    PgTaskTransitionPort, PgToolCallSink, RunTaskRequest, RunnerDeps, interrupt_execution,
    run_claimed_task,
};
use serde_json::{Value, json};
use tokio::sync::Mutex;
use uuid::Uuid;

/// Concurrent task executions per worker (`ISHTAR_WORKER_CONCURRENCY`;
/// default 1; local single-user safe).
pub fn worker_concurrency() -> usize {
    match std::env::var("ISHTAR_WORKER_CONCURRENCY") {
        Ok(raw) => raw
            .trim()
            .parse::<usize>()
            .ok()
            .filter(|n| *n >= 1)
            .unwrap_or(1)
            .min(64),
        Err(_) => 1,
    }
}

/// Poll interval for per-execution cancellation watchers (bounded).
const CANCEL_WATCH_INTERVAL: Duration = Duration::from_millis(500);
/// Idle poll interval when no tasks are claimable.
const CLAIM_POLL_INTERVAL: Duration = Duration::from_millis(500);

/// In-memory per-execution registry. The cancel API lives in a
/// separate process; DB `CANCELLED` status is authoritative; this
/// registry only accelerates local interrupt + cancel-flag signalling.
#[derive(Clone, Default)]
pub struct ExecutionRegistry {
    inner: Arc<Mutex<HashMap<Uuid, RegistryEntry>>>,
}

#[derive(Clone)]
pub struct RegistryEntry {
    pub task_id: Uuid,
    pub opencode_session_id: Arc<Mutex<Option<String>>>,
    pub cancel: Arc<AtomicBool>,
}

impl ExecutionRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub async fn register(&self, execution_id: Uuid, task_id: Uuid) -> RegistryEntry {
        let entry = RegistryEntry {
            task_id,
            opencode_session_id: Arc::new(Mutex::new(None)),
            cancel: Arc::new(AtomicBool::new(false)),
        };
        self.inner.lock().await.insert(execution_id, entry.clone());
        entry
    }

    pub async fn remove(&self, execution_id: Uuid) {
        self.inner.lock().await.remove(&execution_id);
    }
}

/// Everything shared across claimed executions.
#[derive(Clone)]
pub struct WorkerShared {
    pub pool: sqlx::PgPool,
    pub bus: EventBus,
    pub events: Arc<ishtar_events::PgEventStore>,
    pub gateway: Arc<dyn ModelGateway>,
    pub skills: Arc<dyn SkillRepository>,
    pub memory: Option<Arc<dyn MemoryPort>>,
    pub retrievals: Option<Arc<dyn MemoryRetrievalRepository>>,
    pub signer: Option<ishtar_mcp::TokenSigner>,
    pub projects: Arc<PgProjectRepository>,
    pub registry: ExecutionRegistry,
}

pub async fn run_worker(shared: WorkerShared, shutdown: Arc<AtomicBool>) {
    let concurrency = worker_concurrency();
    tracing::info!(concurrency, "ishtar-worker claiming loop starting");

    // Worker-restart recovery: stale RUNNING + orphan executions are
    // marked FAILED `worker_restarted`; never reset to CREATED; no
    // processes are killed.
    let tasks_repo = PgTaskRepository::new(shared.pool.clone(), shared.bus.clone());
    match tasks_repo.recover_worker_restarted().await {
        Ok(recovered) if recovered > 0 => {
            tracing::warn!(
                recovered,
                "worker restart recovery marked stale running tasks failed"
            );
        }
        Ok(_) => {}
        Err(error) => {
            tracing::error!(error = %error, "worker restart recovery failed");
        }
    }

    let mut handles = Vec::new();
    for worker_index in 0..concurrency {
        let shared = shared.clone();
        let shutdown = shutdown.clone();
        handles.push(tokio::spawn(async move {
            worker_loop(worker_index, shared, shutdown).await;
        }));
    }
    for handle in handles {
        let _ = handle.await;
    }
}

async fn worker_loop(worker_index: usize, shared: WorkerShared, shutdown: Arc<AtomicBool>) {
    let tasks = PgTaskRepository::new(shared.pool.clone(), shared.bus.clone());
    while !shutdown.load(Ordering::SeqCst) {
        let claimed = match tasks.claim_created(1).await {
            Ok(claimed) if !claimed.is_empty() => {
                (claimed.into_iter().next().unwrap(), ClaimedStart::Planning)
            }
            Ok(_) => match tasks.claim_ready_retry(1).await {
                Ok(claimed) if !claimed.is_empty() => {
                    (claimed.into_iter().next().unwrap(), ClaimedStart::Running)
                }
                Ok(_) => {
                    tokio::time::sleep(CLAIM_POLL_INTERVAL).await;
                    continue;
                }
                Err(error) => {
                    tracing::error!(worker_index, error = %error, "retry claiming failed");
                    tokio::time::sleep(CLAIM_POLL_INTERVAL).await;
                    continue;
                }
            },
            Err(error) => {
                tracing::error!(worker_index, error = %error, "task claiming failed");
                tokio::time::sleep(CLAIM_POLL_INTERVAL).await;
                continue;
            }
        };
        let (task, start) = claimed;
        run_claimed_execution(shared.clone(), task, start).await;
    }
}

pub async fn run_claimed_execution(shared: WorkerShared, task: Task, start: ClaimedStart) {
    let tasks = PgTaskRepository::new(shared.pool.clone(), shared.bus.clone());
    let executions = PgExecutionRepository::new(shared.pool.clone());
    let tool_calls_repo = PgToolCallRepository::new(shared.pool.clone());
    let tool_repo = Arc::new(PgToolRepository::new(shared.pool.clone()));
    let agent_repo =
        ishtar_database::PgAgentRepository::new(shared.pool.clone(), shared.bus.clone());
    let task_id = task.id;

    let execution = match executions.create_next(task_id).await {
        Ok(execution) => execution,
        Err(error) => {
            tracing::error!(task_id = %task_id, error = %error, "failed to create execution");
            let _ = tasks
                .transition(
                    task_id,
                    TaskStatus::Failed,
                    json!({"error": {"code":"execution_create_failed","message": error.to_string()}}),
                )
                .await;
            return;
        }
    };
    let execution_id = execution.id;

    // Registry entry + cancel flag.
    let entry = shared.registry.register(execution_id, task_id).await;
    let cancel = entry.cancel.clone();

    // Cancelled before execution started.
    if task_status(&shared.pool, task_id).await == Some(TaskStatus::Cancelled) {
        cancel.store(true, Ordering::SeqCst);
    }

    // Cancellation watcher: polls DB `CANCELLED`, sets atomic flag,
    // calls `interrupt_execution`; bounded interval; never kills user
    // processes. Stopped when this execution ends.
    let watcher = spawn_cancel_watcher(
        shared.pool.clone(),
        shared.gateway.clone(),
        entry.task_id,
        execution_id,
        cancel.clone(),
        entry.opencode_session_id.clone(),
    );

    let events_dyn: Arc<dyn ishtar_core::ports::EventStore> = shared.events.clone();
    let persist =
        PgExecutionEventSink::new(EventStoreEventSink::new(events_dyn), executions.clone());
    let events: Arc<dyn ExecutionEventSink> = Arc::new(RegistryEventSink {
        inner: persist,
        opencode_session_id: entry.opencode_session_id.clone(),
    });
    let tool_calls = PgToolCallSink::new(
        tool_calls_repo.clone(),
        tool_repo.clone() as Arc<dyn ishtar_core::ports::ToolRepository>,
        execution_id,
    );
    let transitions = PgTaskTransitionPort::new(tasks.clone());

    let deps = RunnerDeps {
        gateway: shared.gateway.clone(),
        skills: shared.skills.clone(),
        memory: shared.memory.clone(),
        retrievals: shared.retrievals.clone(),
        transitions: Arc::new(transitions),
        events,
        tool_calls: Arc::new(tool_calls),
        // AGT-05: native OpenCode permission requests → exact-payload
        // approvals; runner filters duplicate `approval.requested`;
        // no auto-approve. Decisions come from `POST /approvals`.
        approvals: Arc::new(
            PgApprovalSink::new(ishtar_database::PgApprovalRepository::new(
                shared.pool.clone(),
                shared.bus.clone(),
            ))
            .with_tools(tool_repo.clone() as Arc<dyn ishtar_core::ports::ToolRepository>),
        ),
        signer: shared.signer.clone(),
    };

    // Agent snapshot (AGT-01 immutable config; task references agent).
    let agent = match ishtar_core::ports::AgentRepository::get(&agent_repo, task.agent_id).await {
        Ok(Some(agent)) => agent,
        Ok(None) => {
            tracing::error!(task_id = %task_id, agent_id = %task.agent_id, "agent not found");
            let _ = tasks
                .transition(
                    task_id,
                    TaskStatus::Failed,
                    json!({"error": {"code":"agent_not_found","message":"agent not found"}}),
                )
                .await;
            let _ = executions
                .finish(
                    execution_id,
                    ExecutionStatus::Failed,
                    json!({}),
                    Some(json!({"code":"agent_not_found","message":"agent not found"})),
                )
                .await;
            watcher.abort();
            shared.registry.remove(execution_id).await;
            return;
        }
        Err(error) => {
            tracing::error!(task_id = %task_id, error = %error, "agent lookup failed");
            let _ = tasks
                .transition(
                    task_id,
                    TaskStatus::Failed,
                    json!({"error": {"code":"agent_lookup_failed","message": error.to_string()}}),
                )
                .await;
            let _ = executions
                .finish(
                    execution_id,
                    ExecutionStatus::Failed,
                    json!({}),
                    Some(json!({"code":"agent_lookup_failed","message": error.to_string()})),
                )
                .await;
            watcher.abort();
            shared.registry.remove(execution_id).await;
            return;
        }
    };

    let project_context = match task.project_id {
        Some(project_id) => project_context(&shared.projects, project_id).await,
        None => None,
    };

    let request = RunTaskRequest {
        task_id,
        execution_id,
        agent,
        project_id: task.project_id,
        project_context,
        objective: task.objective.clone(),
        success_criteria: task.success_criteria.clone(),
        budget: task.budget.clone(),
        cancel: Some(cancel.clone()),
    };

    let outcome = run_claimed_task(&deps, request, start).await;

    // Final execution status from actual outcome + current task state.
    let currently_cancelled =
        task_status(&shared.pool, task_id).await == Some(TaskStatus::Cancelled);
    let execution_status = match outcome.status {
        ishtar_orchestrator::OutcomeStatus::Completed => ExecutionStatus::Succeeded,
        ishtar_orchestrator::OutcomeStatus::Failed if currently_cancelled => {
            ExecutionStatus::Interrupted
        }
        ishtar_orchestrator::OutcomeStatus::Failed => ExecutionStatus::Failed,
        ishtar_orchestrator::OutcomeStatus::Cancelled => ExecutionStatus::Interrupted,
    };
    if let Some(session_id) = &outcome.opencode_session_id {
        let _ = executions
            .set_opencode_session_id(execution_id, session_id)
            .await;
    }
    match executions
        .finish(
            execution_id,
            execution_status,
            outcome.usage.clone(),
            outcome.error.clone(),
        )
        .await
    {
        Ok(_) => {}
        Err(error) => {
            tracing::error!(task_id = %task_id, execution_id = %execution_id, error = %error, "failed to finish execution");
        }
    }

    watcher.abort();
    shared.registry.remove(execution_id).await;
}

async fn task_status(pool: &sqlx::PgPool, task_id: Uuid) -> Option<TaskStatus> {
    let raw: Option<String> = sqlx::query_scalar("SELECT status FROM tasks WHERE id = $1")
        .bind(task_id)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten();
    raw.and_then(|raw| TaskStatus::parse(&raw))
}

/// Project instructions/context, retrieved safely from Postgres only;
/// no unrestricted file access.
async fn project_context(projects: &PgProjectRepository, project_id: Uuid) -> Option<String> {
    let project = match projects.get(project_id).await {
        Ok(Some(project)) => project,
        Ok(None) => return None,
        Err(error) => {
            tracing::warn!(project_id = %project_id, error = %error, "project context unavailable");
            return None;
        }
    };
    let instructions = project.instructions.trim();
    if instructions.is_empty() {
        return None;
    }
    Some(instructions.to_owned())
}

fn spawn_cancel_watcher(
    pool: sqlx::PgPool,
    gateway: Arc<dyn ModelGateway>,
    task_id: Uuid,
    execution_id: Uuid,
    cancel: Arc<AtomicBool>,
    registry_session_id: Arc<Mutex<Option<String>>>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(CANCEL_WATCH_INTERVAL);
        let mut interrupted = false;
        loop {
            ticker.tick().await;
            let cancelled_db = task_status(&pool, task_id).await == Some(TaskStatus::Cancelled);
            if cancelled_db {
                cancel.store(true, Ordering::SeqCst);
                if !interrupted {
                    interrupted = true;
                    let session_id = match registry_session_id.lock().await.clone() {
                        Some(session_id) => Some(session_id),
                        None => db_opencode_session_id(&pool, execution_id).await,
                    };
                    if let Some(session_id) = session_id {
                        let _ = interrupt_execution(&*gateway, &session_id).await;
                        // Safe ids only; no prompt/args/token logging.
                        tracing::info!(task_id = %task_id, execution_id = %execution_id, "cancellation observed; interrupt sent");
                    }
                }
            }
            // Continue polling until aborted; `cancel` remains set.
        }
    })
}

async fn db_opencode_session_id(pool: &sqlx::PgPool, execution_id: Uuid) -> Option<String> {
    sqlx::query_scalar::<_, Option<String>>(
        "SELECT opencode_session_id FROM executions WHERE id = $1",
    )
    .bind(execution_id)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten()
    .flatten()
}

/// [`ExecutionEventSink`] that records `execution.started` session id
/// in the in-memory registry as well as Postgres.
#[derive(Clone)]
struct RegistryEventSink {
    inner: PgExecutionEventSink,
    opencode_session_id: Arc<Mutex<Option<String>>>,
}

#[async_trait::async_trait]
impl ExecutionEventSink for RegistryEventSink {
    async fn emit(&self, event: ishtar_orchestrator::NewExecutionEvent) {
        if event.r#type == "execution.started"
            && let Some(session_id) = event
                .data
                .get("opencode_session_id")
                .and_then(Value::as_str)
                .map(str::to_owned)
        {
            *self.opencode_session_id.lock().await = Some(session_id);
        }
        self.inner.emit(event).await;
    }
}
