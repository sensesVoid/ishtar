//! AUT-02 worker claiming tests: pure retry-policy/transient/backoff
//! helpers plus real-Postgres scheduled claiming (atomic task+run
//! creation, window filtering, replay, concurrency, rollback).

use chrono::{DateTime, Utc};
use ishtar_events::EventBus;
use ishtar_scheduler::{
    NewScheduledJob, PgScheduleRepository, RetryPolicy, is_transient_error_code,
    scheduled_task_idempotency_key,
};
use serde_json::json;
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

fn repo(pool: &PgPool) -> PgScheduleRepository {
    PgScheduleRepository::new(pool.clone(), EventBus::new())
}

async fn every_minute_job(pool: &PgPool, agent_id: Uuid, now: DateTime<Utc>) -> Uuid {
    let mut input = NewScheduledJob::new(agent_id, "Tick", "* * * * *", "UTC", "Do the thing");
    input.success_criteria = json!({"done": true});
    input.budget = json!({"max": 10});
    repo(pool).create(input, now).await.unwrap().id
}

async fn events(pool: &PgPool, aggregate_type: &str, id: Uuid) -> Vec<String> {
    sqlx::query_scalar::<_, String>(
        "SELECT type FROM events WHERE aggregate_type = $1 AND aggregate_id = $2 ORDER BY seq ASC",
    )
    .bind(aggregate_type)
    .bind(id)
    .fetch_all(pool)
    .await
    .unwrap()
}

async fn count(pool: &PgPool, sql: &str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
}

// ---------- pure helpers ----------

#[test]
fn retry_policy_defaults_and_sanitizes_invalid_values() {
    assert_eq!(
        RetryPolicy::default(),
        RetryPolicy {
            max_attempts: 3,
            backoff_secs: 60
        }
    );
    assert_eq!(
        RetryPolicy::parse(&json!({})),
        RetryPolicy {
            max_attempts: 3,
            backoff_secs: 60
        }
    );
    assert_eq!(
        RetryPolicy::parse(&json!({"max_attempts": 0, "backoff_secs": -5})),
        RetryPolicy {
            max_attempts: 3,
            backoff_secs: 60
        }
    );
    assert_eq!(
        RetryPolicy::parse(&json!({"max_attempts": 5, "backoff_secs": 30})),
        RetryPolicy {
            max_attempts: 5,
            backoff_secs: 30
        }
    );
    // Per-field fallback: bad max_attempts does not discard a good backoff.
    assert_eq!(
        RetryPolicy::parse(&json!({"max_attempts": "x", "backoff_secs": 45})),
        RetryPolicy {
            max_attempts: 3,
            backoff_secs: 45
        }
    );
    assert_eq!(
        RetryPolicy::parse(&json!("not-an-object")),
        RetryPolicy {
            max_attempts: 3,
            backoff_secs: 60
        }
    );
}

#[test]
fn transient_error_codes_allowlist_and_deterministic_rejected() {
    for code in [
        "provider_unavailable",
        "gateway_timeout",
        "gateway_unavailable",
        "timeout",
        "worker_shutdown",
        "worker_restarted",
        "database_connection_loss",
        "database_connection",
        "database",
    ] {
        assert!(is_transient_error_code(code), "{code} must be transient");
    }
    for code in [
        "invalid_skill_refs",
        "validation",
        "validation_failed",
        "permission_denied",
        "approval_denied",
        "approval_expired",
        "approval_cancelled",
        "budget_exceeded",
        "agent_not_found",
        "cancelled",
        "gateway_execution_failed",
        "",
        "unknown_thing",
    ] {
        assert!(
            !is_transient_error_code(code),
            "{code} must not be transient"
        );
    }
}

#[test]
fn backoff_doubles_from_failed_attempt_and_caps_at_one_hour() {
    let policy = RetryPolicy {
        max_attempts: 5,
        backoff_secs: 60,
    };
    assert_eq!(policy.delay_secs_for_attempt(1), 60);
    assert_eq!(policy.delay_secs_for_attempt(2), 120);
    assert_eq!(policy.delay_secs_for_attempt(3), 240);
    assert_eq!(policy.delay_secs_for_attempt(0), 60);

    let slow = RetryPolicy {
        max_attempts: 9,
        backoff_secs: 1800,
    };
    assert_eq!(slow.delay_secs_for_attempt(1), 1800);
    assert_eq!(slow.delay_secs_for_attempt(2), 3600);
    assert_eq!(slow.delay_secs_for_attempt(3), 3600, "capped at 1 hour");
    assert_eq!(slow.delay_secs_for_attempt(100), 3600, "no overflow");
}

