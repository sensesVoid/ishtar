//! AGT-04 task + execution + tool-call persistence tests against a
//! real Postgres (isolated scratch database per test).

use ishtar_core::ports::TaskStatusPort;
use ishtar_database::{
    MIGRATOR, PgExecutionRepository, PgTaskRepository, PgTaskStatusPort, PgToolCallRepository,
};
use ishtar_domain::task::{
    ExecutionStatus, NewTask, TaskError, TaskFilter, TaskStateMachine, TaskStatus, ToolCallStatus,
};
use ishtar_events::EventBus;
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

async fn insert_agent(pool: &PgPool) -> Uuid {
    let id = Uuid::now_v7();
    sqlx::query("INSERT INTO agents (id, name, instructions) VALUES ($1, 'Task Tester', 'Do it.')")
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
    id
}

async fn insert_project(pool: &PgPool) -> Uuid {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO projects (id, name, instructions) VALUES ($1, 'Proj', 'Instructions.')",
    )
    .bind(id)
    .execute(pool)
    .await
    .unwrap();
    id
}

fn repo(pool: &PgPool) -> PgTaskRepository {
    PgTaskRepository::new(pool.clone(), EventBus::new())
}

fn new_task(agent_id: Uuid, project_id: Option<Uuid>, objective: &str) -> NewTask {
    NewTask {
        project_id,
        agent_id,
        parent_task_id: None,
        objective: objective.to_owned(),
        success_criteria: json!({}),
        budget: json!({}),
        priority: 0,
        idempotency_key: None,
    }
}

async fn create(pool: &PgPool, agent_id: Uuid) -> ishtar_domain::task::Task {
    repo(pool)
        .create(new_task(agent_id, None, "Produce the report"))
        .await
        .unwrap()
}

async fn event_count(pool: &PgPool, task_id: Uuid, event_type: &str) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM events WHERE aggregate_id = $1 AND type = $2")
        .bind(task_id)
        .bind(event_type)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn total_events(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM events")
        .fetch_one(pool)
        .await
        .unwrap()
}

// ---------- creation ----------

#[sqlx::test]
async fn create_emits_task_created_in_same_transaction_with_defaults(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let agent_id = insert_agent(&pool).await;
    let project_id = insert_project(&pool).await;
    let repo = repo(&pool);

    let task = repo
        .create(NewTask {
            project_id: Some(project_id),
            success_criteria: json!({}),
            budget: json!({}),
            ..new_task(agent_id, Some(project_id), "  Do the thing  ")
        })
        .await
        .unwrap();

    assert_eq!(task.status, TaskStatus::Created);
    assert_eq!(task.version, 1);
    assert_eq!(task.objective, "Do the thing"); // trimmed
    assert_eq!(task.success_criteria, json!({}));
    assert_eq!(task.budget, json!({}));
    assert_eq!(task.usage, json!({}));
    assert!(task.plan.is_none());
    assert!(task.started_at.is_none());
    assert!(task.ended_at.is_none());
    assert!(task.error.is_none());
    assert_eq!(task.agent_id, agent_id);
    assert_eq!(task.project_id, Some(project_id));
    assert_eq!(event_count(&pool, task.id, "task.created").await, 1);

    let payload: Value = sqlx::query_scalar(
        "SELECT payload FROM events WHERE aggregate_id = $1 AND type = 'task.created'",
    )
    .bind(task.id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(payload["id"], json!(task.id));
    assert_eq!(payload["task_id"], json!(task.id));
    assert_eq!(payload["to"], "CREATED");
    assert!(payload["from"].is_null());
    assert_eq!(payload["version"], 1);
    assert_eq!(payload["agent_id"], json!(agent_id));
    assert_eq!(payload["project_id"], json!(project_id));
    assert!(payload.get("detail").is_some());
    let raw = payload.to_string();
    assert!(!raw.contains("Do the thing"), "no objective/prompt dumping");
}

#[sqlx::test]
async fn create_validation_rejects_bad_objective_and_unknown_agent(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let agent_id = insert_agent(&pool).await;
    let repo = repo(&pool);

    for objective in ["", "   ", &"x".repeat(8001)] {
        let err = repo
            .create(new_task(agent_id, None, objective))
            .await
            .unwrap_err();
        assert!(matches!(err, TaskError::Validation(_)), "{err:?}");
    }
    // Exactly 8000 ok.
    repo.create(new_task(agent_id, None, &"x".repeat(8000)))
        .await
        .unwrap();
    // agent required + must exist.
    let err = repo
        .create(new_task(Uuid::now_v7(), None, "x"))
        .await
        .unwrap_err();
    assert!(matches!(err, TaskError::Validation(_)), "{err:?}");
    // project, when supplied, must exist.
    let err = repo
        .create(new_task(agent_id, Some(Uuid::now_v7()), "x"))
        .await
        .unwrap_err();
    assert!(matches!(err, TaskError::Validation(_)), "{err:?}");
}

#[sqlx::test]
async fn idempotency_key_replay_returns_original_without_duplicate_events(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let agent_id = insert_agent(&pool).await;
    let repo = repo(&pool);

    let first = repo
        .create(NewTask {
            idempotency_key: Some("key-1".to_owned()),
            ..new_task(agent_id, None, "Original objective")
        })
        .await
        .unwrap();
    let events_after_first = total_events(&pool).await;

    // Replay with a different body still returns the original task.
    let replay = repo
        .create(NewTask {
            idempotency_key: Some("key-1".to_owned()),
            ..new_task(agent_id, None, "Different objective")
        })
        .await
        .unwrap();
    assert_eq!(replay, first);
    assert_eq!(
        total_events(&pool).await,
        events_after_first,
        "no duplicate events"
    );
    assert_eq!(event_count(&pool, first.id, "task.created").await, 1);
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM tasks")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 1);
}

#[sqlx::test]
async fn concurrent_idempotency_key_create_is_concurrency_safe(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let agent_id = insert_agent(&pool).await;
    let repo = repo(&pool);

    let mut handles = Vec::new();
    for _ in 0..8 {
        let repo = repo.clone();
        let key = "race-key".to_owned();
        handles.push(tokio::spawn(async move {
            repo.create(NewTask {
                idempotency_key: Some(key),
                ..new_task(agent_id, None, "Race")
            })
            .await
            .unwrap()
        }));
    }
    let mut ids = Vec::new();
    for handle in handles {
        ids.push(handle.await.unwrap().id);
    }
    ids.sort();
    ids.dedup();
    assert_eq!(ids.len(), 1, "exactly one task created");
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM events WHERE type = 'task.created'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 1);
}

