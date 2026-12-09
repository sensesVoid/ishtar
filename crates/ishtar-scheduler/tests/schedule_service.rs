//! AUT-01 persistence tests on real Postgres (isolated scratch DB per test
//! via sqlx::test): migration 0012 schema, next_run computation, windows,
//! disable/enable, manual-run invariance, update recompute, `schedule.*`
//! events (atomic, scrubbed, exactly-once), and rollback on failure.

use chrono::{DateTime, Utc};
use ishtar_events::EventBus;
use ishtar_scheduler::{
    NewScheduledJob, PgScheduleRepository, SchedulePatch, ScheduleServiceError,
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

fn repo(pool: &PgPool) -> PgScheduleRepository {
    PgScheduleRepository::new(pool.clone(), EventBus::new())
}

fn new_job(agent_id: Uuid) -> NewScheduledJob {
    let mut job = NewScheduledJob::new(agent_id, "Nightly", "30 2 * * *", "UTC", "Do the thing");
    job.success_criteria = json!({"done": true});
    job.budget = json!({"max": 10});
    job
}

async fn events(pool: &PgPool, job_id: Uuid) -> Vec<(String, Value)> {
    sqlx::query_as::<_, (String, Value)>(
        "SELECT type, payload FROM events \
         WHERE aggregate_type = 'schedule' AND aggregate_id = $1 ORDER BY seq ASC",
    )
    .bind(job_id)
    .fetch_all(pool)
    .await
    .unwrap()
}

async fn event_types(pool: &PgPool, job_id: Uuid) -> Vec<String> {
    events(pool, job_id)
        .await
        .into_iter()
        .map(|(t, _)| t)
        .collect()
}

fn contains_token_key(value: &Value) -> bool {
    match value {
        Value::Object(map) => {
            map.keys().any(|k| k == "_execution_token") || map.values().any(contains_token_key)
        }
        Value::Array(items) => items.iter().any(contains_token_key),
        _ => false,
    }
}

// ---------- create ----------

#[sqlx::test]
async fn create_computes_next_run_defaults_and_created_event(pool: PgPool) {
    let agent_id = setup(&pool).await;
    let repo = repo(&pool);
    let now = utc("2024-01-01T00:00:00Z");

    let job = repo.create(new_job(agent_id), now).await.unwrap();
    assert_eq!(job.next_run_at, Some(utc("2024-01-01T02:30:00Z")));
    assert_eq!(job.last_run_at, None);
    assert!(job.enabled);
    assert_eq!(job.misfire_policy, "skip");
    assert_eq!(
        job.retry_policy,
        json!({"max_attempts": 3, "backoff_secs": 60})
    );
    assert_eq!(job.timezone, "UTC");

    assert_eq!(
        event_types(&pool, job.id).await,
        vec!["schedule.created", "config.versioned"]
    );
}

#[sqlx::test]
async fn create_scrubs_execution_token_from_stored_json_and_event(pool: PgPool) {
    let agent_id = setup(&pool).await;
    let repo = repo(&pool);
    let mut input = new_job(agent_id);
    input.budget = json!({"outer": {"_execution_token": "secret", "keep": 1}});
    input.success_criteria = json!({"_execution_token": "secret2", "done": true});

    let job = repo
        .create(input, utc("2024-01-01T00:00:00Z"))
        .await
        .unwrap();
    assert!(!contains_token_key(&job.budget));
    assert!(!contains_token_key(&job.success_criteria));
    assert_eq!(job.budget["outer"]["keep"], 1);

    let evts = events(&pool, job.id).await;
    assert_eq!(evts.len(), 2, "schedule.created + config.versioned");
    assert_eq!(evts[0].0, "schedule.created");
    assert_eq!(evts[1].0, "config.versioned");
    assert!(
        !contains_token_key(&evts[0].1),
        "event payload scrubbed: {}",
        evts[0].1
    );
}

#[sqlx::test]
async fn create_rejects_invalid_cron_and_timezone_with_no_rows_or_events(pool: PgPool) {
    let agent_id = setup(&pool).await;
    let repo = repo(&pool);
    let now = utc("2024-01-01T00:00:00Z");

    let mut bad_cron = new_job(agent_id);
    bad_cron.cron = "not a cron".to_owned();
    let err = repo.create(bad_cron, now).await.unwrap_err();
    assert!(matches!(
        err,
        ScheduleServiceError::Validation { ref field, .. } if field == "cron"
    ));

    let mut bad_tz = new_job(agent_id);
    bad_tz.timezone = "Mars/Olympus_Mons".to_owned();
    let err = repo.create(bad_tz, now).await.unwrap_err();
    assert!(matches!(
        err,
        ScheduleServiceError::Validation { ref field, .. } if field == "timezone"
    ));

    let jobs: i64 = sqlx::query_scalar("SELECT count(*) FROM scheduled_jobs")
        .fetch_one(&pool)
        .await
        .unwrap();
    let evts: i64 =
        sqlx::query_scalar("SELECT count(*) FROM events WHERE aggregate_type = 'schedule'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!((jobs, evts), (0, 0));
}

#[sqlx::test]
async fn create_rolls_back_without_event_when_agent_missing(pool: PgPool) {
    setup(&pool).await;
    let repo = repo(&pool);
    let err = repo
        .create(new_job(Uuid::now_v7()), utc("2024-01-01T00:00:00Z"))
        .await
        .unwrap_err();
    // AUT-05: an unknown agent is now a field validation error
    // (422 at the API) rather than an opaque FK database error; the
    // atomicity assertions below are unchanged.
    assert!(matches!(
        err,
        ScheduleServiceError::Validation { ref field, .. } if field == "agent_id"
    ));

    let jobs: i64 = sqlx::query_scalar("SELECT count(*) FROM scheduled_jobs")
        .fetch_one(&pool)
        .await
        .unwrap();
    let evts: i64 =
        sqlx::query_scalar("SELECT count(*) FROM events WHERE aggregate_type = 'schedule'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        (jobs, evts),
        (0, 0),
        "persistence + event atomic: both or neither"
    );
}

#[sqlx::test]
async fn create_disabled_has_no_next_run(pool: PgPool) {
    let agent_id = setup(&pool).await;
    let repo = repo(&pool);
    let mut input = new_job(agent_id);
    input.enabled = false;
    let job = repo
        .create(input, utc("2024-01-01T00:00:00Z"))
        .await
        .unwrap();
    assert!(!job.enabled);
    assert_eq!(job.next_run_at, None);
    assert_eq!(
        event_types(&pool, job.id).await,
        vec!["schedule.created", "config.versioned"]
    );
}

#[sqlx::test]
async fn create_with_future_starts_at_uses_first_occurrence_in_window(pool: PgPool) {
    let agent_id = setup(&pool).await;
    let repo = repo(&pool);
    let mut input = new_job(agent_id);
    input.starts_at = Some(utc("2024-01-10T00:00:00Z"));
    let job = repo
        .create(input, utc("2024-01-01T00:00:00Z"))
        .await
        .unwrap();
    assert_eq!(job.next_run_at, Some(utc("2024-01-10T02:30:00Z")));
}

#[sqlx::test]
async fn create_starts_at_inclusion_occurrence_exactly_at_starts_at(pool: PgPool) {
    let agent_id = setup(&pool).await;
    let repo = repo(&pool);
    let mut input = new_job(agent_id);
    input.starts_at = Some(utc("2024-01-10T02:30:00Z"));
    let job = repo
        .create(input, utc("2024-01-01T00:00:00Z"))
        .await
        .unwrap();
    assert_eq!(
        job.next_run_at,
        Some(utc("2024-01-10T02:30:00Z")),
        "occurrence exactly at starts_at is inside the window"
    );
}

#[sqlx::test]
async fn create_with_ends_at_before_next_occurrence_has_no_next_run(pool: PgPool) {
    let agent_id = setup(&pool).await;
    let repo = repo(&pool);
    let mut input = new_job(agent_id);
    input.cron = "0 0 1 * *".to_owned(); // monthly on the 1st
    input.ends_at = Some(utc("2024-01-20T00:00:00Z"));
    let job = repo
        .create(input, utc("2024-01-15T00:00:00Z"))
        .await
        .unwrap();
    assert!(job.enabled, "not expired yet");
    assert_eq!(job.next_run_at, None, "no occurrence before ends_at");
    assert_eq!(
        event_types(&pool, job.id).await,
        vec!["schedule.created", "config.versioned"]
    );
}

#[sqlx::test]
async fn create_with_ends_at_in_past_disables_and_completes(pool: PgPool) {
    let agent_id = setup(&pool).await;
    let repo = repo(&pool);
    let mut input = new_job(agent_id);
    input.ends_at = Some(utc("2023-12-31T00:00:00Z"));
    let job = repo
        .create(input, utc("2024-01-01T00:00:00Z"))
        .await
        .unwrap();
    assert!(!job.enabled);
    assert_eq!(job.next_run_at, None);
    assert_eq!(
        event_types(&pool, job.id).await,
        vec!["schedule.created", "schedule.completed", "config.versioned"]
    );
}

// ---------- update / disable / enable ----------

#[sqlx::test]
async fn update_new_cron_recomputes_next_run_and_emits_updated(pool: PgPool) {
    let agent_id = setup(&pool).await;
    let repo = repo(&pool);
    let job = repo
        .create(new_job(agent_id), utc("2024-01-01T00:00:00Z"))
        .await
        .unwrap();

    let patch = SchedulePatch {
        cron: Some("0 5 * * *".to_owned()),
        ..SchedulePatch::default()
    };
    let updated = repo
        .update(job.id, patch, utc("2024-01-01T03:00:00Z"))
        .await
        .unwrap();
    assert_eq!(updated.cron, "0 5 * * *");
    assert_eq!(updated.next_run_at, Some(utc("2024-01-01T05:00:00Z")));
    assert_eq!(
        event_types(&pool, job.id).await,
        vec![
            "schedule.created",
            "config.versioned",
            "schedule.updated",
            "config.versioned"
        ]
    );
}

#[sqlx::test]
async fn update_invalid_change_rejected_without_mutation_or_event(pool: PgPool) {
    let agent_id = setup(&pool).await;
    let repo = repo(&pool);
    let job = repo
        .create(new_job(agent_id), utc("2024-01-01T00:00:00Z"))
        .await
        .unwrap();
    let before = event_types(&pool, job.id).await;

    let patch = SchedulePatch {
        timezone: Some("Bogus/Zone".to_owned()),
        ..SchedulePatch::default()
    };
    let err = repo
        .update(job.id, patch, utc("2024-01-01T01:00:00Z"))
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        ScheduleServiceError::Validation { ref field, .. } if field == "timezone"
    ));

    let after = repo.get(job.id).await.unwrap().unwrap();
    assert_eq!(after.timezone, "UTC");
    assert_eq!(after.next_run_at, job.next_run_at);
    assert_eq!(event_types(&pool, job.id).await, before);
}