#[test]
fn scheduled_task_idempotency_key_is_stable_rfc3339_utc() {
    let job_id = Uuid::parse_str("0192d8a0-0000-7000-8000-000000000001").unwrap();
    assert_eq!(
        scheduled_task_idempotency_key(job_id, utc("2024-01-01T02:30:00Z")),
        format!("schedule:{job_id}:2024-01-01T02:30:00Z")
    );
    assert_eq!(
        scheduled_task_idempotency_key(job_id, utc("2024-01-01T02:30:00.123456Z")),
        format!("schedule:{job_id}:2024-01-01T02:30:00.123456Z")
    );
}

// ---------- scheduled claiming ----------

#[sqlx::test]
async fn claim_due_scheduled_creates_task_run_advances_and_triggered_once(pool: PgPool) {
    let agent_id = setup(&pool).await;
    let job_id = every_minute_job(&pool, agent_id, utc("2024-01-01T00:00:00Z")).await;

    let claimed = repo(&pool)
        .claim_due_scheduled(utc("2024-01-01T00:01:00Z"), 10)
        .await
        .unwrap();
    assert_eq!(claimed.len(), 1);
    let claim = &claimed[0];
    assert_eq!(claim.job_id, job_id);
    assert_eq!(claim.attempt, 1);
    assert!(claim.created_task);
    assert_eq!(claim.scheduled_for, utc("2024-01-01T00:01:00Z"));

    let key = scheduled_task_idempotency_key(job_id, utc("2024-01-01T00:01:00Z"));
    let task: (Uuid, String, Uuid, Option<Uuid>, String, serde_json::Value, serde_json::Value, i32, Option<String>) =
        sqlx::query_as(
            "SELECT id, status, agent_id, parent_task_id, objective, success_criteria, budget, priority, idempotency_key \
             FROM tasks WHERE idempotency_key = $1",
        )
        .bind(&key)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(task.0, claim.task_id);
    assert_eq!(task.1, "CREATED");
    assert_eq!(task.2, agent_id);
    assert_eq!(task.3, None);
    assert_eq!(task.4, "Do the thing");
    assert_eq!(task.5, json!({"done": true}));
    assert_eq!(task.6, json!({"max": 10}));
    assert_eq!(task.7, 0);
    assert_eq!(task.8.as_deref(), Some(key.as_str()));

    let run: (Uuid, Uuid, String, i32, Option<Uuid>) = sqlx::query_as(
        "SELECT id, job_id, status, attempt, task_id FROM job_runs WHERE job_id = $1",
    )
    .bind(job_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(run.0, claim.job_run_id);
    assert_eq!(run.1, job_id);
    assert_eq!(run.2, "pending");
    assert_eq!(run.3, 1);
    assert_eq!(run.4, Some(claim.task_id));

    let job = repo(&pool).get(job_id).await.unwrap().unwrap();
    assert_eq!(job.next_run_at, Some(utc("2024-01-01T00:02:00Z")));
    assert_eq!(job.last_run_at, Some(utc("2024-01-01T00:01:00Z")));

    assert_eq!(
        events(&pool, "schedule", job_id).await,
        vec!["schedule.created", "config.versioned", "schedule.triggered"]
    );
    assert_eq!(
        events(&pool, "task", claim.task_id).await,
        vec!["task.created"]
    );

    // Same instant again: nothing new is due and nothing duplicates.
    let again = repo(&pool)
        .claim_due_scheduled(utc("2024-01-01T00:01:00Z"), 10)
        .await
        .unwrap();
    assert!(again.is_empty());
    assert_eq!(count(&pool, "SELECT count(*) FROM tasks").await, 1);
    assert_eq!(count(&pool, "SELECT count(*) FROM job_runs").await, 1);
}

#[sqlx::test]
async fn claim_due_scheduled_respects_window_and_completes_at_ends_at(pool: PgPool) {
    let agent_id = setup(&pool).await;

    // Occurrence at ends_at is outside [starts_at, ends_at): no fire,
    // job completes exactly once.
    let mut ending = NewScheduledJob::new(agent_id, "Ending", "* * * * *", "UTC", "End me");
    ending.ends_at = Some(utc("2024-01-01T00:10:00Z"));
    let ending_id = repo(&pool)
        .create(ending, utc("2024-01-01T00:00:00Z"))
        .await
        .unwrap()
        .id;
    sqlx::query("UPDATE scheduled_jobs SET next_run_at = $2 WHERE id = $1")
        .bind(ending_id)
        .bind(utc("2024-01-01T00:10:00Z"))
        .execute(&pool)
        .await
        .unwrap();

    // Premature next_run before starts_at: not fired, advanced to the
    // first occurrence inside the window.
    let mut starting = NewScheduledJob::new(agent_id, "Starting", "* * * * *", "UTC", "Start me");
    starting.starts_at = Some(utc("2024-01-01T01:00:00Z"));
    let starting_id = repo(&pool)
        .create(starting, utc("2024-01-01T00:00:00Z"))
        .await
        .unwrap()
        .id;
    sqlx::query("UPDATE scheduled_jobs SET next_run_at = $2 WHERE id = $1")
        .bind(starting_id)
        .bind(utc("2024-01-01T00:30:00Z"))
        .execute(&pool)
        .await
        .unwrap();

    let claimed = repo(&pool)
        .claim_due_scheduled(utc("2024-01-01T00:30:00Z"), 10)
        .await
        .unwrap();
    assert!(claimed.is_empty(), "outside-window occurrences never fire");
    assert_eq!(count(&pool, "SELECT count(*) FROM tasks").await, 0);
    assert_eq!(count(&pool, "SELECT count(*) FROM job_runs").await, 0);

    let ending_job = repo(&pool).get(ending_id).await.unwrap().unwrap();
    assert!(!ending_job.enabled);
    assert_eq!(ending_job.next_run_at, None);
    assert_eq!(
        events(&pool, "schedule", ending_id).await,
        vec!["schedule.created", "config.versioned", "schedule.completed"]
    );

    let starting_job = repo(&pool).get(starting_id).await.unwrap().unwrap();
    assert!(starting_job.enabled);
    assert_eq!(starting_job.next_run_at, Some(utc("2024-01-01T01:00:00Z")));

    // Re-claiming does not duplicate schedule.completed.
    repo(&pool)
        .claim_due_scheduled(utc("2024-01-01T01:00:00Z"), 10)
        .await
        .unwrap();
    assert_eq!(
        events(&pool, "schedule", ending_id).await,
        vec!["schedule.created", "config.versioned", "schedule.completed"]
    );
}

#[sqlx::test]
async fn claim_due_scheduled_concurrent_workers_claim_disjoint(pool: PgPool) {
    let agent_id = setup(&pool).await;
    let job_a = every_minute_job(&pool, agent_id, utc("2024-01-01T00:00:00Z")).await;
    let job_b = every_minute_job(&pool, agent_id, utc("2024-01-01T00:00:00Z")).await;

    let repo_a = repo(&pool);
    let repo_b = repo(&pool);
    let (first, second) = tokio::join!(
        repo_a.claim_due_scheduled(utc("2024-01-01T00:01:00Z"), 10),
        repo_b.claim_due_scheduled(utc("2024-01-01T00:01:00Z"), 10),
    );
    let first = first.unwrap();
    let second = second.unwrap();
    let mut job_ids: Vec<Uuid> = first
        .iter()
        .chain(second.iter())
        .map(|c| c.job_id)
        .collect();
    job_ids.sort();
    let mut expected = vec![job_a, job_b];
    expected.sort();
    assert_eq!(job_ids, expected, "workers claim disjoint jobs");
    assert_eq!(count(&pool, "SELECT count(*) FROM tasks").await, 2);
    assert_eq!(count(&pool, "SELECT count(*) FROM job_runs").await, 2);
}

#[sqlx::test]
async fn claim_due_scheduled_replay_existing_preserves_next_and_no_duplicates(pool: PgPool) {
    let agent_id = setup(&pool).await;
    let job_id = every_minute_job(&pool, agent_id, utc("2024-01-01T00:00:00Z")).await;
    let first = repo(&pool)
        .claim_due_scheduled(utc("2024-01-01T00:01:00Z"), 10)
        .await
        .unwrap();
    assert_eq!(first.len(), 1);

    // Simulate a post-commit replay state: next_run_at still points at
    // the already-created occurrence.
    sqlx::query("UPDATE scheduled_jobs SET next_run_at = $2 WHERE id = $1")
        .bind(job_id)
        .bind(utc("2024-01-01T00:01:00Z"))
        .execute(&pool)
        .await
        .unwrap();

    let replay = repo(&pool)
        .claim_due_scheduled(utc("2024-01-01T00:01:30Z"), 10)
        .await
        .unwrap();
    assert_eq!(replay.len(), 1);
    assert_eq!(replay[0].task_id, first[0].task_id);
    assert_eq!(replay[0].job_run_id, first[0].job_run_id);
    assert!(!replay[0].created_task);

    let job = repo(&pool).get(job_id).await.unwrap().unwrap();
    assert_eq!(
        job.next_run_at,
        Some(utc("2024-01-01T00:01:00Z")),
        "existing next_run_at preserved on replay"
    );
    assert_eq!(count(&pool, "SELECT count(*) FROM tasks").await, 1);
    assert_eq!(count(&pool, "SELECT count(*) FROM job_runs").await, 1);
    assert_eq!(
        events(&pool, "task", first[0].task_id).await,
        vec!["task.created"]
    );
    assert_eq!(
        events(&pool, "schedule", job_id).await,
        vec!["schedule.created", "config.versioned", "schedule.triggered"]
    );
}

#[sqlx::test]
async fn claim_due_scheduled_rolls_back_when_task_insert_fails(pool: PgPool) {
    let agent_id = setup(&pool).await;
    let bogus_agent = Uuid::now_v7();
    let job_id = Uuid::now_v7();

    // Insert a job referencing a missing agent (FK triggers bypassed
    // for this session only) so the task insert inside claiming fails
    // and the whole per-occurrence transaction must roll back.
    {
        let mut conn = pool.acquire().await.unwrap();
        sqlx::query("SET session_replication_role = 'replica'")
            .execute(&mut *conn)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO scheduled_jobs (id, name, cron, timezone, agent_id, objective, enabled, next_run_at) \
             VALUES ($1, 'Bogus', '* * * * *', 'UTC', $2, 'Will fail', true, $3)",
        )
        .bind(job_id)
        .bind(bogus_agent)
        .bind(utc("2024-01-01T00:01:00Z"))
        .execute(&mut *conn)
        .await
        .unwrap();
        sqlx::query("SET session_replication_role = 'origin'")
            .execute(&mut *conn)
            .await
            .unwrap();
    }

    let claimed = repo(&pool)
        .claim_due_scheduled(utc("2024-01-01T00:01:00Z"), 10)
        .await
        .unwrap();
    assert!(claimed.is_empty(), "failed occurrence creates nothing");
    assert_eq!(count(&pool, "SELECT count(*) FROM tasks").await, 0);
    assert_eq!(count(&pool, "SELECT count(*) FROM job_runs").await, 0);
    let job = repo(&pool).get(job_id).await.unwrap().unwrap();
    assert_eq!(
        job.next_run_at,
        Some(utc("2024-01-01T00:01:00Z")),
        "advance rolled back with the failed inserts"
    );

    // Fix the agent reference; the same occurrence now claims once.
    {
        let mut conn = pool.acquire().await.unwrap();
        sqlx::query("SET session_replication_role = 'replica'")
            .execute(&mut *conn)
            .await
            .unwrap();
        sqlx::query("UPDATE scheduled_jobs SET agent_id = $2 WHERE id = $1")
            .bind(job_id)
            .bind(agent_id)
            .execute(&mut *conn)
            .await
            .unwrap();
        sqlx::query("SET session_replication_role = 'origin'")
            .execute(&mut *conn)
            .await
            .unwrap();
    }
    let claimed = repo(&pool)
        .claim_due_scheduled(utc("2024-01-01T00:01:00Z"), 10)
        .await
        .unwrap();
    assert_eq!(claimed.len(), 1);
    assert_eq!(count(&pool, "SELECT count(*) FROM tasks").await, 1);
    assert_eq!(count(&pool, "SELECT count(*) FROM job_runs").await, 1);
}