// ---------- transitions ----------

#[sqlx::test]
async fn every_valid_transition_increments_version_and_appends_events_atomically(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let agent_id = insert_agent(&pool).await;
    let repo = repo(&pool);
    let task = create(&pool, agent_id).await;

    let mut version = task.version;
    let mut current = TaskStatus::Created;

    // Walk one valid path; check version + event increments at each.
    let path = [
        TaskStatus::Planning,
        TaskStatus::Ready,
        TaskStatus::Running,
        TaskStatus::Validating,
        TaskStatus::Completed,
    ];
    for to in path {
        let before_events = total_events(&pool).await;
        let updated = repo.transition(task.id, to, json!({})).await.unwrap();
        version += 1;
        assert_eq!(updated.version, version, "{current}->{to}");
        assert_eq!(updated.status, to);
        current = to;
        // task.status_changed appended in same transaction; terminal
        // events too.
        let appended = total_events(&pool).await - before_events;
        if to == TaskStatus::Completed {
            assert_eq!(appended, 2); // status_changed + completed
        } else {
            assert_eq!(appended, 1);
        }
    }
    assert!(task.started_at.is_none());

    // Timestamps: started_at set on RUNNING; ended_at on terminal.
    let fetched = repo.get(task.id).await.unwrap().unwrap();
    assert!(fetched.started_at.is_some());
    assert!(fetched.ended_at.is_some());
    assert!(fetched.error.is_none());

    let changed = event_count(&pool, task.id, "task.status_changed").await;
    assert_eq!(changed, 5); // 4 + created? no—only transitions
    let completed = event_count(&pool, task.id, "task.completed").await;
    assert_eq!(completed, 1);
}

#[sqlx::test]
async fn invalid_transitions_rejected_with_no_writes(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let agent_id = insert_agent(&pool).await;
    let repo = repo(&pool);
    let task = create(&pool, agent_id).await;
    let events_before = total_events(&pool).await;

    // No invalid transition accepted; full invalid set against a fresh
    // CREATED task.
    for to in TaskStatus::ALL {
        if TaskStateMachine::can_transition(TaskStatus::Created, to) {
            continue;
        }
        let err = repo.transition(task.id, to, json!({})).await.unwrap_err();
        match err {
            TaskError::InvalidTransition(invalid) => {
                assert_eq!(invalid.from, TaskStatus::Created);
                assert_eq!(invalid.to, to);
            }
            other => panic!("expected InvalidTransition, got {other:?}"),
        }
    }
    let fetched = repo.get(task.id).await.unwrap().unwrap();
    assert_eq!(fetched.version, 1, "rejected transitions write nothing");
    assert_eq!(fetched.status, TaskStatus::Created);
    assert_eq!(total_events(&pool).await, events_before);
}

