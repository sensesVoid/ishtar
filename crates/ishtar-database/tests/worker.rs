//! AUT-02 worker persistence tests: heartbeat freshness (injected
//! now), worker-shutdown forced failure, and restart recovery
//! leaving `WAITING_APPROVAL` tasks alone.

use chrono::{DateTime, Utc};
use ishtar_core::ports::WorkerReadiness;
use ishtar_database::{
    MIGRATOR, PgExecutionRepository, PgReadiness, PgTaskRepository, PgWorkerHeartbeatRepository,
};
use ishtar_domain::task::{ExecutionStatus, NewTask, TaskStatus};
use ishtar_events::EventBus;
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

fn utc(s: &str) -> DateTime<Utc> {
    s.parse::<DateTime<Utc>>().unwrap()
}

async fn setup(pool: &PgPool) -> Uuid {
    MIGRATOR.run(pool).await.unwrap();
    let agent_id = Uuid::now_v7();
    sqlx::query("INSERT INTO agents (id, name, instructions) VALUES ($1, 'A', 'Do it.')")
        .bind(agent_id)
        .execute(pool)
        .await
        .unwrap();
    agent_id
}

fn tasks(pool: &PgPool) -> PgTaskRepository {
    PgTaskRepository::new(pool.clone(), EventBus::new())
}

async fn create_task(pool: &PgPool, agent_id: Uuid) -> Uuid {
    tasks(pool)
        .create(NewTask {
            project_id: None,
            agent_id,
            parent_task_id: None,
            objective: "Do the thing".into(),
            success_criteria: json!({}),
            budget: json!({}),
            priority: 0,
            idempotency_key: None,
        })
        .await
        .unwrap()
        .id
}