#[sqlx::test]
async fn claim_due_scheduled_skips_invalid_cron_without_poisoning_others(pool: PgPool) {
    let agent_id = setup(&pool).await;
    let valid_id = every_minute_job(&pool, agent_id, utc("2024-01-01T00:00:00Z")).await;
    let invalid_id = every_minute_job(&pool, agent_id, utc("2024-01-01T00:00:00Z")).await;
    sqlx::query("UPDATE scheduled_jobs SET cron = 'bogus', next_run_at = $2 WHERE id = $1")
        .bind(invalid_id)
        .bind(utc("2024-01-01T00:00:30Z"))
        .execute(&pool)
        .await
        .unwrap();

    let claimed = repo(&pool)
        .claim_due_scheduled(utc("2024-01-01T00:01:00Z"), 10)
        .await
        .unwrap();
    assert_eq!(claimed.len(), 1);
    assert_eq!(claimed[0].job_id, valid_id);

    let invalid = repo(&pool).get(invalid_id).await.unwrap().unwrap();
    assert_eq!(invalid.next_run_at, Some(utc("2024-01-01T00:00:30Z")));
    assert_eq!(count(&pool, "SELECT count(*) FROM tasks").await, 1);
    assert_eq!(count(&pool, "SELECT count(*) FROM job_runs").await, 1);
}