#[sqlx::test]
async fn update_rejects_ends_not_after_starts(pool: PgPool) {
    let agent_id = setup(&pool).await;
    let repo = repo(&pool);
    let job = repo
        .create(new_job(agent_id), utc("2024-01-01T00:00:00Z"))
        .await
        .unwrap();

    let patch = SchedulePatch {
        starts_at: Some(Some(utc("2024-02-01T00:00:00Z"))),
        ends_at: Some(Some(utc("2024-01-15T00:00:00Z"))),
        ..SchedulePatch::default()
    };
    let err = repo
        .update(job.id, patch, utc("2024-01-01T01:00:00Z"))
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        ScheduleServiceError::Validation { ref field, .. } if field == "ends_at"
    ));
    assert_eq!(
        event_types(&pool, job.id).await,
        vec!["schedule.created", "config.versioned"]
    );
}

#[sqlx::test]
async fn disable_clears_next_run_and_emits_disabled_exactly_once(pool: PgPool) {
    let agent_id = setup(&pool).await;
    let repo = repo(&pool);
    let job = repo
        .create(new_job(agent_id), utc("2024-01-01T00:00:00Z"))
        .await
        .unwrap();

    let disabled = repo
        .disable(job.id, utc("2024-01-01T01:00:00Z"))
        .await
        .unwrap();
    assert!(!disabled.enabled);
    assert_eq!(disabled.next_run_at, None);

    // Re-disable: idempotent, no second event.
    let again = repo
        .disable(job.id, utc("2024-01-01T02:00:00Z"))
        .await
        .unwrap();
    assert!(!again.enabled);
    assert_eq!(
        event_types(&pool, job.id).await,
        vec![
            "schedule.created",
            "config.versioned",
            "schedule.disabled",
            "config.versioned"
        ]
    );
}