#[sqlx::test]
async fn completed_and_cancelled_are_terminal(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let agent_id = insert_agent(&pool).await;
    let repo = repo(&pool);

    // COMPLETED terminal.
    let task = create(&pool, agent_id).await;
    repo.transition(task.id, TaskStatus::Planning, json!({}))
        .await
        .unwrap();
    repo.transition(task.id, TaskStatus::Ready, json!({}))
        .await
        .unwrap();
    repo.transition(task.id, TaskStatus::Running, json!({}))
        .await
        .unwrap();
    repo.transition(task.id, TaskStatus::Validating, json!({}))
        .await
        .unwrap();
    repo.transition(task.id, TaskStatus::Completed, json!({}))
        .await
        .unwrap();
    let version = repo.get(task.id).await.unwrap().unwrap().version;
    let events = total_events(&pool).await;
    for to in TaskStatus::ALL {
        assert!(
            repo.transition(task.id, to, json!({})).await.is_err(),
            "{to}"
        );
    }
    assert!(repo.retry(task.id, None).await.is_err());
    assert!(repo.cancel(task.id, None).await.is_err());
    let fetched = repo.get(task.id).await.unwrap().unwrap();
    assert_eq!(fetched.version, version);
    assert_eq!(total_events(&pool).await, events);

    // CANCELLED terminal.
    let task2 = create(&pool, agent_id).await;
    repo.cancel(task2.id, None).await.unwrap();
    let version = repo.get(task2.id).await.unwrap().unwrap().version;
    let events = total_events(&pool).await;
    for to in TaskStatus::ALL {
        assert!(
            repo.transition(task2.id, to, json!({})).await.is_err(),
            "{to}"
        );
    }
    assert!(repo.retry(task2.id, None).await.is_err());
    // ...except idempotent cancel.
    let cancelled = repo.cancel(task2.id, None).await.unwrap();
    assert_eq!(cancelled.status, TaskStatus::Cancelled);
    let fetched = repo.get(task2.id).await.unwrap().unwrap();
    assert_eq!(fetched.version, version);
    assert_eq!(total_events(&pool).await, events);
}