// ---------- job_runs outcome tracking + retries ----------

async fn claimed_scheduled(pool: &PgPool, agent_id: Uuid) -> (Uuid, Uuid, Uuid) {
    let job_id = every_minute_job(pool, agent_id, utc("2024-01-01T00:00:00Z")).await;
    let claimed = repo(pool)
        .claim_due_scheduled(utc("2024-01-01T00:01:00Z"), 10)
        .await
        .unwrap();
    assert_eq!(claimed.len(), 1);
    (job_id, claimed[0].task_id, claimed[0].job_run_id)
}

async fn set_task(pool: &PgPool, task_id: Uuid, status: &str, error: Option<serde_json::Value>) {
    sqlx::query("UPDATE tasks SET status = $2, error = $3 WHERE id = $1")
        .bind(task_id)
        .bind(status)
        .bind(&error)
        .execute(pool)
        .await
        .unwrap();
}

async fn job_run(
    pool: &PgPool,
    run_id: Uuid,
) -> (
    String,
    i32,
    Option<Uuid>,
    Option<DateTime<Utc>>,
    Option<DateTime<Utc>>,
    Option<DateTime<Utc>>,
    Option<serde_json::Value>,
) {
    sqlx::query_as(
        "SELECT status, attempt, task_id, next_attempt_at, started_at, ended_at, error \
         FROM job_runs WHERE id = $1",
    )
    .bind(run_id)
    .fetch_one(pool)
    .await
    .unwrap()
}

