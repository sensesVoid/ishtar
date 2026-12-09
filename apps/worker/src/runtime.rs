//! AGT-04 claiming loop + execution persistence + cancellation
//! watcher + worker-restart recovery, plus AUT-02: a scheduler loop
//! (every 5 s) claiming due scheduled jobs and failed-run retries
//! into `CREATED`/`READY` tasks, `job_runs` outcome tracking, worker
//! heartbeats (every 10 s), and graceful shutdown (stop claiming,
//! drain in-flight executions up to 30 s, then interrupt and fail
//! the remainder with `worker_shutdown`). One execution per claim;
//! `FOR UPDATE SKIP LOCKED` claiming in `PgTaskRepository`; claimed
//! tasks run `run_claimed_task`.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use chrono::{DateTime, Utc};
use ishtar_core::permission::InstancePolicy;
use ishtar_core::ports::ProjectRepository;
use ishtar_core::ports::{
    ApprovalRepository, MemoryPort, MemoryRetrievalRepository, ModelGateway, PermissionRepository,
    SkillRepository, ToolRepository,
};
use ishtar_database::{
    PgApprovalRepository, PgExecutionRepository, PgPermissionRepository, PgProjectRepository,
    PgTaskRepository, PgToolCallRepository, PgToolRepository, PgWorkerHeartbeatRepository,
};
use ishtar_domain::task::{ExecutionStatus, Task, TaskStatus};
use ishtar_events::EventBus;
use ishtar_orchestrator::{
    ClaimedStart, EventStoreEventSink, ExecutionEventSink, PgApprovalSink, PgExecutionEventSink,
    PgTaskTransitionPort, PgToolCallSink, RunTaskRequest, RunnerDeps, interrupt_execution,
    run_claimed_task,
};
use ishtar_scheduler::{
    PgRecoveryRepository, PgScheduleRepository, PgWorkflowRepository, StaleRecoverySnapshot,
};
use serde_json::{Value, json};
use tokio::sync::Mutex;
use uuid::Uuid;

/// Concurrent task executions per worker (`ISHTAR_WORKER_CONCURRENCY`;
/// default 2; invalid values fall back to the default; capped at 64).
pub fn worker_concurrency() -> usize {
    worker_concurrency_from(std::env::var("ISHTAR_WORKER_CONCURRENCY").ok().as_deref())
}

pub fn worker_concurrency_from(raw: Option<&str>) -> usize {
    match raw {
        Some(raw) => raw
            .trim()
            .parse::<usize>()
            .ok()
            .filter(|n| *n >= 1)
            .unwrap_or(2)
            .min(64),
        None => 2,
    }
}

/// Unique id for this worker process: hostname + PID + random suffix
/// (hostname only from the standard env vars; no secrets involved).
pub fn generate_worker_id() -> String {
    let host = std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| "unknown-host".to_owned());
    let sanitized: String = host
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let host = if sanitized.trim_matches('-').is_empty() {
        "unknown-host".to_owned()
    } else {
        sanitized
    };
    // Random (v4) suffix: a v7 prefix is a timestamp and would not
    // distinguish workers started in the same millisecond.
    let suffix = Uuid::new_v4().simple().to_string();
    let suffix = &suffix[..8.min(suffix.len())];
    format!("{host}-{}-{suffix}", std::process::id())
}

