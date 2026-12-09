//! AUT-06 recovery tests: heartbeat-gated stale-RUNNING recovery at
//! worker startup (own heartbeat marking, live-worker preservation,
//! terminal/WAITING preservation, replay + concurrency safety),
//! job-run re-arm through the retry policy, workflow checkpoint
//! resume without re-running completed steps, and F1 stale-approval
//! reconciliation under a waiting workflow run.

use std::sync::Arc;

use chrono::{DateTime, Utc};
use ishtar_core::permission::InstancePolicy;
use ishtar_core::ports::{ApprovalRepository, ToolRepository};
use ishtar_database::{PgApprovalRepository, PgPermissionRepository, PgToolRepository};
use ishtar_events::EventBus;
use ishtar_scheduler::{
    NewWorkflow, PgRecoveryRepository, PgScheduleRepository, PgWorkflowRepository, WorkflowRun,
};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("../../migrations");

fn utc(s: &str) -> DateTime<Utc> {
    s.parse::<DateTime<Utc>>().unwrap()
}

async fn setup(pool: &PgPool) -> Uuid {
    MIGRATOR.run(pool).await.unwrap();
    let agent_id = Uuid::now_v7();
    sqlx::query("INSERT INTO agents (id, name, instructions) VALUES ($1, 'A', 'x')")
        .bind(agent_id)
        .execute(pool)
        .await
        .unwrap();
    agent_id
}

fn recovery(pool: &PgPool) -> PgRecoveryRepository {
    PgRecoveryRepository::new(pool.clone(), EventBus::new())
}

fn schedules(pool: &PgPool) -> PgScheduleRepository {
    PgScheduleRepository::new(pool.clone(), EventBus::new())
}

async fn insert_task(pool: &PgPool, agent_id: Uuid, status: &str) -> Uuid {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO tasks (id, agent_id, objective, status, version) \
         VALUES ($1, $2, 'work', $3, 3)",
    )
    .bind(id)
    .bind(agent_id)
    .bind(status)
    .execute(pool)
    .await
    .unwrap();
    id
}

async fn insert_execution(pool: &PgPool, task_id: Uuid, status: &str) -> Uuid {
    let id = Uuid::now_v7();
    sqlx::query("INSERT INTO executions (id, task_id, attempt, status) VALUES ($1, $2, 1, $3)")
        .bind(id)
        .bind(task_id)
        .bind(status)
        .execute(pool)
        .await
        .unwrap();
    id
}