#[sqlx::test]
async fn enable_recomputes_from_now_and_emits_enabled_exactly_once(pool: PgPool) {
    let agent_id = setup(&pool).await;
    let repo = repo(&pool);
    let job = repo
        .create(new_job(agent_id), utc("2024-01-01T00:00:00Z"))
        .await
        .unwrap();
    repo.disable(job.id, utc("2024-01-01T01:00:00Z"))
        .await
        .unwrap();

    let enabled = repo
        .enable(job.id, utc("2024-01-01T04:00:00Z"))
        .await
        .unwrap();
    assert!(enabled.enabled);
    assert_eq!(enabled.next_run_at, Some(utc("2024-01-02T02:30:00Z")));

    // Re-enable: idempotent, no second event, next unchanged.
    let again = repo
        .enable(job.id, utc("2024-01-01T05:00:00Z"))
        .await
        .unwrap();
    assert_eq!(again.next_run_at, enabled.next_run_at);
    assert_eq!(
        event_types(&pool, job.id).await,
        vec![
            "schedule.created",
            "config.versioned",
            "schedule.disabled",
            "config.versioned",
            "schedule.enabled",
            "config.versioned"
        ]
    );
}

#[sqlx::test]
async fn enable_with_ends_at_in_past_stays_disabled_without_duplicate_completed(pool: PgPool) {
    let agent_id = setup(&pool).await;
    let repo = repo(&pool);
    let mut input = new_job(agent_id);
    input.ends_at = Some(utc("2024-01-10T00:00:00Z"));
    let job = repo
        .create(input, utc("2024-01-01T00:00:00Z"))
        .await
        .unwrap();
    repo.disable(job.id, utc("2024-01-02T00:00:00Z"))
        .await
        .unwrap();

    // now is past ends_at: enable must not resurrect the job.
    let after = repo
        .enable(job.id, utc("2024-01-15T00:00:00Z"))
        .await
        .unwrap();
    assert!(!after.enabled);
    assert_eq!(after.next_run_at, None);
    assert_eq!(
        event_types(&pool, job.id).await,
        vec![
            "schedule.created",
            "config.versioned",
            "schedule.disabled",
            "config.versioned"
        ],
        "job was already disabled; no spurious completed/enabled event"
    );
}