/// Poll interval for per-execution cancellation watchers (bounded).
const CANCEL_WATCH_INTERVAL: Duration = Duration::from_millis(500);
/// Idle poll interval when no tasks are claimable.
const CLAIM_POLL_INTERVAL: Duration = Duration::from_millis(500);
/// Scheduler claiming cadence (due scheduled jobs + retries).
const SCHEDULER_INTERVAL: Duration = Duration::from_secs(5);
/// Workflow claiming + reconciliation cadence (AUT-03): claim
/// pending runs, then reconcile running/waiting runs (agent-child
/// waits and approval decisions are picked up within ~1 s).
const WORKFLOW_INTERVAL: Duration = Duration::from_secs(1);
/// Worker heartbeat cadence.
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(10);
/// Graceful-shutdown drain budget before remaining executions are
/// interrupted and failed with `worker_shutdown`.
const SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(30);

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

    /// Snapshot of in-flight executions (for graceful shutdown).
    pub async fn snapshot(&self) -> Vec<(Uuid, RegistryEntry)> {
        self.inner
            .lock()
            .await
            .iter()
            .map(|(id, entry)| (*id, entry.clone()))
            .collect()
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
    /// AUT-03: in-code tool registry for workflow `tool` steps.
    pub tools: Arc<ishtar_tools::ToolRegistry>,
    /// AUT-03: tool projection/assignments for workflow tool checks.
    pub tool_repo: Arc<dyn ToolRepository>,
}

/// Run the worker until `shutdown` is set: task loops (concurrency
/// from `ISHTAR_WORKER_CONCURRENCY`), the 5 s scheduler loop, and the
/// 10 s heartbeat loop. On shutdown, claiming stops, in-flight
/// executions drain for up to 30 s, any remainder is interrupted and
/// failed `worker_shutdown` (never aborting tasks first), the
/// heartbeat is marked `stopping`, and the worker id is returned.
pub async fn run_worker(shared: WorkerShared, shutdown: Arc<AtomicBool>) -> String {
    let concurrency = worker_concurrency();
    let worker_id = generate_worker_id();
    let started_at = Utc::now();
    tracing::info!(concurrency, worker_id = %worker_id, "ishtar-worker claiming loop starting");

    // AUT-06 startup recovery: mark this worker's heartbeat live,
    // then — only when no peer heartbeat is live — fail stale
    // RUNNING tasks `worker_restarted` and interrupt their RUNNING
    // executions; never reset to CREATED, never kill processes.
    // `WAITING_APPROVAL` tasks are left to the API's F1 recovery.
    // Linked scheduled runs are then synced so a recovered
    // `worker_restarted` failure re-arms its retry per policy.
    let recovery = PgRecoveryRepository::new(shared.pool.clone(), shared.bus.clone());
    // I-1: when a peer heartbeat still looks live (quick hard
    // restart), startup snapshots the stale candidates instead of
    // recovering; the scheduler loop rechecks the pending snapshot
    // every cycle until no peer heartbeat is fresh.
    let pending_snapshot: Arc<StdMutex<Option<StaleRecoverySnapshot>>> =
        Arc::new(StdMutex::new(None));
    match recovery
        .recover_on_startup(&worker_id, started_at, Utc::now())
        .await
    {
        Ok(report) => {
            if report.failed_tasks > 0 {
                tracing::warn!(
                    failed_tasks = report.failed_tasks,
                    interrupted_executions = report.interrupted_executions,
                    "worker restart recovery marked stale running tasks failed"
                );
            }
            if report.pending.is_some() {
                tracing::info!(
                    "startup recovery deferred; pending stale snapshot retained for recheck"
                );
            }
            *pending_snapshot
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = report.pending;
        }
        Err(error) => {
            tracing::error!(error = %error, "worker restart recovery failed");
        }
    }
    let schedules = PgScheduleRepository::new(shared.pool.clone(), shared.bus.clone());
    match schedules.sync_terminal_job_runs(Utc::now(), 100).await {
        Ok(synced) if synced > 0 => {
            tracing::warn!(synced, "synced scheduled runs for recovered tasks");
        }
        Ok(_) => {}
        Err(error) => {
            tracing::error!(error = %error, "terminal job-run sweep failed");
        }
    }

    let mut loops = tokio::task::JoinSet::new();
    {
        let pool = shared.pool.clone();
        let shutdown = shutdown.clone();
        let heartbeat_id = worker_id.clone();
        loops.spawn(async move {
            heartbeat_loop(pool, heartbeat_id, started_at, shutdown).await;
        });
    }
    {
        let shared = shared.clone();
        let shutdown = shutdown.clone();
        let pending = pending_snapshot.clone();
        let scheduler_worker_id = worker_id.clone();
        loops.spawn(async move {
            scheduler_loop(shared, shutdown, scheduler_worker_id, started_at, pending).await;
        });
    }
    {
        let shared = shared.clone();
        let shutdown = shutdown.clone();
        loops.spawn(async move {
            workflow_loop(shared, shutdown).await;
        });
    }
    for worker_index in 0..concurrency {
        let shared = shared.clone();
        let shutdown = shutdown.clone();
        loops.spawn(async move {
            worker_loop(worker_index, shared, shutdown).await;
        });
    }

    let mut shutdown_at: Option<tokio::time::Instant> = None;
    let mut forced = false;
    while !loops.is_empty() {
        if shutdown.load(Ordering::SeqCst) && shutdown_at.is_none() {
            shutdown_at = Some(tokio::time::Instant::now());
            tracing::info!("shutdown signalled; draining in-flight executions (30s budget)");
        }
        if !forced && shutdown_at.is_some_and(|at| at.elapsed() >= SHUTDOWN_DRAIN_TIMEOUT) {
            forced = true;
            tracing::warn!("graceful drain timed out; interrupting remaining executions");
            let _ = interrupt_remaining_executions(&shared).await;
            loops.abort_all();
        }
        match tokio::time::timeout(Duration::from_millis(100), loops.join_next()).await {
            Ok(Some(_)) => continue,
            Ok(None) => break,
            Err(_) => continue,
        }
    }

    let heartbeats = PgWorkerHeartbeatRepository::new(shared.pool.clone());
    if let Err(error) = heartbeats.stop(&worker_id, Utc::now()).await {
        tracing::warn!(error = %error, "failed to mark worker heartbeat stopping");
    }
    worker_id
}