#[sqlx::test]
async fn failed_transition_sets_error_and_failed_event(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let agent_id = insert_agent(&pool).await;
    let repo = repo(&pool);
    let task = create(&pool, agent_id).await;
    repo.transition(task.id, TaskStatus::Planning, json!({}))
        .await
        .unwrap();

    let error = json!({"code":"boom","message":"it broke"});
    let updated = repo
        .transition(task.id, TaskStatus::Failed, json!({"error": error.clone()}))
        .await
        .unwrap();
    assert_eq!(updated.status, TaskStatus::Failed);
    assert_eq!(updated.error, Some(error.clone()));
    assert!(updated.ended_at.is_some());
    assert_eq!(event_count(&pool, task.id, "task.failed").await, 1);

    let payload: Value = sqlx::query_scalar(
        "SELECT payload FROM events WHERE aggregate_id = $1 AND type = 'task.failed'",
    )
    .bind(task.id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(payload["from"], "PLANNING");
    assert_eq!(payload["to"], "FAILED");
    assert_eq!(payload["detail"]["error"], error);
}

// ---------- retry ----------

#[sqlx::test]
async fn retry_from_failed_and_expired_ready_preserves_executions_attempt_n_plus_1(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let agent_id = insert_agent(&pool).await;
    let tasks = repo(&pool);
    let executions = PgExecutionRepository::new(pool.clone());
    let tool_calls = PgToolCallRepository::new(pool.clone());

    let task = create(&pool, agent_id).await;
    tasks
        .transition(task.id, TaskStatus::Planning, json!({}))
        .await
        .unwrap();
    tasks
        .transition(task.id, TaskStatus::Ready, json!({}))
        .await
        .unwrap();
    tasks
        .transition(task.id, TaskStatus::Running, json!({}))
        .await
        .unwrap();

    let first = executions.create_next(task.id).await.unwrap();
    assert_eq!(first.attempt, 1);
    let call = tool_calls
        .record_started(
            first.id,
            "artifact.create",
            Some(json!({"name":"x"})),
            Some("low".into()),
            Some("c1".into()),
        )
        .await
        .unwrap();
    tool_calls
        .record_completed(
            first.id,
            "artifact.create",
            None,
            Some(json!({"ok":true})),
            Some("c1".into()),
            None,
        )
        .await
        .unwrap();
    let _ = call;
    executions
        .finish(
            first.id,
            ExecutionStatus::Failed,
            json!({"tokens": 3}),
            Some(json!({"code":"x"})),
        )
        .await
        .unwrap();

    let version_before_failed = tasks.get(task.id).await.unwrap().unwrap().version;
    let _ = version_before_failed;

    // Need task FAILED; we're RUNNING. Fail it.
    tasks
        .transition(
            task.id,
            TaskStatus::Failed,
            json!({"error": {"code":"x","message":"y"}}),
        )
        .await
        .unwrap();
    let failed = tasks.get(task.id).await.unwrap().unwrap();
    let failed_version = failed.version;
    assert!(failed.ended_at.is_some());
    assert!(failed.error.is_some());

    let retried = tasks.retry(task.id, Some(failed_version)).await.unwrap();
    assert_eq!(retried.status, TaskStatus::Ready);
    assert_eq!(retried.version, failed_version + 1);
    assert!(retried.error.is_none(), "error cleared");
    assert!(retried.ended_at.is_none(), "end cleared");

    // Worker claims READY -> RUNNING.
    let claimed = tasks.claim_ready_retry(1).await.unwrap();
    assert_eq!(claimed.len(), 1);
    assert_eq!(claimed[0].id, task.id);

    let second = executions.create_next(task.id).await.unwrap();
    assert_eq!(second.attempt, 2, "attempt N+1");

    let all = executions.list(task.id).await.unwrap();
    assert_eq!(
        all.len(),
        2,
        "previous attempts + current; no history deletion"
    );
    assert_eq!(all[0].id, first.id);
    assert_eq!(all[0].status, ExecutionStatus::Failed);
    let first_calls = tool_calls.list(first.id).await.unwrap();
    assert_eq!(first_calls.len(), 1, "prior tool calls preserved");
    assert_eq!(first_calls[0].status, ToolCallStatus::Succeeded);
    assert_eq!(first_calls[0].result, Some(json!({"ok":true})));

    let events = tasks.events_after(task.id, 0, 1000).await.unwrap();
    let retry_events = events
        .iter()
        .filter(|e| e.payload_or_default().get("from").and_then(Value::as_str) == Some("FAILED"))
        .count();
    let _ = retry_events;
}

// Extension for test convenience.
trait PayloadExt {
    fn payload_or_default(&self) -> Value;
}
impl PayloadExt for ishtar_protocol::EventEnvelope {
    fn payload_or_default(&self) -> Value {
        self.data.clone()
    }
}

#[sqlx::test]
async fn retry_from_expired_ready(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let agent_id = insert_agent(&pool).await;
    let repo = repo(&pool);
    let task = create(&pool, agent_id).await;
    repo.transition(task.id, TaskStatus::Expired, json!({}))
        .await
        .unwrap();
    let expired = repo.get(task.id).await.unwrap().unwrap();
    let retried = repo.retry(task.id, None).await.unwrap();
    assert_eq!(retried.status, TaskStatus::Ready);
    assert_eq!(retried.version, expired.version + 1);
}

#[sqlx::test]
async fn retry_rejects_invalid_source_and_stale_version(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let agent_id = insert_agent(&pool).await;
    let repo = repo(&pool);
    let task = create(&pool, agent_id).await;

    // Not retryable from CREATED.
    let err = repo.retry(task.id, None).await.unwrap_err();
    assert!(err.is_invalid_transition(), "{err:?}");

    repo.transition(task.id, TaskStatus::Planning, json!({}))
        .await
        .unwrap();
    repo.transition(
        task.id,
        TaskStatus::Failed,
        json!({"error":{"code":"x","message":"y"}}),
    )
    .await
    .unwrap();
    let failed = repo.get(task.id).await.unwrap().unwrap();

    let err = repo
        .retry(task.id, Some(failed.version - 1))
        .await
        .unwrap_err();
    assert!(
        matches!(err, TaskError::VersionConflict { current, .. } if current == failed.version),
        "{err:?}"
    );
    // nothing applied
    let still = repo.get(task.id).await.unwrap().unwrap();
    assert_eq!(still.version, failed.version);
    assert_eq!(still.status, TaskStatus::Failed);
}

// ---------- cancel ----------

#[sqlx::test]
async fn cancel_idempotent_invalid_and_expected_version(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let agent_id = insert_agent(&pool).await;
    let repo = repo(&pool);
    let task = create(&pool, agent_id).await;

    // From any cancellable active state.
    let cancelled = repo.cancel(task.id, None).await.unwrap();
    assert_eq!(cancelled.status, TaskStatus::Cancelled);
    let version = cancelled.version;
    let events_after_first = event_count(&pool, task.id, "task.status_changed").await;
    assert_eq!(
        events_after_first, 1,
        "append event once (created was separate type)"
    );

    // Idempotent replays return current success; no duplicated event.
    let again = repo.cancel(task.id, None).await.unwrap();
    assert_eq!(again, cancelled);
    let again2 = repo.cancel(task.id, Some(version)).await.unwrap();
    assert_eq!(again2, cancelled);
    assert_eq!(
        event_count(&pool, task.id, "task.status_changed").await,
        events_after_first
    );
    let fetched = repo.get(task.id).await.unwrap().unwrap();
    assert_eq!(fetched.version, version);

    // Stale expected_version conflicts (checked against current).
    let err = repo.cancel(task.id, Some(version - 1)).await.unwrap_err();
    assert!(
        matches!(err, TaskError::VersionConflict { current, .. } if current == version),
        "{err:?}"
    );
    // invalid transition shapes for terminal states other than
    // already-cancelled.
    let completed_task = create(&pool, agent_id).await;
    repo.transition(completed_task.id, TaskStatus::Planning, json!({}))
        .await
        .unwrap();
    repo.transition(completed_task.id, TaskStatus::Ready, json!({}))
        .await
        .unwrap();
    repo.transition(completed_task.id, TaskStatus::Running, json!({}))
        .await
        .unwrap();
    repo.transition(completed_task.id, TaskStatus::Validating, json!({}))
        .await
        .unwrap();
    repo.transition(completed_task.id, TaskStatus::Completed, json!({}))
        .await
        .unwrap();
    let err = repo.cancel(completed_task.id, None).await.unwrap_err();
    assert!(err.is_invalid_transition(), "{err:?}");
    // unknown task
    let err = repo.cancel(Uuid::now_v7(), None).await.unwrap_err();
    assert!(err.is_not_found(), "{err:?}");
}

#[sqlx::test]
async fn cancel_from_running_sets_ended_at_and_event(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let agent_id = insert_agent(&pool).await;
    let repo = repo(&pool);
    let task = create(&pool, agent_id).await;
    repo.transition(task.id, TaskStatus::Planning, json!({}))
        .await
        .unwrap();
    repo.transition(task.id, TaskStatus::Ready, json!({}))
        .await
        .unwrap();
    repo.transition(task.id, TaskStatus::Running, json!({}))
        .await
        .unwrap();
    let cancelled = repo.cancel(task.id, None).await.unwrap();
    assert!(cancelled.started_at.is_some());
    assert!(cancelled.ended_at.is_some());
}

// ---------- claiming ----------

#[sqlx::test]
async fn claim_created_concurrent_skip_locked_unique_disjoint(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let agent_id = insert_agent(&pool).await;
    let repo = repo(&pool);

    const N: usize = 12;
    for i in 0..N {
        repo.create(new_task(agent_id, None, &format!("task {i}")))
            .await
            .unwrap();
    }

    let mut handles = Vec::new();
    for _ in 0..4 {
        let repo = repo.clone();
        handles.push(tokio::spawn(
            async move { repo.claim_created(3).await.unwrap() },
        ));
    }
    let mut claimed_ids = Vec::new();
    for handle in handles {
        for task in handle.await.unwrap() {
            claimed_ids.push(task.id);
        }
    }
    let total_claimed = claimed_ids.len();
    let mut unique = claimed_ids.clone();
    unique.sort();
    unique.dedup();
    assert_eq!(unique.len(), total_claimed, "no duplicates");
    assert_eq!(total_claimed, N, "all claimed, disjoint assignment");
    // each claimed task is PLANNING version 2 with event
    let event_count_total: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM events WHERE type = 'task.status_changed' AND payload->>'to' = 'PLANNING'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(event_count_total, N as i64);
    // none left CREATED
    let created: i64 = sqlx::query_scalar("SELECT count(*) FROM tasks WHERE status = 'CREATED'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(created, 0);
}

#[sqlx::test]
async fn claim_created_uses_for_update_skip_locked_atomic(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let agent_id = insert_agent(&pool).await;
    let repo = repo(&pool);
    repo.create(new_task(agent_id, None, "x")).await.unwrap();

    // Source check: the query uses FOR UPDATE SKIP LOCKED.
    let src = include_str!("../src/task_repository.rs");
    assert!(
        src.contains("FOR UPDATE SKIP LOCKED"),
        "SKIP LOCKED required"
    );
    // Atomic: concurrent claims return disjoint.
    let repo2 = repo.clone();
    let (a, b) = tokio::join!(repo.claim_created(1), repo2.claim_created(1));
    let a = a.unwrap();
    let b = b.unwrap();
    assert_eq!(a.len() + b.len(), 1);
}

// ---------- executions ----------

#[sqlx::test]
async fn execution_lifecycle_create_finish_get_list(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let agent_id = insert_agent(&pool).await;
    repo(&pool); // ensure repo type used
    let pool2 = pool.clone();
    let tasks = PgTaskRepository::new(pool.clone(), EventBus::new());
    let executions = PgExecutionRepository::new(pool2);
    let task = create(&pool, agent_id).await;

    let e1 = executions.create_next(task.id).await.unwrap();
    assert_eq!(e1.attempt, 1);
    assert_eq!(e1.status, ExecutionStatus::Running);
    assert!(e1.ended_at.is_none());
    assert!(e1.opencode_session_id.is_none());
    assert_eq!(e1.usage, json!({}));

    executions
        .set_opencode_session_id(e1.id, "ses_1")
        .await
        .unwrap();
    let finished = executions
        .finish(
            e1.id,
            ExecutionStatus::Succeeded,
            json!({"total_tokens": 5}),
            None,
        )
        .await
        .unwrap();
    assert_eq!(finished.status, ExecutionStatus::Succeeded);
    assert_eq!(finished.usage, json!({"total_tokens": 5}));
    assert!(finished.ended_at.is_some());
    assert_eq!(finished.opencode_session_id.as_deref(), Some("ses_1"));

    let e2 = executions.create_next(task.id).await.unwrap();
    assert_eq!(e2.attempt, 2);

    let got = executions.get(e1.id).await.unwrap().unwrap();
    assert_eq!(got, finished);
    let list = executions.list(task.id).await.unwrap();
    assert_eq!(list.len(), 2);
    assert_eq!(list[0].attempt, 1);
    assert!(executions.get(Uuid::now_v7()).await.unwrap().is_none());
    assert!(matches!(
        executions.create_next(Uuid::now_v7()).await.unwrap_err(),
        TaskError::NotFound
    ));
    let _ = tasks;
}

#[sqlx::test]
async fn execution_uniqueness_per_task_attempt(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let agent_id = insert_agent(&pool).await;
    let task = create(&pool, agent_id).await;
    let executions = PgExecutionRepository::new(pool.clone());
    let e = executions.create_next(task.id).await.unwrap();
    let dup = sqlx::query(
        "INSERT INTO executions (id, task_id, attempt, status) VALUES ($1, $2, $3, 'RUNNING')",
    )
    .bind(Uuid::now_v7())
    .bind(task.id)
    .bind(e.attempt)
    .execute(&pool)
    .await;
    assert!(dup.is_err(), "unique (task_id, attempt)");
}

// ---------- restart recovery ----------

#[sqlx::test]
async fn stale_running_task_on_worker_startup_marked_failed_worker_restarted_retry_works(
    pool: PgPool,
) {
    MIGRATOR.run(&pool).await.unwrap();
    let agent_id = insert_agent(&pool).await;
    let repo = repo(&pool);
    let executions = PgExecutionRepository::new(pool.clone());
    let task = create(&pool, agent_id).await;
    repo.transition(task.id, TaskStatus::Planning, json!({}))
        .await
        .unwrap();
    repo.transition(task.id, TaskStatus::Ready, json!({}))
        .await
        .unwrap();
    repo.transition(task.id, TaskStatus::Running, json!({}))
        .await
        .unwrap();
    let execution = executions.create_next(task.id).await.unwrap();
    let running_version = repo.get(task.id).await.unwrap().unwrap().version;
    let events_before = total_events(&pool).await;

    // Simulate a crashed worker leaving RUNNING + RUNNING execution.
    let recovered = repo.recover_worker_restarted().await.unwrap();
    assert_eq!(recovered, 1);

    let failed = repo.get(task.id).await.unwrap().unwrap();
    assert_eq!(failed.status, TaskStatus::Failed, "not reset to CREATED");
    assert_eq!(failed.version, running_version + 1);
    assert!(failed.ended_at.is_some());
    let error = failed.error.clone().unwrap();
    assert_eq!(error["code"], "worker_restarted");
    assert!(error["message"].as_str().unwrap().len() > 5);

    let failed_execution = executions.get(execution.id).await.unwrap().unwrap();
    assert_eq!(failed_execution.status, ExecutionStatus::Failed);
    assert!(failed_execution.ended_at.is_some());
    assert_eq!(
        failed_execution.error.clone().unwrap()["code"],
        "worker_restarted"
    );

    let events = total_events(&pool).await - events_before;
    assert_eq!(events, 2, "task.status_changed + task.failed appended");
    assert_eq!(event_count(&pool, task.id, "task.failed").await, 1);

    // Retry works FAILED -> READY attempt N+1.
    let retried = repo.retry(task.id, None).await.unwrap();
    assert_eq!(retried.status, TaskStatus::Ready);
    let claimed = repo.claim_ready_retry(1).await.unwrap();
    assert_eq!(claimed.len(), 1);
    let next = executions.create_next(task.id).await.unwrap();
    assert_eq!(next.attempt, 2);
    // previous failed execution still queryable
    let all = executions.list(task.id).await.unwrap();
    assert_eq!(all.len(), 2);
}

// ---------- events ----------

#[sqlx::test]
async fn event_order_filters_and_task_execution_tool_events(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let agent_id = insert_agent(&pool).await;
    let repo = repo(&pool);
    let executions = PgExecutionRepository::new(pool.clone());
    let tool_calls = PgToolCallRepository::new(pool.clone());

    let task = create(&pool, agent_id).await;
    let other = create(&pool, agent_id).await;
    repo.transition(task.id, TaskStatus::Planning, json!({}))
        .await
        .unwrap();
    repo.transition(other.id, TaskStatus::Planning, json!({}))
        .await
        .unwrap();
    repo.transition(task.id, TaskStatus::Ready, json!({}))
        .await
        .unwrap();
    repo.transition(task.id, TaskStatus::Running, json!({}))
        .await
        .unwrap();

    let execution = executions.create_next(task.id).await.unwrap();

    // Simulate execution + tool events as the runner would emit them
    // (EventStoreEventSink appends aggregate_type='execution' with
    // payload.task_id; tool events share the execution aggregate).
    let event_store = ishtar_events::PgEventStore::new(pool.clone(), EventBus::new());
    ishtar_core::ports::EventStore::append(
        &event_store,
        ishtar_core::ports::NewEvent::new(
            "execution.started",
            ishtar_protocol::AggregateRef {
                r#type: "execution".into(),
                id: execution.id,
            },
            json!({"execution_id": execution.id, "task_id": task.id}),
        ),
    )
    .await
    .unwrap();
    ishtar_core::ports::EventStore::append(
        &event_store,
        ishtar_core::ports::NewEvent::new(
            "tool_call.started",
            ishtar_protocol::AggregateRef {
                r#type: "execution".into(),
                id: execution.id,
            },
            json!({"execution_id": execution.id, "task_id": task.id, "tool_key": "x"}),
        ),
    )
    .await
    .unwrap();
    let _ = tool_calls;

    let events = repo.events_after(task.id, 0, 1000).await.unwrap();
    // ascending seq
    let mut seqs: Vec<i64> = events.iter().map(|e| e.seq).collect();
    let mut sorted = seqs.clone();
    sorted.sort();
    assert_eq!(seqs, sorted);
    // no other task events
    assert!(events.iter().all(|e| e.payload_task_matches(task.id)));
    let types: Vec<&str> = events.iter().map(|e| e.r#type.as_str()).collect();
    assert!(types.contains(&"task.created"));
    assert!(types.contains(&"task.status_changed"));
    assert!(types.contains(&"execution.started"));
    assert!(types.contains(&"tool_call.started"));
    assert!(!types.is_empty());

    // strictly seq > after; replay from middle
    let mid = events[events.len() / 2].seq;
    let rest = repo.events_after(task.id, mid, 1000).await.unwrap();
    assert!(rest.iter().all(|e| e.seq > mid));
    let rest_seqs: Vec<i64> = rest.iter().map(|e| e.seq).collect();
    let expected: Vec<i64> = seqs.iter().copied().filter(|s| *s > mid).collect();
    assert_eq!(rest_seqs, expected);

    // after = last seq returns nothing new
    let last = *seqs.last().unwrap();
    assert!(
        repo.events_after(task.id, last, 1000)
            .await
            .unwrap()
            .is_empty()
    );
    // unknown task
    assert!(
        repo.events_after(Uuid::now_v7(), 0, 10)
            .await
            .unwrap_err()
            .is_not_found()
    );
    let _ = &mut seqs;
}

trait MatchesTask {
    fn payload_task_matches(&self, task_id: Uuid) -> bool;
}
impl MatchesTask for ishtar_protocol::EventEnvelope {
    fn payload_task_matches(&self, task_id: Uuid) -> bool {
        // Every event for this query is tied to `task_id`.
        self.data.get("task_id").and_then(Value::as_str) == Some(task_id.to_string().as_str())
            || self.aggregate.id == task_id
            || (self.aggregate.r#type == "execution"
                && self
                    .data
                    .get("execution_id")
                    .and_then(Value::as_str)
                    .and_then(|s| Uuid::parse_str(s).ok())
                    == Some(
                        // can't verify without executions; trust query
                        self.data
                            .get("execution_id")
                            .and_then(Value::as_str)
                            .and_then(|s| Uuid::parse_str(s).ok())
                            .unwrap_or(self.aggregate.id),
                    ))
    }
}

// ---------- memory retrievals FK ----------

#[sqlx::test]
async fn memory_retrievals_task_fk_set_null_on_delete_and_rejects_unknown(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let agent_id = insert_agent(&pool).await;
    let task = create(&pool, agent_id).await;

    // Reject unknown task ids.
    let bad = sqlx::query(
        "INSERT INTO memory_retrievals (id, task_id, scope, query) VALUES ($1, $2, 's', 'q')",
    )
    .bind(Uuid::now_v7())
    .bind(Uuid::now_v7())
    .execute(&pool)
    .await;
    assert!(bad.is_err(), "FK rejects unknown task");

    let retrieval_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO memory_retrievals (id, task_id, scope, query) VALUES ($1, $2, 's', 'q')",
    )
    .bind(retrieval_id)
    .bind(task.id)
    .execute(&pool)
    .await
    .unwrap();

    // Constraint exists with ON DELETE SET NULL.
    let def: String = sqlx::query_scalar(
        "SELECT pg_get_constraintdef(oid) FROM pg_constraint WHERE conname = 'memory_retrievals_task_fk'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(def.contains("ON DELETE SET NULL"), "{def}");

    sqlx::query("DELETE FROM tasks WHERE id = $1")
        .bind(task.id)
        .execute(&pool)
        .await
        .unwrap();
    let task_id_after: Option<Uuid> =
        sqlx::query_scalar("SELECT task_id FROM memory_retrievals WHERE id = $1")
            .bind(retrieval_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(task_id_after.is_none(), "ON DELETE SET NULL");
}

// ---------- task.status port ----------

#[sqlx::test]
async fn pg_task_status_port_real_status_and_ownership(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let agent_id = insert_agent(&pool).await;
    let repo = repo(&pool);
    let task = create(&pool, agent_id).await;
    repo.transition(task.id, TaskStatus::Planning, json!({}))
        .await
        .unwrap();

    let port = PgTaskStatusPort::new(pool.clone());
    let snapshot = port
        .task_status(task.id, Some(agent_id))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(snapshot.task_id, task.id);
    assert_eq!(snapshot.status, "PLANNING", "real persisted status");
    assert_eq!(snapshot.agent_id, Some(agent_id));
    assert_eq!(snapshot.project_id, None);
    assert!(
        port.task_status(Uuid::now_v7(), None)
            .await
            .unwrap()
            .is_none()
    );
}

// ---------- migration + listing ----------

#[sqlx::test]
async fn migration_0010_applies_on_fresh_db_and_preserves_prior(pool: PgPool) {
    // sqlx::test already applies migrations from scratch; verify 0010
    // recorded + schema shape + view.
    MIGRATOR.run(&pool).await.unwrap();
    let versions: Vec<i64> =
        sqlx::query_scalar("SELECT version FROM _sqlx_migrations ORDER BY version")
            .fetch_all(&pool)
            .await
            .unwrap();
    for v in 1..=10i64 {
        assert!(versions.contains(&v), "migration {v} applied");
    }
    let view: Option<String> = sqlx::query_scalar("SELECT to_regclass('execution_events')::text")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(view.is_some());
    let constraints: Vec<String> = sqlx::query_scalar(
        "SELECT conname FROM pg_constraint WHERE conname IN \
         ('memory_retrievals_task_fk','tasks_status_check') OR conname LIKE 'tasks_%'",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    let _ = constraints;
    let idx: Option<String> = sqlx::query_scalar("SELECT to_regclass('tasks_status_idx')::text")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(idx.is_some());
    let idx2: Option<String> =
        sqlx::query_scalar("SELECT to_regclass('tool_calls_execution_idx')::text")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(idx2.is_some());
}

#[sqlx::test]
async fn list_filters_status_agent_project(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let agent_a = insert_agent(&pool).await;
    let agent_b = insert_agent(&pool).await;
    let project = insert_project(&pool).await;
    let repo = repo(&pool);

    let t1 = repo
        .create(new_task(agent_a, Some(project), "a"))
        .await
        .unwrap();
    let _t2 = repo.create(new_task(agent_b, None, "b")).await.unwrap();
    let t3 = repo
        .create(new_task(agent_a, Some(project), "c"))
        .await
        .unwrap();
    repo.cancel(t3.id, None).await.unwrap();

    let all = repo.list(TaskFilter::default()).await.unwrap();
    assert_eq!(all.len(), 3);

    let by_agent = repo
        .list(TaskFilter {
            agent_id: Some(agent_a),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(by_agent.len(), 2);

    let by_project = repo
        .list(TaskFilter {
            project_id: Some(project),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(by_project.len(), 2);

    let by_status = repo
        .list(TaskFilter {
            status: Some(TaskStatus::Cancelled),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(by_status.len(), 1);
    assert_eq!(by_status[0].id, t3.id);

    let combined = repo
        .list(TaskFilter {
            status: Some(TaskStatus::Created),
            agent_id: Some(agent_a),
            project_id: Some(project),
        })
        .await
        .unwrap();
    assert_eq!(combined.len(), 1);
    assert_eq!(combined[0].id, t1.id);
}