async fn task_row(
    pool: &PgPool,
    task_id: Uuid,
) -> (String, i32, Option<Value>, Option<DateTime<Utc>>) {
    sqlx::query_as("SELECT status, version, error, ended_at FROM tasks WHERE id = $1")
        .bind(task_id)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn execution_row(
    pool: &PgPool,
    execution_id: Uuid,
) -> (String, Option<Value>, Option<DateTime<Utc>>) {
    sqlx::query_as("SELECT status, error, ended_at FROM executions WHERE id = $1")
        .bind(execution_id)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn heartbeat(pool: &PgPool, worker_id: &str, status: &str, last_seen: DateTime<Utc>) {
    sqlx::query(
        "INSERT INTO worker_heartbeats (worker_id, status, started_at, last_seen) \
         VALUES ($1, $2, $3, $3)",
    )
    .bind(worker_id)
    .bind(status)
    .bind(last_seen)
    .execute(pool)
    .await
    .unwrap();
}

// ---------- heartbeat-gated stale recovery ----------

#[sqlx::test]
async fn stale_running_recovered_interrupted_and_failed_when_no_live_worker(pool: PgPool) {
    let agent = setup(&pool).await;
    let now = utc("2024-01-01T01:00:00Z");
    heartbeat(&pool, "worker-old", "ok", utc("2024-01-01T00:58:00Z")).await;

    let task_id = insert_task(&pool, agent, "RUNNING").await;
    let execution_id = insert_execution(&pool, task_id, "RUNNING").await;

    let report = recovery(&pool)
        .recover_on_startup("worker-new", now, now)
        .await
        .unwrap();
    assert!(!report.live_worker_present);
    assert_eq!(report.failed_tasks, 1);
    assert_eq!(report.interrupted_executions, 1);

    let (status, version, error, ended_at) = task_row(&pool, task_id).await;
    assert_eq!(status, "FAILED");
    assert_eq!(version, 4, "version bumped exactly once");
    assert_eq!(error.unwrap()["code"], "worker_restarted");
    assert_eq!(ended_at, Some(now));

    let (status, error, ended_at) = execution_row(&pool, execution_id).await;
    assert_eq!(status, "INTERRUPTED");
    assert_eq!(error.unwrap()["code"], "worker_restarted");
    assert_eq!(ended_at, Some(now));

    // Own heartbeat marked live at startup.
    let own: (String, DateTime<Utc>) = sqlx::query_as(
        "SELECT status, last_seen FROM worker_heartbeats WHERE worker_id = 'worker-new'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(own.0, "ok");
    assert_eq!(own.1, now);

    // Transition events recorded once (status_changed + failed).
    let status_events: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM events WHERE aggregate_type = 'task' AND aggregate_id = $1 \
         AND type = 'task.status_changed'",
    )
    .bind(task_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(status_events, 1);
}

#[sqlx::test]
async fn live_other_worker_preserves_running_work(pool: PgPool) {
    let agent = setup(&pool).await;
    let now = utc("2024-01-01T01:00:00Z");
    // Another worker heartbeat 5s ago: live.
    heartbeat(&pool, "worker-other", "ok", utc("2024-01-01T00:59:55Z")).await;

    let task_id = insert_task(&pool, agent, "RUNNING").await;
    let execution_id = insert_execution(&pool, task_id, "RUNNING").await;

    let report = recovery(&pool)
        .recover_on_startup("worker-new", now, now)
        .await
        .unwrap();
    assert!(report.live_worker_present);
    assert_eq!(report.failed_tasks, 0);
    assert_eq!(report.interrupted_executions, 0);

    assert_eq!(task_row(&pool, task_id).await.0, "RUNNING");
    assert_eq!(execution_row(&pool, execution_id).await.0, "RUNNING");

    // Own heartbeat still marked.
    let own_status: String =
        sqlx::query_scalar("SELECT status FROM worker_heartbeats WHERE worker_id = 'worker-new'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(own_status, "ok");
}

#[sqlx::test]
async fn own_stale_heartbeat_refreshed_and_replay_is_safe(pool: PgPool) {
    let agent = setup(&pool).await;
    let now = utc("2024-01-01T01:00:00Z");
    let stale_started = utc("2024-01-01T00:00:00Z");
    sqlx::query(
        "INSERT INTO worker_heartbeats (worker_id, status, started_at, last_seen) \
         VALUES ('worker-self', 'stopping', $1, '2024-01-01T00:55:00Z')",
    )
    .bind(stale_started)
    .execute(&pool)
    .await
    .unwrap();

    let task_id = insert_task(&pool, agent, "RUNNING").await;
    let execution_id = insert_execution(&pool, task_id, "RUNNING").await;

    let first = recovery(&pool)
        .recover_on_startup("worker-self", stale_started, now)
        .await
        .unwrap();
    assert_eq!(first.failed_tasks, 1);

    let own: (String, DateTime<Utc>, DateTime<Utc>) = sqlx::query_as(
        "SELECT status, started_at, last_seen FROM worker_heartbeats WHERE worker_id = 'worker-self'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(own.0, "ok", "own stale heartbeat refreshed to live");
    assert_eq!(own.1, stale_started, "original started_at preserved");
    assert_eq!(own.2, now);

    // Replay: no duplicate failures or events.
    let second = recovery(&pool)
        .recover_on_startup("worker-self", stale_started, now)
        .await
        .unwrap();
    assert_eq!(second.failed_tasks, 0);
    assert_eq!(second.interrupted_executions, 0);
    assert_eq!(
        task_row(&pool, task_id).await.1,
        4,
        "version not bumped again"
    );
    assert_eq!(execution_row(&pool, execution_id).await.0, "INTERRUPTED");
    let status_events: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM events WHERE aggregate_type = 'task' AND aggregate_id = $1 \
         AND type = 'task.status_changed'",
    )
    .bind(task_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(status_events, 1);
}

#[sqlx::test]
async fn terminal_and_waiting_tasks_unaffected_by_recovery(pool: PgPool) {
    let agent = setup(&pool).await;
    let now = utc("2024-01-01T01:00:00Z");

    let completed = insert_task(&pool, agent, "COMPLETED").await;
    let completed_exec = insert_execution(&pool, completed, "SUCCEEDED").await;
    let cancelled = insert_task(&pool, agent, "CANCELLED").await;
    let waiting = insert_task(&pool, agent, "WAITING_APPROVAL").await;
    let waiting_exec = insert_execution(&pool, waiting, "RUNNING").await;
    let failed = insert_task(&pool, agent, "FAILED").await;

    let report = recovery(&pool)
        .recover_on_startup("worker-new", now, now)
        .await
        .unwrap();
    assert_eq!(report.failed_tasks, 0);
    assert_eq!(report.interrupted_executions, 0);

    // Terminal tasks untouched (version/error preserved).
    assert_eq!(task_row(&pool, completed).await.0, "COMPLETED");
    assert_eq!(task_row(&pool, completed).await.1, 3);
    assert_eq!(execution_row(&pool, completed_exec).await.0, "SUCCEEDED");
    assert_eq!(task_row(&pool, cancelled).await.0, "CANCELLED");
    assert_eq!(task_row(&pool, failed).await.0, "FAILED");
    // WAITING_APPROVAL belongs to F1 approval recovery, not worker
    // restart recovery; its execution is likewise left alone here.
    assert_eq!(task_row(&pool, waiting).await.0, "WAITING_APPROVAL");
    assert_eq!(execution_row(&pool, waiting_exec).await.0, "RUNNING");
    let waiting_events: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM events WHERE aggregate_type = 'task' AND aggregate_id = $1",
    )
    .bind(waiting)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(waiting_events, 0);
}

#[sqlx::test]
async fn concurrent_startup_recovery_recovers_exactly_once(pool: PgPool) {
    let agent = setup(&pool).await;
    let now = utc("2024-01-01T01:00:00Z");
    let task_id = insert_task(&pool, agent, "RUNNING").await;
    let execution_id = insert_execution(&pool, task_id, "RUNNING").await;

    let repo_a = recovery(&pool);
    let repo_b = recovery(&pool);
    let (a, b) = tokio::join!(
        repo_a.recover_on_startup("worker-a", now, now),
        repo_b.recover_on_startup("worker-b", now, now),
    );
    let a = a.unwrap();
    let b = b.unwrap();
    assert_eq!(
        a.failed_tasks + b.failed_tasks,
        1,
        "recovered once in total"
    );
    assert_eq!(a.interrupted_executions + b.interrupted_executions, 1);

    assert_eq!(task_row(&pool, task_id).await.0, "FAILED");
    assert_eq!(execution_row(&pool, execution_id).await.0, "INTERRUPTED");
    let status_events: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM events WHERE aggregate_type = 'task' AND aggregate_id = $1 \
         AND type = 'task.status_changed'",
    )
    .bind(task_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(status_events, 1, "no duplicate transition events");
}

// ---------- job-run re-arm through retry policy ----------

async fn scheduled_running_task(
    pool: &PgPool,
    agent_id: Uuid,
    retry_policy: Value,
) -> (Uuid, Uuid, Uuid) {
    let mut input = ishtar_scheduler::NewScheduledJob::new(
        agent_id,
        "Tick",
        "* * * * *",
        "UTC",
        "Do the thing",
    );
    input.retry_policy = Some(retry_policy);
    let job_id = schedules(pool)
        .create(input, utc("2024-01-01T00:00:00Z"))
        .await
        .unwrap()
        .id;
    let claimed = schedules(pool)
        .claim_due_scheduled(utc("2024-01-01T00:01:00Z"), 10)
        .await
        .unwrap();
    let (task_id, run_id) = (claimed[0].task_id, claimed[0].job_run_id);
    // The task starts running, then the worker dies mid-execution.
    sqlx::query("UPDATE tasks SET status = 'RUNNING', started_at = now() WHERE id = $1")
        .bind(task_id)
        .execute(pool)
        .await
        .unwrap();
    insert_execution(pool, task_id, "RUNNING").await;
    schedules(pool)
        .mark_job_run_started(task_id, utc("2024-01-01T00:01:05Z"))
        .await
        .unwrap();
    (job_id, task_id, run_id)
}

#[sqlx::test]
async fn recovered_scheduled_task_rearms_retry_per_policy(pool: PgPool) {
    let agent = setup(&pool).await;
    let (_job_id, task_id, run_id) =
        scheduled_running_task(&pool, agent, json!({"max_attempts": 3, "backoff_secs": 60})).await;
    let now = utc("2024-01-01T00:05:00Z");

    let report = recovery(&pool)
        .recover_on_startup("worker-new", now, now)
        .await
        .unwrap();
    assert_eq!(report.failed_tasks, 1);
    assert_eq!(task_row(&pool, task_id).await.0, "FAILED");

    // Syncing the terminal task re-arms the run: worker_restarted is
    // transient and attempts remain, so next_attempt_at = now + 60s.
    let synced = schedules(&pool)
        .sync_terminal_job_runs(now, 10)
        .await
        .unwrap();
    assert_eq!(synced, 1);
    let (status, next_attempt): (String, Option<DateTime<Utc>>) =
        sqlx::query_as("SELECT status, next_attempt_at FROM job_runs WHERE id = $1")
            .bind(run_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(status, "failed");
    assert_eq!(next_attempt, Some(utc("2024-01-01T00:06:00Z")));

    // Not due yet; due at +60s creates attempt 2 (same task).
    assert!(
        schedules(&pool)
            .claim_due_retries(now, 10)
            .await
            .unwrap()
            .is_empty()
    );
    let retries = schedules(&pool)
        .claim_due_retries(utc("2024-01-01T00:06:00Z"), 10)
        .await
        .unwrap();
    assert_eq!(retries.len(), 1);
    assert_eq!(retries[0].attempt, 2);
    assert_eq!(retries[0].task_id, task_id);
    assert_eq!(task_row(&pool, task_id).await.0, "READY");
}

#[sqlx::test]
async fn recovered_task_exhausted_attempts_not_rearmed(pool: PgPool) {
    let agent = setup(&pool).await;
    let (_job_id, task_id, run_id) =
        scheduled_running_task(&pool, agent, json!({"max_attempts": 1, "backoff_secs": 60})).await;
    let now = utc("2024-01-01T00:05:00Z");

    recovery(&pool)
        .recover_on_startup("worker-new", now, now)
        .await
        .unwrap();
    assert_eq!(task_row(&pool, task_id).await.0, "FAILED");

    // max_attempts=1 exhausted: no retry time, no auto-retry claim.
    schedules(&pool)
        .sync_terminal_job_runs(now, 10)
        .await
        .unwrap();
    let (status, next_attempt): (String, Option<DateTime<Utc>>) =
        sqlx::query_as("SELECT status, next_attempt_at FROM job_runs WHERE id = $1")
            .bind(run_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(status, "failed");
    assert_eq!(next_attempt, None);
    assert!(
        schedules(&pool)
            .claim_due_retries(utc("2024-01-01T01:00:00Z"), 10)
            .await
            .unwrap()
            .is_empty()
    );
    // The failed task is not silently reset for execution.
    assert_eq!(task_row(&pool, task_id).await.0, "FAILED");
}

// ---------- workflow checkpoint resume + F1 ----------

fn plain_workflows(pool: &PgPool) -> PgWorkflowRepository {
    PgWorkflowRepository::new(pool.clone(), EventBus::new())
}

fn exec_workflows(pool: &PgPool) -> PgWorkflowRepository {
    let bus = EventBus::new();
    PgWorkflowRepository::new(pool.clone(), bus.clone()).with_executor_deps(
        Arc::new(ishtar_tools::ToolRegistry::new()),
        Arc::new(PgToolRepository::new(pool.clone())) as Arc<dyn ToolRepository>,
        Arc::new(PgApprovalRepository::new(pool.clone(), bus)) as Arc<dyn ApprovalRepository>,
        Arc::new(PgPermissionRepository::new(pool.clone())),
        InstancePolicy::default(),
    )
}

async fn create_workflow(
    repo: &PgWorkflowRepository,
    definition: Value,
) -> ishtar_scheduler::Workflow {
    repo.create(
        NewWorkflow {
            project_id: None,
            name: "W".to_owned(),
            description: None,
            definition,
        },
        Utc::now(),
    )
    .await
    .unwrap()
}

async fn drive(repo: &PgWorkflowRepository, run_id: Uuid) -> WorkflowRun {
    let _ = repo.claim_next_run(Utc::now()).await.unwrap();
    repo.execute_run(run_id, Utc::now()).await.unwrap()
}

async fn child_tasks(pool: &PgPool, run_id: Uuid) -> Vec<(Uuid, String, String)> {
    sqlx::query_as::<_, (Uuid, String, String)>(
        "SELECT id, status, idempotency_key FROM tasks \
         WHERE idempotency_key LIKE $1 ORDER BY idempotency_key ASC",
    )
    .bind(format!("workflow:{run_id}:%"))
    .fetch_all(pool)
    .await
    .unwrap()
}

fn completed_ids(run: &WorkflowRun) -> Vec<String> {
    run.checkpoint["completed"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

#[sqlx::test]
async fn workflow_resumes_from_checkpoint_after_startup_recovery(pool: PgPool) {
    let agent = setup(&pool).await;
    let repo = plain_workflows(&pool);
    let workflow = create_workflow(
        &repo,
        json!({"version": 1, "steps": [
            {"id": "n1", "type": "notify", "message": "already done"},
            {"id": "a", "type": "agent", "agent_id": agent, "objective": "work", "depends_on": ["n1"]},
            {"id": "n2", "type": "notify", "message": "done", "depends_on": ["a"]},
        ]}),
    )
    .await;
    let run = repo
        .create_run(workflow.id, None, Utc::now())
        .await
        .unwrap();
    let after_first = drive(&repo, run.id).await;
    assert_eq!(after_first.status, "running");
    let child1 = child_tasks(&pool, run.id).await[0].0;
    sqlx::query("UPDATE tasks SET status = 'RUNNING' WHERE id = $1")
        .bind(child1)
        .execute(&pool)
        .await
        .unwrap();
    let child_execution = insert_execution(&pool, child1, "RUNNING").await;

    // Worker restarts: startup recovery fails the in-flight child.
    let now = utc("2024-01-01T01:00:00Z");
    let report = recovery(&pool)
        .recover_on_startup("worker-new", now, now)
        .await
        .unwrap();
    assert!(report.failed_tasks >= 1);
    assert_eq!(task_row(&pool, child1).await.0, "FAILED");
    assert_eq!(execution_row(&pool, child_execution).await.0, "INTERRUPTED");

    // Reconciliation fails the run honestly; checkpoint keeps n1.
    let failed = repo.execute_run(run.id, Utc::now()).await.unwrap();
    assert_eq!(failed.status, "failed", "{failed:?}");
    assert_eq!(failed.error.as_ref().unwrap()["code"], "worker_restarted");
    assert!(completed_ids(&failed).contains(&"n1".to_owned()));
    assert!(!completed_ids(&failed).contains(&"a".to_owned()));

    // Retry resumes from the failed step; completed steps not re-run.
    repo.retry_run(run.id, Utc::now()).await.unwrap();
    let after_retry = drive(&repo, run.id).await;
    assert_eq!(after_retry.status, "running");
    let children = child_tasks(&pool, run.id).await;
    assert_eq!(
        children.len(),
        2,
        "original + one retry attempt, no duplicates"
    );
    let retry_child = children
        .iter()
        .find(|(_, _, key)| key.ends_with(":a:2"))
        .expect("retry child :a:2")
        .0;
    sqlx::query("UPDATE tasks SET status = 'COMPLETED', ended_at = now() WHERE id = $1")
        .bind(retry_child)
        .execute(&pool)
        .await
        .unwrap();
    let finished = drive(&repo, run.id).await;
    assert_eq!(finished.status, "succeeded", "{finished:?}");

    let n1_events: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM events WHERE type = 'workflow.notified' \
         AND payload->>'step_id' = 'n1'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(n1_events, 1, "completed notify step never re-ran");
}

#[sqlx::test]
async fn f1_stale_approval_waiting_run_reconciles_after_recovery(pool: PgPool) {
    setup(&pool).await;
    let repo = exec_workflows(&pool);
    let workflow = create_workflow(
        &repo,
        json!({"version": 1, "steps": [
            {"id": "ap", "type": "approval", "prompt": "Proceed?", "risk": "medium"},
            {"id": "n", "type": "notify", "message": "after", "depends_on": ["ap"]},
        ]}),
    )
    .await;
    let run = repo
        .create_run(workflow.id, None, Utc::now())
        .await
        .unwrap();
    let parent_id = run.task_id.unwrap();
    let waiting = drive(&repo, run.id).await;
    assert_eq!(waiting.status, "waiting_approval");
    let approval_id: Uuid = waiting.checkpoint["waiting"]["approval_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();

    // Startup recovery must not touch the WAITING_APPROVAL parent:
    // F1 approval restart recovery owns it.
    let now = utc("2024-01-01T01:00:00Z");
    recovery(&pool)
        .recover_on_startup("worker-new", now, now)
        .await
        .unwrap();
    assert_eq!(task_row(&pool, parent_id).await.0, "WAITING_APPROVAL");
    let still = repo.get_run(run.id).await.unwrap().unwrap();
    assert_eq!(still.status, "waiting_approval");

    // F1: pending approval force-expired and parent failed.
    let approvals = PgApprovalRepository::new(pool.clone(), EventBus::new());
    approvals
        .expire_restart(approval_id)
        .await
        .unwrap()
        .unwrap();
    let _ = approvals
        .claim_expired_finalization(approval_id)
        .await
        .unwrap();
    let tasks = ishtar_database::PgTaskRepository::new(pool.clone(), EventBus::new());
    let failed_parent = tasks
        .fail_waiting_approval(
            parent_id,
            json!({"error": {"code": "approval_expired", "message": "restart recovery"}}),
        )
        .await
        .unwrap();
    assert!(failed_parent);

    // Workflow reconciliation must not leave the run parked.
    let finished = repo.execute_run(run.id, Utc::now()).await.unwrap();
    assert_eq!(finished.status, "failed", "{finished:?}");
    assert_eq!(finished.error.as_ref().unwrap()["code"], "approval_expired");
    assert_eq!(finished.checkpoint["failed_step"], "ap");

    // Replay (recovery + execution again) has no side effects.
    recovery(&pool)
        .recover_on_startup("worker-new", now, now)
        .await
        .unwrap();
    let replayed = repo.execute_run(run.id, Utc::now()).await.unwrap();
    assert_eq!(replayed.status, "failed");
    assert_eq!(replayed.error.as_ref().unwrap()["code"], "approval_expired");
    let run_failed_events: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM events WHERE type = 'workflow.run_failed' \
         AND aggregate_id = $1",
    )
    .bind(run.id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        run_failed_events, 1,
        "approval replay produced no new failure event"
    );
}

// ---------- I-1: quick hard restart (pending recheck) ----------

/// Hard kill + restart inside the 30s freshness window: the dead
/// peer's heartbeat still looks live at startup, so the immediate
/// pass snapshots the stale candidates; the pending recheck after
/// the peer goes stale recovers exactly those candidates. All
/// times are injected — no sleeps.
#[sqlx::test]
async fn quick_hard_restart_within_30s_recovers_on_pending_recheck(pool: PgPool) {
    let agent = setup(&pool).await;
    let now = utc("2024-01-01T01:00:00Z");
    // Previous incarnation hard-killed at 00:59:55 (5s before restart).
    heartbeat(&pool, "worker-old", "ok", utc("2024-01-01T00:59:55Z")).await;
    let task_id = insert_task(&pool, agent, "RUNNING").await;
    let execution_id = insert_execution(&pool, task_id, "RUNNING").await;

    let report = recovery(&pool)
        .recover_on_startup("worker-new", now, now)
        .await
        .unwrap();
    assert!(
        report.live_worker_present,
        "dead peer still looks live at T"
    );
    assert_eq!(report.failed_tasks, 0);
    let pending = report.pending.clone().expect("pending snapshot retained");
    assert_eq!(pending.candidate_task_ids, vec![task_id]);
    assert_eq!(pending.peer_heartbeats.len(), 1);
    assert_eq!(pending.peer_heartbeats[0].worker_id, "worker-old");
    assert_eq!(
        pending.peer_heartbeats[0].last_seen,
        utc("2024-01-01T00:59:55Z")
    );
    assert_eq!(task_row(&pool, task_id).await.0, "RUNNING");

    // Too early: peer heartbeat still fresh at T+10s (threshold T-20s…00:59:40).
    let early = recovery(&pool)
        .recover_pending("worker-new", now, &pending, utc("2024-01-01T01:00:10Z"))
        .await
        .unwrap();
    assert_eq!(early.failed_tasks, 0);
    assert!(early.pending.is_some(), "still pending");
    assert_eq!(task_row(&pool, task_id).await.0, "RUNNING");

    // Own fresh heartbeat (self) must not block: refresh it, then
    // recheck after the peer goes stale (threshold 01:00:10).
    sqlx::query("UPDATE worker_heartbeats SET last_seen = '2024-01-01T01:00:39' WHERE worker_id = 'worker-new'")
        .execute(&pool)
        .await
        .unwrap();
    let recovered = recovery(&pool)
        .recover_pending("worker-new", now, &pending, utc("2024-01-01T01:00:40Z"))
        .await
        .unwrap();
    assert_eq!(recovered.failed_tasks, 1);
    assert_eq!(recovered.interrupted_executions, 1);
    assert!(recovered.pending.is_none());
    let (status, _, error, _) = task_row(&pool, task_id).await;
    assert_eq!(status, "FAILED");
    assert_eq!(error.unwrap()["code"], "worker_restarted");
    assert_eq!(execution_row(&pool, execution_id).await.0, "INTERRUPTED");
}

/// A peer that keeps refreshing its heartbeat is live: pending
/// recheck recovers nothing while it is fresh, and recovers once
/// it finally goes stale (injected times, no sleeps).
#[sqlx::test]
async fn live_peer_refreshing_prevents_then_allows_pending_recovery(pool: PgPool) {
    let agent = setup(&pool).await;
    let now = utc("2024-01-01T01:00:00Z");
    heartbeat(&pool, "worker-old", "ok", utc("2024-01-01T00:59:55Z")).await;
    let task_id = insert_task(&pool, agent, "RUNNING").await;
    let execution_id = insert_execution(&pool, task_id, "RUNNING").await;

    let report = recovery(&pool)
        .recover_on_startup("worker-new", now, now)
        .await
        .unwrap();
    let pending = report.pending.clone().expect("pending snapshot");

    // Peer is alive and refreshes at 01:00:30.
    sqlx::query("UPDATE worker_heartbeats SET last_seen = '2024-01-01T01:00:30' WHERE worker_id = 'worker-old'")
        .execute(&pool)
        .await
        .unwrap();
    let blocked = recovery(&pool)
        .recover_pending("worker-new", now, &pending, utc("2024-01-01T01:00:40Z"))
        .await
        .unwrap();
    assert_eq!(blocked.failed_tasks, 0);
    assert!(blocked.pending.is_some());
    assert_eq!(task_row(&pool, task_id).await.0, "RUNNING");

    // Peer then dies; at 01:01:15 its heartbeat is stale (threshold 01:00:45).
    let recovered = recovery(&pool)
        .recover_pending("worker-new", now, &pending, utc("2024-01-01T01:01:15Z"))
        .await
        .unwrap();
    assert_eq!(recovered.failed_tasks, 1);
    assert_eq!(task_row(&pool, task_id).await.0, "FAILED");
    assert_eq!(execution_row(&pool, execution_id).await.0, "INTERRUPTED");
}

/// Pending recheck recovers only snapshot candidates — work that
/// became RUNNING after the snapshot (claimed by the current or
/// any later incarnation) is never touched.
#[sqlx::test]
async fn pending_recheck_excludes_tasks_running_after_snapshot(pool: PgPool) {
    let agent = setup(&pool).await;
    let now = utc("2024-01-01T01:00:00Z");
    heartbeat(&pool, "worker-old", "ok", utc("2024-01-01T00:59:55Z")).await;
    let candidate = insert_task(&pool, agent, "RUNNING").await;
    let candidate_exec = insert_execution(&pool, candidate, "RUNNING").await;

    let report = recovery(&pool)
        .recover_on_startup("worker-new", now, now)
        .await
        .unwrap();
    let pending = report.pending.clone().expect("pending snapshot");

    // Claimed after the snapshot: must survive the pending recovery.
    let later = insert_task(&pool, agent, "RUNNING").await;
    let later_exec = insert_execution(&pool, later, "RUNNING").await;

    let recovered = recovery(&pool)
        .recover_pending("worker-new", now, &pending, utc("2024-01-01T01:00:40Z"))
        .await
        .unwrap();
    assert_eq!(recovered.failed_tasks, 1, "only the snapshot candidate");
    assert_eq!(task_row(&pool, candidate).await.0, "FAILED");
    assert_eq!(execution_row(&pool, candidate_exec).await.0, "INTERRUPTED");
    assert_eq!(task_row(&pool, later).await.0, "RUNNING");
    assert_eq!(execution_row(&pool, later_exec).await.0, "RUNNING");
}

/// Concurrent pending rechecks for the same worker recover the
/// snapshot exactly once (row locks + status guard).
#[sqlx::test]
async fn concurrent_pending_recheck_same_worker_exactly_once(pool: PgPool) {
    let agent = setup(&pool).await;
    let now = utc("2024-01-01T01:00:00Z");
    heartbeat(&pool, "worker-old", "ok", utc("2024-01-01T00:59:55Z")).await;
    let task_id = insert_task(&pool, agent, "RUNNING").await;
    let execution_id = insert_execution(&pool, task_id, "RUNNING").await;

    let report = recovery(&pool)
        .recover_on_startup("worker-new", now, now)
        .await
        .unwrap();
    let pending = report.pending.clone().expect("pending snapshot");
    let stale_at = utc("2024-01-01T01:00:40Z");

    let repo_a = recovery(&pool);
    let repo_b = recovery(&pool);
    let (a, b) = tokio::join!(
        repo_a.recover_pending("worker-new", now, &pending, stale_at),
        repo_b.recover_pending("worker-new", now, &pending, stale_at),
    );
    let a = a.unwrap();
    let b = b.unwrap();
    assert_eq!(a.failed_tasks + b.failed_tasks, 1);
    assert_eq!(a.interrupted_executions + b.interrupted_executions, 1);
    assert_eq!(task_row(&pool, task_id).await.0, "FAILED");
    assert_eq!(execution_row(&pool, execution_id).await.0, "INTERRUPTED");
    let status_events: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM events WHERE aggregate_type = 'task' AND aggregate_id = $1 \
         AND type = 'task.status_changed'",
    )
    .bind(task_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(status_events, 1, "no duplicate transition events");
}