/// Sleep for `duration`, returning early once `shutdown` is set.
async fn sleep_or_shutdown(duration: Duration, shutdown: &AtomicBool) {
    let deadline = tokio::time::Instant::now() + duration;
    loop {
        if shutdown.load(Ordering::SeqCst) {
            return;
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return;
        }
        tokio::time::sleep((deadline - now).min(Duration::from_millis(100))).await;
    }
}

async fn heartbeat_loop(
    pool: sqlx::PgPool,
    worker_id: String,
    started_at: DateTime<Utc>,
    shutdown: Arc<AtomicBool>,
) {
    let heartbeats = PgWorkerHeartbeatRepository::new(pool);
    if let Err(error) = heartbeats
        .heartbeat(&worker_id, started_at, Utc::now())
        .await
    {
        tracing::warn!(error = %error, "worker heartbeat failed");
    }
    while !shutdown.load(Ordering::SeqCst) {
        sleep_or_shutdown(HEARTBEAT_INTERVAL, &shutdown).await;
        if shutdown.load(Ordering::SeqCst) {
            break;
        }
        if let Err(error) = heartbeats
            .heartbeat(&worker_id, started_at, Utc::now())
            .await
        {
            tracing::warn!(error = %error, "worker heartbeat failed");
        }
    }
}