#[sqlx::test]
async fn update_moving_ends_at_into_past_completes_exactly_once(pool: PgPool) {
    let agent_id = setup(&pool).await;
    let repo = repo(&pool);
    let job = repo
        .create(new_job(agent_id), utc("2024-01-01T00:00:00Z"))
        .await
        .unwrap();

    let patch = SchedulePatch {
        ends_at: Some(Some(utc("2024-01-01T00:30:00Z"))),
        ..SchedulePatch::default()
    };
    let updated = repo
        .update(job.id, patch, utc("2024-01-01T01:00:00Z")) // now > ends_at
        .await
        .unwrap();
    assert!(!updated.enabled);
    assert_eq!(updated.next_run_at, None);
    assert_eq!(
        event_types(&pool, job.id).await,
        vec![
            "schedule.created",
            "config.versioned",
            "schedule.updated",
            "schedule.completed",
            "config.versioned"
        ]
    );

    // A further update while completed does not re-emit completed.
    repo.update(
        job.id,
        SchedulePatch::default(),
        utc("2024-01-01T02:00:00Z"),
    )
    .await
    .unwrap();
    assert_eq!(
        event_types(&pool, job.id).await,
        vec![
            "schedule.created",
            "config.versioned",
            "schedule.updated",
            "schedule.completed",
            "config.versioned",
            "schedule.updated",
            "config.versioned"
        ]
    );
}

// ---------- manual run / advance after fire ----------

#[sqlx::test]
async fn manual_run_does_not_change_next_run_at(pool: PgPool) {
    let agent_id = setup(&pool).await;
    let repo = repo(&pool);
    let job = repo
        .create(new_job(agent_id), utc("2024-01-01T00:00:00Z"))
        .await
        .unwrap();

    let after = repo
        .record_manual_run(job.id, utc("2024-01-01T01:15:00Z"))
        .await
        .unwrap();
    assert_eq!(
        after.next_run_at, job.next_run_at,
        "manual run leaves next_run_at"
    );
    assert_eq!(after.last_run_at, Some(utc("2024-01-01T01:15:00Z")));
}