#[sqlx::test]
async fn mark_started_then_sync_succeeded_clears_retry_fields(pool: PgPool) {
    let agent_id = setup(&pool).await;
    let (_job_id, task_id, run_id) = claimed_scheduled(&pool, agent_id).await;

    let started = repo(&pool)
        .mark_job_run_started(task_id, utc("2024-01-01T00:02:00Z"))
        .await
        .unwrap();
    assert!(started);
    let run = job_run(&pool, run_id).await;
    assert_eq!(run.0, "running");
    assert_eq!(run.4, Some(utc("2024-01-01T00:02:00Z")));

    set_task(&pool, task_id, "COMPLETED", None).await;
    let synced = repo(&pool)
        .sync_job_run_outcome(task_id, utc("2024-01-01T00:03:00Z"))
        .await
        .unwrap();
    assert!(synced);
    let run = job_run(&pool, run_id).await;
    assert_eq!(run.0, "succeeded");
    assert_eq!(run.3, None, "no retry scheduled after success");
    assert_eq!(run.5, Some(utc("2024-01-01T00:03:00Z")));
    assert_eq!(run.6, None);
    assert_eq!(
        run.4,
        Some(utc("2024-01-01T00:02:00Z")),
        "started_at preserved"
    );
}

#[sqlx::test]
async fn sync_transient_failure_sets_backoff_and_retry_claims_attempt_two(pool: PgPool) {
    let agent_id = setup(&pool).await;
    let (job_id, task_id, run1) = claimed_scheduled(&pool, agent_id).await;
    repo(&pool)
        .mark_job_run_started(task_id, utc("2024-01-01T00:02:00Z"))
        .await
        .unwrap();
    set_task(
        &pool,
        task_id,
        "FAILED",
        Some(json!({"code": "provider_unavailable", "message": "down"})),
    )
    .await;

    repo(&pool)
        .sync_job_run_outcome(task_id, utc("2024-01-01T00:05:00Z"))
        .await
        .unwrap();
    let run = job_run(&pool, run1).await;
    assert_eq!(run.0, "failed");
    assert_eq!(run.3, Some(utc("2024-01-01T00:06:00Z")), "attempt 1: +60s");
    assert_eq!(run.6.unwrap()["code"], "provider_unavailable");

    // Not due yet.
    let early = repo(&pool)
        .claim_due_retries(utc("2024-01-01T00:05:30Z"), 10)
        .await
        .unwrap();
    assert!(early.is_empty());

    // Due: attempt 2 is created, task goes FAILED -> READY, the
    // attempt-1 row keeps its history with the due time consumed.
    let retries = repo(&pool)
        .claim_due_retries(utc("2024-01-01T00:06:00Z"), 10)
        .await
        .unwrap();
    assert_eq!(retries.len(), 1);
    assert_eq!(retries[0].job_id, job_id);
    assert_eq!(retries[0].task_id, task_id);
    assert_eq!(retries[0].previous_job_run_id, run1);
    assert_eq!(retries[0].attempt, 2);
    assert_eq!(retries[0].scheduled_for, utc("2024-01-01T00:01:00Z"));
    let run2_id = retries[0].job_run_id;

    let run1_after = job_run(&pool, run1).await;
    assert_eq!(run1_after.0, "failed");
    assert_eq!(run1_after.3, None, "due time consumed by the claim");
    assert_eq!(run1_after.5, Some(utc("2024-01-01T00:05:00Z")));

    let run2 = job_run(&pool, run2_id).await;
    assert_eq!(run2.0, "pending");
    assert_eq!(run2.1, 2);
    assert_eq!(run2.2, Some(task_id));

    let task: (String, Option<serde_json::Value>) =
        sqlx::query_as("SELECT status, error FROM tasks WHERE id = $1")
            .bind(task_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(task.0, "READY");
    assert_eq!(task.1, None);

    // Attempt 2 fails transiently: backoff doubles (attempt-1 exponent).
    set_task(
        &pool,
        task_id,
        "FAILED",
        Some(json!({"code": "gateway_timeout", "message": "slow"})),
    )
    .await;
    repo(&pool)
        .sync_job_run_outcome(task_id, utc("2024-01-01T00:10:00Z"))
        .await
        .unwrap();
    let run2 = job_run(&pool, run2_id).await;
    assert_eq!(run2.0, "failed");
    assert_eq!(
        run2.3,
        Some(utc("2024-01-01T00:12:00Z")),
        "attempt 2: +120s"
    );

    // Immediate re-claim creates nothing new.
    assert_eq!(count(&pool, "SELECT count(*) FROM job_runs").await, 2);
}

#[sqlx::test]
async fn sync_deterministic_failure_never_schedules_retry(pool: PgPool) {
    let agent_id = setup(&pool).await;
    for code in ["validation_failed", "agent_not_found"] {
        let (_job_id, task_id, run_id) = claimed_scheduled(&pool, agent_id).await;
        set_task(
            &pool,
            task_id,
            "FAILED",
            Some(json!({"code": code, "message": "nope"})),
        )
        .await;
        repo(&pool)
            .sync_job_run_outcome(task_id, utc("2024-01-01T00:05:00Z"))
            .await
            .unwrap();
        let run = job_run(&pool, run_id).await;
        assert_eq!(run.0, "failed");
        assert_eq!(run.3, None, "{code} is deterministic: no retry time");
    }
    let retries = repo(&pool)
        .claim_due_retries(utc("2024-01-01T01:00:00Z"), 10)
        .await
        .unwrap();
    assert!(retries.is_empty());
    assert_eq!(count(&pool, "SELECT count(*) FROM job_runs").await, 2);
}

#[sqlx::test]
async fn sync_exhausted_attempts_no_retry(pool: PgPool) {
    let agent_id = setup(&pool).await;
    let mut input = NewScheduledJob::new(agent_id, "Once", "* * * * *", "UTC", "One shot");
    input.retry_policy = Some(json!({"max_attempts": 1, "backoff_secs": 60}));
    let job_id = repo(&pool)
        .create(input, utc("2024-01-01T00:00:00Z"))
        .await
        .unwrap()
        .id;
    let claimed = repo(&pool)
        .claim_due_scheduled(utc("2024-01-01T00:01:00Z"), 10)
        .await
        .unwrap();
    let (task_id, run_id) = (claimed[0].task_id, claimed[0].job_run_id);
    set_task(
        &pool,
        task_id,
        "FAILED",
        Some(json!({"code": "provider_unavailable", "message": "down"})),
    )
    .await;
    repo(&pool)
        .sync_job_run_outcome(task_id, utc("2024-01-01T00:05:00Z"))
        .await
        .unwrap();
    let run = job_run(&pool, run_id).await;
    assert_eq!(run.0, "failed");
    assert_eq!(
        run.3, None,
        "max_attempts=1 exhausted: stays failed, no retry"
    );
    let _ = job_id;

    // Even if a due time is forced onto the exhausted row, retry
    // claiming refuses it and clears the due time.
    sqlx::query("UPDATE job_runs SET next_attempt_at = $2 WHERE id = $1")
        .bind(run_id)
        .bind(utc("2024-01-01T00:06:00Z"))
        .execute(&pool)
        .await
        .unwrap();
    let retries = repo(&pool)
        .claim_due_retries(utc("2024-01-01T00:06:00Z"), 10)
        .await
        .unwrap();
    assert!(retries.is_empty());
    assert_eq!(job_run(&pool, run_id).await.3, None);
}

#[sqlx::test]
async fn claim_due_retries_clears_deterministic_due_rows_without_attempt(pool: PgPool) {
    let agent_id = setup(&pool).await;
    let (_job_id, task_id, run_id) = claimed_scheduled(&pool, agent_id).await;
    set_task(
        &pool,
        task_id,
        "FAILED",
        Some(json!({"code": "budget_exceeded", "message": "too much"})),
    )
    .await;
    sqlx::query(
        "UPDATE job_runs SET status = 'failed', error = $2, next_attempt_at = $3 WHERE id = $1",
    )
    .bind(run_id)
    .bind(json!({"code": "budget_exceeded", "message": "too much"}))
    .bind(utc("2024-01-01T00:06:00Z"))
    .execute(&pool)
    .await
    .unwrap();

    let retries = repo(&pool)
        .claim_due_retries(utc("2024-01-01T00:06:00Z"), 10)
        .await
        .unwrap();
    assert!(
        retries.is_empty(),
        "deterministic failures are never retried"
    );
    assert_eq!(
        job_run(&pool, run_id).await.3,
        None,
        "poison due time cleared"
    );
    let task_status: String = sqlx::query_scalar("SELECT status FROM tasks WHERE id = $1")
        .bind(task_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(task_status, "FAILED");
}

#[sqlx::test]
async fn claim_due_retries_concurrent_workers_disjoint_no_duplicates(pool: PgPool) {
    let agent_id = setup(&pool).await;
    let mut scenarios = Vec::new();
    for _ in 0..2 {
        let (job_id, task_id, run_id) = claimed_scheduled(&pool, agent_id).await;
        set_task(
            &pool,
            task_id,
            "FAILED",
            Some(json!({"code": "worker_restarted", "message": "restart"})),
        )
        .await;
        sqlx::query(
            "UPDATE job_runs SET status = 'failed', error = $2, next_attempt_at = $3 WHERE id = $1",
        )
        .bind(run_id)
        .bind(json!({"code": "worker_restarted", "message": "restart"}))
        .bind(utc("2024-01-01T00:06:00Z"))
        .execute(&pool)
        .await
        .unwrap();
        scenarios.push(job_id);
    }

    let repo_a = repo(&pool);
    let repo_b = repo(&pool);
    let (first, second) = tokio::join!(
        repo_a.claim_due_retries(utc("2024-01-01T00:06:00Z"), 10),
        repo_b.claim_due_retries(utc("2024-01-01T00:06:00Z"), 10),
    );
    let mut job_ids: Vec<Uuid> = first
        .unwrap()
        .iter()
        .chain(second.unwrap().iter())
        .map(|c| c.job_id)
        .collect();
    job_ids.sort();
    scenarios.sort();
    assert_eq!(job_ids, scenarios, "retry workers claim disjoint runs");
    assert_eq!(count(&pool, "SELECT count(*) FROM job_runs").await, 4);
    assert_eq!(
        count(&pool, "SELECT count(*) FROM job_runs WHERE attempt = 2").await,
        2
    );

    // Claiming again creates nothing.
    let again = repo(&pool)
        .claim_due_retries(utc("2024-01-01T00:07:00Z"), 10)
        .await
        .unwrap();
    assert!(again.is_empty());
}

#[sqlx::test]
async fn sync_cancelled_and_expired_map_to_cancelled_and_skipped(pool: PgPool) {
    let agent_id = setup(&pool).await;

    let (_j, task_id, run_id) = claimed_scheduled(&pool, agent_id).await;
    set_task(&pool, task_id, "CANCELLED", None).await;
    repo(&pool)
        .sync_job_run_outcome(task_id, utc("2024-01-01T00:05:00Z"))
        .await
        .unwrap();
    let run = job_run(&pool, run_id).await;
    assert_eq!(run.0, "cancelled");
    assert_eq!(run.3, None);
    assert_eq!(run.5, Some(utc("2024-01-01T00:05:00Z")));

    let (_j, task_id, run_id) = claimed_scheduled(&pool, agent_id).await;
    set_task(&pool, task_id, "EXPIRED", None).await;
    repo(&pool)
        .sync_job_run_outcome(task_id, utc("2024-01-01T00:05:00Z"))
        .await
        .unwrap();
    let run = job_run(&pool, run_id).await;
    assert_eq!(run.0, "skipped");
    assert_eq!(run.3, None);
}

#[sqlx::test]
async fn sync_terminal_job_runs_sweeps_recovered_worker_restarted(pool: PgPool) {
    let agent_id = setup(&pool).await;
    let (_job_id, task_id, run_id) = claimed_scheduled(&pool, agent_id).await;
    repo(&pool)
        .mark_job_run_started(task_id, utc("2024-01-01T00:02:00Z"))
        .await
        .unwrap();
    // Simulate worker-restart recovery marking the stale task failed.
    set_task(
        &pool,
        task_id,
        "FAILED",
        Some(json!({"code": "worker_restarted", "message": "stale"})),
    )
    .await;

    let swept = repo(&pool)
        .sync_terminal_job_runs(utc("2024-01-01T00:05:00Z"), 10)
        .await
        .unwrap();
    assert_eq!(swept, 1);
    let run = job_run(&pool, run_id).await;
    assert_eq!(run.0, "failed");
    assert_eq!(run.6.unwrap()["code"], "worker_restarted");
    assert_eq!(
        run.3,
        Some(utc("2024-01-01T00:06:00Z")),
        "transient: retry scheduled"
    );

    let swept_again = repo(&pool)
        .sync_terminal_job_runs(utc("2024-01-01T00:05:00Z"), 10)
        .await
        .unwrap();
    assert_eq!(swept_again, 0);
}

#[sqlx::test]
async fn retry_claim_preserves_execution_and_tool_call_history(pool: PgPool) {
    let agent_id = setup(&pool).await;
    let (_job_id, task_id, run_id) = claimed_scheduled(&pool, agent_id).await;

    // Attempt-1 history that must survive the retry untouched.
    let execution_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO executions (id, task_id, attempt, status, ended_at, error) \
         VALUES ($1, $2, 1, 'FAILED', now(), $3)",
    )
    .bind(execution_id)
    .bind(task_id)
    .bind(json!({"code": "provider_unavailable", "message": "down"}))
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO tool_calls (id, execution_id, tool_key, args, result, status, risk, ended_at) \
         VALUES ($1, $2, 'artifact.create', '{}'::jsonb, '{}'::jsonb, 'succeeded', 'low', now())",
    )
    .bind(Uuid::now_v7())
    .bind(execution_id)
    .execute(&pool)
    .await
    .unwrap();

    set_task(
        &pool,
        task_id,
        "FAILED",
        Some(json!({"code": "provider_unavailable", "message": "down"})),
    )
    .await;
    sqlx::query(
        "UPDATE job_runs SET status = 'failed', error = $2, next_attempt_at = $3 WHERE id = $1",
    )
    .bind(run_id)
    .bind(json!({"code": "provider_unavailable", "message": "down"}))
    .bind(utc("2024-01-01T00:06:00Z"))
    .execute(&pool)
    .await
    .unwrap();

    let retries = repo(&pool)
        .claim_due_retries(utc("2024-01-01T00:06:00Z"), 10)
        .await
        .unwrap();
    assert_eq!(retries.len(), 1);
    assert_eq!(count(&pool, "SELECT count(*) FROM executions").await, 1);
    assert_eq!(count(&pool, "SELECT count(*) FROM tool_calls").await, 1);

    // Exactly one retry status_changed event for the task.
    let retry_events: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM events WHERE aggregate_type = 'task' AND aggregate_id = $1 \
         AND type = 'task.status_changed' AND payload->'detail'->>'retry' = 'true'",
    )
    .bind(task_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(retry_events, 1);
}