async fn scheduler_loop(
    shared: WorkerShared,
    shutdown: Arc<AtomicBool>,
    worker_id: String,
    started_at: DateTime<Utc>,
    pending: Arc<StdMutex<Option<StaleRecoverySnapshot>>>,
) {
    let schedules = PgScheduleRepository::new(shared.pool.clone(), shared.bus.clone());
    while !shutdown.load(Ordering::SeqCst) {
        let now = Utc::now();
        // I-1 pending recheck: resolve a deferred startup snapshot
        // (quick hard restart) once no peer heartbeat is fresh.
        // Recovered runs are re-armed by the terminal sync below in
        // this same cycle.
        let snapshot = pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(snapshot) = snapshot {
            let recovery = PgRecoveryRepository::new(shared.pool.clone(), shared.bus.clone());
            match recovery
                .recover_pending(&worker_id, started_at, &snapshot, now)
                .await
            {
                Ok(report) => {
                    if report.failed_tasks > 0 {
                        tracing::warn!(
                            failed_tasks = report.failed_tasks,
                            interrupted_executions = report.interrupted_executions,
                            "pending startup recovery marked stale running tasks failed"
                        );
                    }
                    *pending
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner()) = report.pending;
                }
                Err(error) => {
                    tracing::warn!(error = %error, "pending startup recovery recheck failed; will retry");
                    *pending
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(snapshot);
                }
            }
        }
        match schedules.claim_due_scheduled(now, 10).await {
            Ok(claimed) if !claimed.is_empty() => {
                tracing::info!(claimed = claimed.len(), "claimed due scheduled jobs");
            }
            Ok(_) => {}
            Err(error) => {
                tracing::error!(error = %error, "scheduled claiming failed");
            }
        }
        match schedules.claim_due_retries(now, 10).await {
            Ok(claimed) if !claimed.is_empty() => {
                tracing::info!(claimed = claimed.len(), "claimed due job retries");
            }
            Ok(_) => {}
            Err(error) => {
                tracing::error!(error = %error, "retry claiming failed");
            }
        }
        match schedules.sync_terminal_job_runs(now, 100).await {
            Ok(synced) if synced > 0 => {
                tracing::info!(synced, "synced terminal job runs");
            }
            Ok(_) => {}
            Err(error) => {
                tracing::warn!(error = %error, "terminal job-run sweep failed");
            }
        }
        sleep_or_shutdown(SCHEDULER_INTERVAL, &shutdown).await;
    }
}