#[sqlx::test]
async fn advance_after_fire_advances_next_and_sets_last_run(pool: PgPool) {
    let agent_id = setup(&pool).await;
    let repo = repo(&pool);
    let job = repo
        .create(new_job(agent_id), utc("2024-01-01T00:00:00Z"))
        .await
        .unwrap();

    let fired = utc("2024-01-01T02:30:00Z");
    let after = repo.advance_after_fire(job.id, fired, fired).await.unwrap();
    assert_eq!(after.last_run_at, Some(fired));
    assert_eq!(after.next_run_at, Some(utc("2024-01-02T02:30:00Z")));
    assert!(after.enabled);
    // No lifecycle event for a plain fire (AUT-02 owns run execution).
    assert_eq!(
        event_types(&pool, job.id).await,
        vec!["schedule.created", "config.versioned"]
    );
}

#[sqlx::test]
async fn advance_after_fire_past_ends_at_completes_job(pool: PgPool) {
    let agent_id = setup(&pool).await;
    let repo = repo(&pool);
    let mut input = new_job(agent_id);
    input.ends_at = Some(utc("2024-01-02T00:00:00Z"));
    let job = repo
        .create(input, utc("2024-01-01T00:00:00Z"))
        .await
        .unwrap();

    let fired = utc("2024-01-01T02:30:00Z");
    let after = repo
        .advance_after_fire(job.id, fired, utc("2024-01-03T00:00:00Z"))
        .await
        .unwrap();
    assert!(!after.enabled);
    assert_eq!(after.next_run_at, None);
    assert_eq!(
        event_types(&pool, job.id).await,
        vec!["schedule.created", "config.versioned", "schedule.completed"]
    );
}

// ---------- misfire / retry persistence + job_runs schema ----------

#[sqlx::test]
async fn misfire_and_retry_policy_persisted(pool: PgPool) {
    let agent_id = setup(&pool).await;
    let repo = repo(&pool);
    let mut input = new_job(agent_id);
    input.misfire_policy = Some("catch_up".to_owned());
    input.retry_policy = Some(json!({"max_attempts": 5, "backoff_secs": 30}));
    let job = repo
        .create(input, utc("2024-01-01T00:00:00Z"))
        .await
        .unwrap();
    assert_eq!(job.misfire_policy, "catch_up");
    assert_eq!(
        job.retry_policy,
        json!({"max_attempts": 5, "backoff_secs": 30})
    );

    // Invalid misfire policy rejected at write time.
    let mut bad = new_job(agent_id);
    bad.misfire_policy = Some("explode".to_owned());
    let err = repo
        .create(bad, utc("2024-01-01T00:00:00Z"))
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        ScheduleServiceError::Validation { ref field, .. } if field == "misfire_policy"
    ));
}