#[sqlx::test]
async fn heartbeat_upsert_freshness_and_stopping_at_injected_now(pool: PgPool) {
    setup(&pool).await;
    let heartbeats = PgWorkerHeartbeatRepository::new(pool.clone());
    let readiness = PgReadiness::new(pool.clone());
    let started = utc("2024-01-01T00:00:00Z");
    let seen = utc("2024-01-01T00:10:00Z");

    heartbeats
        .heartbeat("worker-1", started, seen)
        .await
        .unwrap();
    assert!(heartbeats.is_fresh_at(seen).await.unwrap());
    assert_eq!(
        readiness.worker_status_at(seen).await.unwrap(),
        WorkerReadiness::Ok
    );
    // Boundary: exactly 30 s old is still fresh, 31 s is not.
    assert!(
        heartbeats
            .is_fresh_at(utc("2024-01-01T00:10:30Z"))
            .await
            .unwrap()
    );
    assert!(
        !heartbeats
            .is_fresh_at(utc("2024-01-01T00:10:31Z"))
            .await
            .unwrap()
    );
    assert_eq!(
        readiness
            .worker_status_at(utc("2024-01-01T00:10:31Z"))
            .await
            .unwrap(),
        WorkerReadiness::Degraded
    );

    // A second heartbeat refreshes the same row (started_at kept).
    let seen2 = utc("2024-01-01T00:10:20Z");
    heartbeats
        .heartbeat("worker-1", started, seen2)
        .await
        .unwrap();
    let row: (String, DateTime<Utc>, DateTime<Utc>) = sqlx::query_as(
        "SELECT status, started_at, last_seen FROM worker_heartbeats WHERE worker_id = 'worker-1'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(row.0, "ok");
    assert_eq!(row.1, started);
    assert_eq!(row.2, seen2);
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM worker_heartbeats")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(rows, 1);

    // Stopping workers never count as fresh, however recent.
    heartbeats.stop("worker-1", seen2).await.unwrap();
    assert!(!heartbeats.is_fresh_at(seen2).await.unwrap());
    assert_eq!(
        readiness.worker_status_at(seen2).await.unwrap(),
        WorkerReadiness::Degraded
    );

    // Any other fresh worker makes the fleet fresh again.
    heartbeats
        .heartbeat("worker-2", started, seen2)
        .await
        .unwrap();
    assert!(heartbeats.is_fresh_at(seen2).await.unwrap());
}

#[sqlx::test]
async fn fail_worker_shutdown_marks_failed_interrupted_and_preserves_terminal(pool: PgPool) {
    let agent_id = setup(&pool).await;
    let repo = tasks(&pool);
    let executions = PgExecutionRepository::new(pool.clone());

    let task_id = create_task(&pool, agent_id).await;
    repo.transition(task_id, TaskStatus::Planning, json!({}))
        .await
        .unwrap();
    repo.transition(task_id, TaskStatus::Ready, json!({}))
        .await
        .unwrap();
    repo.transition(task_id, TaskStatus::Running, json!({}))
        .await
        .unwrap();
    let execution = executions.create_next(task_id).await.unwrap();

    assert!(
        repo.fail_worker_shutdown(task_id, execution.id)
            .await
            .unwrap()
    );
    let task = repo.get(task_id).await.unwrap().unwrap();
    assert_eq!(task.status, TaskStatus::Failed);
    assert_eq!(task.error.unwrap()["code"], "worker_shutdown");
    assert!(task.ended_at.is_some());
    let execution = executions.get(execution.id).await.unwrap().unwrap();
    assert_eq!(execution.status, ExecutionStatus::Interrupted);
    assert!(execution.ended_at.is_some());
    assert_eq!(execution.error.unwrap()["code"], "worker_shutdown");

    let failed_events: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM events WHERE aggregate_type = 'task' AND aggregate_id = $1 AND type = 'task.failed'",
    )
    .bind(task_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(failed_events, 1);

    // Idempotent: a second forced failure is a no-op.
    assert!(
        !repo
            .fail_worker_shutdown(task_id, execution.id)
            .await
            .unwrap()
    );
    let failed_events: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM events WHERE aggregate_type = 'task' AND aggregate_id = $1 AND type = 'task.failed'",
    )
    .bind(task_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(failed_events, 1);

    // Terminal tasks/executions are never clobbered.
    let done_id = create_task(&pool, agent_id).await;
    repo.transition(done_id, TaskStatus::Planning, json!({}))
        .await
        .unwrap();
    repo.transition(done_id, TaskStatus::Ready, json!({}))
        .await
        .unwrap();
    repo.transition(done_id, TaskStatus::Running, json!({}))
        .await
        .unwrap();
    repo.transition(done_id, TaskStatus::Validating, json!({}))
        .await
        .unwrap();
    let done_execution = executions.create_next(done_id).await.unwrap();
    executions
        .finish(
            done_execution.id,
            ExecutionStatus::Succeeded,
            json!({}),
            None,
        )
        .await
        .unwrap();
    repo.transition(done_id, TaskStatus::Completed, json!({}))
        .await
        .unwrap();

    assert!(
        !repo
            .fail_worker_shutdown(done_id, done_execution.id)
            .await
            .unwrap()
    );
    let done = repo.get(done_id).await.unwrap().unwrap();
    assert_eq!(done.status, TaskStatus::Completed);
    let done_execution = executions.get(done_execution.id).await.unwrap().unwrap();
    assert_eq!(done_execution.status, ExecutionStatus::Succeeded);
}

#[sqlx::test]
async fn worker_restart_recovery_leaves_waiting_approval_tasks_alone(pool: PgPool) {
    let agent_id = setup(&pool).await;
    let repo = tasks(&pool);
    let task_id = create_task(&pool, agent_id).await;
    repo.transition(task_id, TaskStatus::Planning, json!({}))
        .await
        .unwrap();
    repo.transition(task_id, TaskStatus::Ready, json!({}))
        .await
        .unwrap();
    repo.transition(task_id, TaskStatus::Running, json!({}))
        .await
        .unwrap();
    repo.transition(task_id, TaskStatus::WaitingApproval, json!({}))
        .await
        .unwrap();

    repo.recover_worker_restarted().await.unwrap();

    // F1 (API-restart approval recovery) owns WAITING_APPROVAL tasks;
    // the worker's stale-RUNNING recovery must not touch them.
    let task = repo.get(task_id).await.unwrap().unwrap();
    assert_eq!(task.status, TaskStatus::WaitingApproval);
}