/// AUT-03 workflow loop: claim `pending` runs and execute one
/// sequential pass each, then reconcile `running` /
/// `waiting_approval` runs (agent-child completion, approval
/// decisions/expiry — including approvals expired lazily by the
/// executor's reads, and F1-failed parents — and restart recovery
/// of runs a previous worker left mid-step). Per-run advisory
/// locking in the executor makes concurrent passes safe; agent
/// children themselves are executed by the normal task loops.
/// Instance policy ceilings shared with `apps/api` (no invented
/// policy file; env lists + `ISHTAR_SHELL_ENABLED`, though
/// `shell.exec` is rejected for workflows regardless).
fn instance_policy_from_env() -> InstancePolicy {
    fn list(name: &str) -> Vec<String> {
        std::env::var(name)
            .ok()
            .map(|raw| {
                raw.split([',', ' '])
                    .map(str::trim)
                    .filter(|item| !item.is_empty())
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default()
    }
    let bool_env = |name: &str| {
        std::env::var(name)
            .ok()
            .is_some_and(|v| v.trim().eq_ignore_ascii_case("true") || v.trim() == "1")
    };
    InstancePolicy {
        shell_enabled: bool_env("ISHTAR_SHELL_ENABLED"),
        denied_tools: list("ISHTAR_DENIED_TOOLS"),
        approval_required: list("ISHTAR_APPROVAL_REQUIRED"),
        denied: list("ISHTAR_DENIED"),
        allow: list("ISHTAR_ALLOW"),
        external_message_grants: list("ISHTAR_EXTERNAL_MESSAGE_GRANTS"),
    }
}

async fn workflow_loop(shared: WorkerShared, shutdown: Arc<AtomicBool>) {
    let workflows = PgWorkflowRepository::new(shared.pool.clone(), shared.bus.clone())
        .with_executor_deps(
            shared.tools.clone(),
            shared.tool_repo.clone(),
            Arc::new(PgApprovalRepository::new(
                shared.pool.clone(),
                shared.bus.clone(),
            )) as Arc<dyn ApprovalRepository>,
            Arc::new(PgPermissionRepository::new(shared.pool.clone()))
                as Arc<dyn PermissionRepository>,
            instance_policy_from_env(),
        );
    while !shutdown.load(Ordering::SeqCst) {
        for _ in 0..5 {
            match workflows.claim_next_run(Utc::now()).await {
                Ok(Some(run)) => {
                    if let Err(error) = workflows.execute_run(run.id, Utc::now()).await {
                        tracing::error!(run_id = %run.id, error = %error, "workflow execution failed");
                    }
                }
                Ok(None) => break,
                Err(error) => {
                    tracing::error!(error = %error, "workflow claiming failed");
                    break;
                }
            }
        }
        match workflows.reconcile_runs(Utc::now(), 20).await {
            Ok(changed) if changed > 0 => {
                tracing::info!(changed, "reconciled workflow runs");
            }
            Ok(_) => {}
            Err(error) => {
                tracing::error!(error = %error, "workflow reconciliation failed");
            }
        }
        sleep_or_shutdown(WORKFLOW_INTERVAL, &shutdown).await;
    }
}

/// Best-effort `pending -> running` marking for a scheduled task
/// whose execution just started.
async fn mark_job_run_started(shared: &WorkerShared, task_id: Uuid) {
    let schedules = PgScheduleRepository::new(shared.pool.clone(), shared.bus.clone());
    if let Err(error) = schedules.mark_job_run_started(task_id, Utc::now()).await {
        tracing::warn!(task_id = %task_id, error = %error, "failed to mark job run started");
    }
}

/// Best-effort `job_runs` outcome sync for a finished/failed task.
async fn sync_job_run(shared: &WorkerShared, task_id: Uuid) {
    let schedules = PgScheduleRepository::new(shared.pool.clone(), shared.bus.clone());
    if let Err(error) = schedules.sync_job_run_outcome(task_id, Utc::now()).await {
        tracing::warn!(task_id = %task_id, error = %error, "failed to sync job run outcome");
    }
}

/// Interrupt every remaining in-flight execution for graceful
/// shutdown: set its cancel flag, interrupt its OpenCode session,
/// then race-safely mark the task `FAILED` (`worker_shutdown`) and
/// the execution `INTERRUPTED` under row locks (terminal tasks are
/// never clobbered), and sync any linked scheduled run (so
/// `worker_shutdown` schedules its retry when attempts remain).
/// Returns how many executions were forced.
pub async fn interrupt_remaining_executions(shared: &WorkerShared) -> usize {
    let tasks = PgTaskRepository::new(shared.pool.clone(), shared.bus.clone());
    let mut forced = 0usize;
    for (execution_id, entry) in shared.registry.snapshot().await {
        entry.cancel.store(true, Ordering::SeqCst);
        let task_id = entry.task_id;
        if matches!(
            task_status(&shared.pool, task_id).await,
            Some(TaskStatus::Completed | TaskStatus::Cancelled)
        ) {
            continue;
        }
        let session_id = match entry.opencode_session_id.lock().await.clone() {
            Some(session_id) => Some(session_id),
            None => db_opencode_session_id(&shared.pool, execution_id).await,
        };
        if let Some(session_id) = session_id
            && let Err(error) = interrupt_execution(&*shared.gateway, &session_id).await
        {
            tracing::warn!(task_id = %task_id, execution_id = %execution_id, error = %error, "failed to interrupt session on shutdown");
        }
        match tasks.fail_worker_shutdown(task_id, execution_id).await {
            Ok(true) => {
                forced += 1;
                sync_job_run(shared, task_id).await;
            }
            Ok(false) => {
                tracing::info!(task_id = %task_id, execution_id = %execution_id, "shutdown forcing skipped; task already terminal or not failable");
            }
            Err(error) => {
                tracing::warn!(task_id = %task_id, execution_id = %execution_id, error = %error, "failed to force worker-shutdown failure");
            }
        }
    }
    forced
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
            sync_job_run(&shared, task_id).await;
            return;
        }
    };
    let execution_id = execution.id;
    mark_job_run_started(&shared, task_id).await;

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
            sync_job_run(&shared, task_id).await;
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
            sync_job_run(&shared, task_id).await;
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

    sync_job_run(&shared, task_id).await;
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