#[sqlx::test]
async fn job_runs_schema_constraints(pool: PgPool) {
    let agent_id = setup(&pool).await;
    let repo = repo(&pool);
    let job = repo
        .create(new_job(agent_id), utc("2024-01-01T00:00:00Z"))
        .await
        .unwrap();
    let scheduled_for = utc("2024-01-01T02:30:00Z");
    let run_id = Uuid::now_v7();

    sqlx::query(
        "INSERT INTO job_runs (id, job_id, scheduled_for, status, attempt) \
         VALUES ($1, $2, $3, 'pending', 1)",
    )
    .bind(run_id)
    .bind(job.id)
    .bind(scheduled_for)
    .execute(&pool)
    .await
    .unwrap();

    // UNIQUE(job_id, scheduled_for, attempt)
    let dup = sqlx::query(
        "INSERT INTO job_runs (id, job_id, scheduled_for, status, attempt) \
         VALUES ($1, $2, $3, 'pending', 1)",
    )
    .bind(Uuid::now_v7())
    .bind(job.id)
    .bind(scheduled_for)
    .execute(&pool)
    .await;
    assert!(
        dup.is_err(),
        "duplicate (job_id, scheduled_for, attempt) rejected"
    );

    // attempt >= 1
    let bad_attempt = sqlx::query(
        "INSERT INTO job_runs (id, job_id, scheduled_for, status, attempt) \
         VALUES ($1, $2, $3, 'pending', 0)",
    )
    .bind(Uuid::now_v7())
    .bind(job.id)
    .bind(scheduled_for + chrono::Duration::hours(1))
    .execute(&pool)
    .await;
    assert!(bad_attempt.is_err(), "attempt 0 rejected");

    // status check
    let bad_status = sqlx::query(
        "INSERT INTO job_runs (id, job_id, scheduled_for, status, attempt) \
         VALUES ($1, $2, $3, 'weird', 1)",
    )
    .bind(Uuid::now_v7())
    .bind(job.id)
    .bind(scheduled_for + chrono::Duration::hours(2))
    .execute(&pool)
    .await;
    assert!(bad_status.is_err(), "invalid status rejected");

    // attempt 2 for same scheduled_for is allowed (retry)
    sqlx::query(
        "INSERT INTO job_runs (id, job_id, scheduled_for, status, attempt, next_attempt_at) \
         VALUES ($1, $2, $3, 'failed', 2, $4)",
    )
    .bind(Uuid::now_v7())
    .bind(job.id)
    .bind(scheduled_for)
    .bind(scheduled_for + chrono::Duration::minutes(1))
    .execute(&pool)
    .await
    .unwrap();
}

#[sqlx::test]
async fn scheduled_jobs_schema_constraints(pool: PgPool) {
    let agent_id = setup(&pool).await;
    let base = "INSERT INTO scheduled_jobs \
        (id, name, cron, timezone, agent_id, objective) VALUES ";

    // name too long (>120)
    let err = sqlx::query(&format!("{base}($1, $2, '* * * * *', 'UTC', $3, 'obj')"))
        .bind(Uuid::now_v7())
        .bind("x".repeat(121))
        .bind(agent_id)
        .execute(&pool)
        .await;
    assert!(err.is_err(), "name >120 rejected");

    // empty objective
    let err = sqlx::query(&format!("{base}($1, 'n', '* * * * *', 'UTC', $2, '')"))
        .bind(Uuid::now_v7())
        .bind(agent_id)
        .execute(&pool)
        .await;
    assert!(err.is_err(), "empty objective rejected");

    // invalid misfire policy
    let err = sqlx::query(
        "INSERT INTO scheduled_jobs (id, name, cron, timezone, agent_id, objective, misfire_policy) \
         VALUES ($1, 'n', '* * * * *', 'UTC', $2, 'obj', 'explode')",
    )
    .bind(Uuid::now_v7())
    .bind(agent_id)
    .execute(&pool)
    .await;
    assert!(err.is_err(), "invalid misfire_policy rejected");

    // ends_at must be after starts_at
    let err = sqlx::query(
        "INSERT INTO scheduled_jobs (id, name, cron, timezone, starts_at, ends_at, agent_id, objective) \
         VALUES ($1, 'n', '* * * * *', 'UTC', $3, $4, $2, 'obj')",
    )
    .bind(Uuid::now_v7())
    .bind(agent_id)
    .bind(utc("2024-02-01T00:00:00Z"))
    .bind(utc("2024-01-01T00:00:00Z"))
    .execute(&pool)
    .await;
    assert!(err.is_err(), "ends_at <= starts_at rejected");

    // agent FK is RESTRICT: deleting a referenced agent fails
    let repo = repo(&pool);
    let job = repo
        .create(new_job(agent_id), utc("2024-01-01T00:00:00Z"))
        .await
        .unwrap();
    let del = sqlx::query("DELETE FROM agents WHERE id = $1")
        .bind(agent_id)
        .execute(&pool)
        .await;
    assert!(
        del.is_err(),
        "agent delete restricted while job references it"
    );
    assert!(repo.get(job.id).await.unwrap().is_some());
}

#[sqlx::test]
async fn unknown_job_is_not_found(pool: PgPool) {
    setup(&pool).await;
    let repo = repo(&pool);
    let err = repo
        .disable(Uuid::now_v7(), utc("2024-01-01T00:00:00Z"))
        .await
        .unwrap_err();
    assert!(matches!(err, ScheduleServiceError::NotFound(_)));
}
