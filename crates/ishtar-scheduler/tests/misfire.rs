//! AUT-06 misfire tests: pure policy planning (1/3/20 missed), the
//! missed-occurrence enumeration against cron/timezone/window, and
//! real-Postgres claiming (atomic backlog handling, window ends,
//! two-worker safety, commit replay, pre-commit rollback).

use chrono::{DateTime, Utc};
use ishtar_events::EventBus;
use ishtar_scheduler::{
    CronSchedule, MisfirePolicy, NewScheduledJob, PgScheduleRepository, is_misfired,
    max_catch_up_from, missed_occurrences, plan_misfire, scheduled_task_idempotency_key,
};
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

/// Every-minute job created at 00:00:00, so `next_run_at = 00:01:00`.
async fn minute_job(pool: &PgPool, agent_id: Uuid, policy: &str) -> Uuid {
    let mut input = NewScheduledJob::new(agent_id, "Tick", "* * * * *", "UTC", "Do the thing");
    input.misfire_policy = Some(policy.to_owned());
    repo(pool)
        .create(input, utc("2024-01-01T00:00:00Z"))
        .await
        .unwrap()
        .id
}

async fn count(pool: &PgPool, sql: &str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
}

async fn runs(pool: &PgPool, job_id: Uuid) -> Vec<(DateTime<Utc>, String, Option<Uuid>, i32)> {
    sqlx::query_as(
        "SELECT scheduled_for, status, task_id, attempt FROM job_runs \
         WHERE job_id = $1 ORDER BY scheduled_for ASC, attempt ASC",
    )
    .bind(job_id)
    .fetch_all(pool)
    .await
    .unwrap()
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

fn occs(n: i64) -> Vec<DateTime<Utc>> {
    (1..=n)
        .map(|m| utc("2024-01-01T00:00:00Z") + chrono::Duration::minutes(m))
        .collect()
}

// ---------- pure planning ----------

#[test]
fn plan_skip_1_3_20_missed_all_skipped_no_runs() {
    for n in [1_i64, 3, 20] {
        let missed = occs(n);
        let plan = plan_misfire(MisfirePolicy::Skip, &missed, 10);
        assert!(plan.run.is_empty(), "skip runs nothing ({n} missed)");
        assert_eq!(plan.skipped, missed, "every missed occurrence preserved");
    }
}

#[test]
fn plan_run_once_1_3_20_most_recent_runs_rest_skipped() {
    for n in [1_i64, 3, 20] {
        let missed = occs(n);
        let plan = plan_misfire(MisfirePolicy::RunOnce, &missed, 10);
        assert_eq!(plan.run, vec![*missed.last().unwrap()], "{n} missed");
        assert_eq!(plan.skipped, missed[..missed.len() - 1].to_vec());
    }
}

#[test]
fn plan_catch_up_1_3_20_oldest_first_capped_at_max() {
    let one = plan_misfire(MisfirePolicy::CatchUp, &occs(1), 10);
    assert_eq!(one.run.len(), 1);
    assert!(one.skipped.is_empty());

    let three = plan_misfire(MisfirePolicy::CatchUp, &occs(3), 10);
    assert_eq!(three.run, occs(3));
    assert!(three.skipped.is_empty());

    let twenty = plan_misfire(MisfirePolicy::CatchUp, &occs(20), 10);
    assert_eq!(twenty.run, occs(20)[..10].to_vec(), "oldest 10 run");
    assert_eq!(twenty.skipped, occs(20)[10..].to_vec(), "rest skipped");

    let capped = plan_misfire(MisfirePolicy::CatchUp, &occs(20), 3);
    assert_eq!(capped.run, occs(20)[..3].to_vec());
    assert_eq!(capped.skipped.len(), 17);

    let zero = plan_misfire(MisfirePolicy::CatchUp, &occs(3), 0);
    assert!(zero.run.is_empty());
    assert_eq!(zero.skipped, occs(3));
}

#[test]
fn plan_empty_and_unsorted_input() {
    for policy in [
        MisfirePolicy::Skip,
        MisfirePolicy::RunOnce,
        MisfirePolicy::CatchUp,
    ] {
        let plan = plan_misfire(policy, &[], 10);
        assert!(plan.run.is_empty() && plan.skipped.is_empty());
    }
    let mut missed = occs(3);
    missed.reverse();
    missed.push(missed[0]);
    let plan = plan_misfire(MisfirePolicy::CatchUp, &missed, 10);
    assert_eq!(plan.run, occs(3), "sorted and deduped defensively");
}

#[test]
fn max_catch_up_from_defaults_and_sanitizes() {
    assert_eq!(max_catch_up_from(None), 10);
    assert_eq!(max_catch_up_from(Some("3")), 3);
    assert_eq!(max_catch_up_from(Some(" 7 ")), 7);
    assert_eq!(max_catch_up_from(Some("25")), 25);
    for bad in ["", "0", "-1", "abc", "1.5"] {
        assert_eq!(max_catch_up_from(Some(bad)), 10, "{bad:?} falls back");
    }
}

#[test]
fn misfire_grace_boundary() {
    let t = utc("2024-01-01T00:01:00Z");
    assert!(!is_misfired(t, t));
    assert!(
        !is_misfired(t, utc("2024-01-01T00:01:30Z")),
        "30s late: on-time"
    );
    assert!(
        !is_misfired(t, utc("2024-01-01T00:02:00Z")),
        "exactly grace: on-time"
    );
    assert!(
        is_misfired(t, utc("2024-01-01T00:02:01Z")),
        "past grace: misfired"
    );
    assert!(!is_misfired(t, t - chrono::Duration::minutes(5)));
}

#[test]
fn missed_occurrences_respect_now_and_window() {
    let schedule = CronSchedule::parse("* * * * *", "UTC").unwrap();
    let first = utc("2024-01-01T00:01:00Z");
    let now = utc("2024-01-01T00:03:30Z");
    assert_eq!(
        missed_occurrences(&schedule, first, now, None, None),
        occs(3)
    );
    // Exact occurrence at `now` is due (inclusive).
    assert_eq!(
        missed_occurrences(&schedule, first, utc("2024-01-01T00:03:00Z"), None, None),
        occs(3)
    );
    // Window [starts_at, ends_at): before starts and at/after ends excluded.
    assert_eq!(
        missed_occurrences(
            &schedule,
            first,
            now,
            Some(utc("2024-01-01T00:02:00Z")),
            Some(utc("2024-01-01T00:03:00Z")),
        ),
        vec![utc("2024-01-01T00:02:00Z")]
    );
    // Timezone-aware enumeration (cron in the job timezone, UTC instants out).
    let ny = CronSchedule::parse("30 2 * * *", "America/New_York").unwrap();
    let ny_first = utc("2024-01-01T07:30:00Z"); // 02:30 EST
    assert_eq!(
        missed_occurrences(&ny, ny_first, utc("2024-01-03T00:00:00Z"), None, None),
        vec![ny_first, utc("2024-01-02T07:30:00Z")]
    );
}

// ---------- claiming ----------

#[sqlx::test]
async fn skip_policy_3_missed_skips_all_and_advances_past_now(pool: PgPool) {
    let agent_id = setup(&pool).await;
    let job_id = minute_job(&pool, agent_id, "skip").await;

    let claimed = repo(&pool)
        .claim_due_scheduled(utc("2024-01-01T00:03:30Z"), 10)
        .await
        .unwrap();
    assert!(claimed.is_empty(), "skip creates no tasks");
    assert_eq!(count(&pool, "SELECT count(*) FROM tasks").await, 0);

    let rows = runs(&pool, job_id).await;
    assert_eq!(rows.len(), 3, "all missed occurrences preserved as skipped");
    assert!(
        rows.iter()
            .all(|r| r.1 == "skipped" && r.2.is_none() && r.3 == 1)
    );
    assert_eq!(rows.iter().map(|r| r.0).collect::<Vec<_>>(), occs(3));

    let job = repo(&pool).get(job_id).await.unwrap().unwrap();
    assert_eq!(
        job.next_run_at,
        Some(utc("2024-01-01T00:04:00Z")),
        "advance past now"
    );
    assert_eq!(job.last_run_at, None, "nothing ran");
    assert!(job.enabled);
    assert_eq!(
        events(&pool, "schedule", job_id).await,
        vec!["schedule.created", "config.versioned"]
    );
}

#[sqlx::test]
async fn skip_policy_1_missed_daily_skips_single_occurrence(pool: PgPool) {
    let agent_id = setup(&pool).await;
    let mut input = NewScheduledJob::new(agent_id, "Daily", "30 2 * * *", "UTC", "Daily work");
    input.misfire_policy = Some("skip".to_owned());
    let job_id = repo(&pool)
        .create(input, utc("2024-01-01T00:00:00Z"))
        .await
        .unwrap()
        .id;

    // 90s past the only due occurrence: misfired, skipped.
    let claimed = repo(&pool)
        .claim_due_scheduled(utc("2024-01-01T02:31:30Z"), 10)
        .await
        .unwrap();
    assert!(claimed.is_empty());
    let rows = runs(&pool, job_id).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].0, utc("2024-01-01T02:30:00Z"));
    assert_eq!(rows[0].1, "skipped");
    let job = repo(&pool).get(job_id).await.unwrap().unwrap();
    assert_eq!(job.next_run_at, Some(utc("2024-01-02T02:30:00Z")));
}

#[sqlx::test]
async fn run_once_3_missed_runs_most_recent_skips_older(pool: PgPool) {
    let agent_id = setup(&pool).await;
    let job_id = minute_job(&pool, agent_id, "run_once").await;

    let claimed = repo(&pool)
        .claim_due_scheduled(utc("2024-01-01T00:03:30Z"), 10)
        .await
        .unwrap();
    assert_eq!(claimed.len(), 1);
    assert_eq!(claimed[0].scheduled_for, utc("2024-01-01T00:03:00Z"));
    assert!(claimed[0].created_task);

    let rows = runs(&pool, job_id).await;
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0].1, "skipped");
    assert_eq!(rows[1].1, "skipped");
    assert_eq!(rows[2].1, "pending");
    assert_eq!(rows[2].2, Some(claimed[0].task_id));

    // Stable per-occurrence idempotency key.
    let key = scheduled_task_idempotency_key(job_id, utc("2024-01-01T00:03:00Z"));
    let stored: Option<String> =
        sqlx::query_scalar("SELECT idempotency_key FROM tasks WHERE id = $1")
            .bind(claimed[0].task_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(stored.as_deref(), Some(key.as_str()));

    let job = repo(&pool).get(job_id).await.unwrap().unwrap();
    assert_eq!(job.next_run_at, Some(utc("2024-01-01T00:04:00Z")));
    assert_eq!(job.last_run_at, Some(utc("2024-01-01T00:03:00Z")));
    assert_eq!(
        events(&pool, "schedule", job_id).await,
        vec!["schedule.created", "config.versioned", "schedule.triggered"]
    );
    assert_eq!(
        events(&pool, "task", claimed[0].task_id).await,
        vec!["task.created"]
    );
}

#[sqlx::test]
async fn run_once_20_missed_one_task_nineteen_skipped(pool: PgPool) {
    let agent_id = setup(&pool).await;
    let job_id = minute_job(&pool, agent_id, "run_once").await;

    let claimed = repo(&pool)
        .claim_due_scheduled(utc("2024-01-01T00:20:30Z"), 10)
        .await
        .unwrap();
    assert_eq!(claimed.len(), 1);
    assert_eq!(claimed[0].scheduled_for, utc("2024-01-01T00:20:00Z"));
    assert_eq!(count(&pool, "SELECT count(*) FROM tasks").await, 1);
    let rows = runs(&pool, job_id).await;
    assert_eq!(rows.len(), 20);
    assert_eq!(rows.iter().filter(|r| r.1 == "skipped").count(), 19);
    assert_eq!(rows.iter().filter(|r| r.1 == "pending").count(), 1);
    let job = repo(&pool).get(job_id).await.unwrap().unwrap();
    assert_eq!(job.next_run_at, Some(utc("2024-01-01T00:21:00Z")));
}

#[sqlx::test]
async fn catch_up_20_missed_default_ten_oldest_rest_skipped(pool: PgPool) {
    let agent_id = setup(&pool).await;
    let job_id = minute_job(&pool, agent_id, "catch_up").await;

    let claimed = repo(&pool)
        .claim_due_scheduled(utc("2024-01-01T00:20:30Z"), 10)
        .await
        .unwrap();
    assert_eq!(claimed.len(), 10);
    assert_eq!(
        claimed.iter().map(|c| c.scheduled_for).collect::<Vec<_>>(),
        occs(20)[..10].to_vec(),
        "oldest first"
    );
    assert!(claimed.iter().all(|c| c.created_task));
    assert_eq!(count(&pool, "SELECT count(*) FROM tasks").await, 10);

    let rows = runs(&pool, job_id).await;
    assert_eq!(rows.len(), 20);
    assert_eq!(rows.iter().filter(|r| r.1 == "pending").count(), 10);
    assert_eq!(rows.iter().filter(|r| r.1 == "skipped").count(), 10);
    assert_eq!(rows[9].0, utc("2024-01-01T00:10:00Z"));
    assert_eq!(rows[9].1, "pending");
    assert_eq!(rows[10].0, utc("2024-01-01T00:11:00Z"));
    assert_eq!(rows[10].1, "skipped");

    let job = repo(&pool).get(job_id).await.unwrap().unwrap();
    assert_eq!(job.next_run_at, Some(utc("2024-01-01T00:21:00Z")));
    assert_eq!(job.last_run_at, Some(utc("2024-01-01T00:10:00Z")));
    assert_eq!(
        events(&pool, "schedule", job_id)
            .await
            .iter()
            .filter(|t| *t == "schedule.triggered")
            .count(),
        10
    );

    // Re-claim at the same instant: nothing due, nothing duplicated.
    let again = repo(&pool)
        .claim_due_scheduled(utc("2024-01-01T00:20:30Z"), 10)
        .await
        .unwrap();
    assert!(again.is_empty());
    assert_eq!(count(&pool, "SELECT count(*) FROM tasks").await, 10);
    assert_eq!(count(&pool, "SELECT count(*) FROM job_runs").await, 20);
}

#[sqlx::test]
async fn catch_up_3_missed_runs_all_no_skipped(pool: PgPool) {
    let agent_id = setup(&pool).await;
    let job_id = minute_job(&pool, agent_id, "catch_up").await;
    let claimed = repo(&pool)
        .claim_due_scheduled(utc("2024-01-01T00:03:30Z"), 10)
        .await
        .unwrap();
    assert_eq!(claimed.len(), 3);
    assert_eq!(
        claimed.iter().map(|c| c.scheduled_for).collect::<Vec<_>>(),
        occs(3)
    );
    let rows = runs(&pool, job_id).await;
    assert!(rows.iter().all(|r| r.1 == "pending"));
}

#[sqlx::test]
async fn on_time_due_fires_regardless_of_policy_within_grace(pool: PgPool) {
    let agent_id = setup(&pool).await;
    // Default (skip) policy at the exact occurrence: on-time fire.
    let job_id = minute_job(&pool, agent_id, "skip").await;
    let claimed = repo(&pool)
        .claim_due_scheduled(utc("2024-01-01T00:01:00Z"), 10)
        .await
        .unwrap();
    assert_eq!(claimed.len(), 1, "exact-time due fires under skip policy");

    let _ = job_id;
    // 30s late (within grace, e.g. normal poll delay): still fires.
    let job2 = minute_job(&pool, agent_id, "skip").await;
    let claimed2 = repo(&pool)
        .claim_due_scheduled(utc("2024-01-01T00:01:30Z"), 10)
        .await
        .unwrap();
    assert_eq!(claimed2.len(), 1, "within-grace late due fires");
    assert_eq!(claimed2[0].job_id, job2);
    assert_eq!(count(&pool, "SELECT count(*) FROM tasks").await, 2);
}

#[sqlx::test]
async fn window_end_cuts_off_missed_and_past_end_completes(pool: PgPool) {
    let agent_id = setup(&pool).await;

    // ends_at 00:04: occurrences at/after ends never get rows; the
    // in-window missed set is 00:01..00:03 and next_run becomes None.
    let mut ending = NewScheduledJob::new(agent_id, "Ending", "* * * * *", "UTC", "End me");
    ending.misfire_policy = Some("catch_up".to_owned());
    ending.ends_at = Some(utc("2024-01-01T00:04:00Z"));
    let ending_id = repo(&pool)
        .create(ending, utc("2024-01-01T00:00:00Z"))
        .await
        .unwrap()
        .id;
    let claimed = repo(&pool)
        .claim_due_scheduled(utc("2024-01-01T00:03:30Z"), 10)
        .await
        .unwrap();
    assert_eq!(claimed.len(), 3);
    assert_eq!(
        runs(&pool, ending_id).await.len(),
        3,
        "no rows at/after ends_at"
    );
    let ending_job = repo(&pool).get(ending_id).await.unwrap().unwrap();
    assert_eq!(ending_job.next_run_at, None);
    assert!(ending_job.enabled, "not expired yet at 00:03:30");

    // ends_at already past at claim time: in-window missed occurrences
    // are handled, then the job disables with schedule.completed once.
    let mut past = NewScheduledJob::new(agent_id, "Past", "* * * * *", "UTC", "Past me");
    past.misfire_policy = Some("run_once".to_owned());
    past.ends_at = Some(utc("2024-01-01T00:02:00Z"));
    let past_id = repo(&pool)
        .create(past, utc("2024-01-01T00:00:00Z"))
        .await
        .unwrap()
        .id;
    let claimed = repo(&pool)
        .claim_due_scheduled(utc("2024-01-01T00:03:30Z"), 10)
        .await
        .unwrap();
    assert_eq!(claimed.len(), 1);
    assert_eq!(claimed[0].scheduled_for, utc("2024-01-01T00:01:00Z"));
    let rows = runs(&pool, past_id).await;
    assert_eq!(rows.len(), 1, "only the in-window missed occurrence");
    let past_job = repo(&pool).get(past_id).await.unwrap().unwrap();
    assert!(!past_job.enabled, "ends_at in past disables");
    assert_eq!(past_job.next_run_at, None);
    assert_eq!(
        events(&pool, "schedule", past_id).await,
        vec![
            "schedule.created",
            "config.versioned",
            "schedule.triggered",
            "schedule.completed"
        ]
    );
}

#[sqlx::test]
async fn starts_at_window_first_in_window_occurrence_fires(pool: PgPool) {
    let agent_id = setup(&pool).await;
    let mut input = NewScheduledJob::new(agent_id, "Starting", "* * * * *", "UTC", "Start me");
    input.starts_at = Some(utc("2024-01-01T00:02:00Z"));
    input.misfire_policy = Some("catch_up".to_owned());
    let job_id = repo(&pool)
        .create(input, utc("2024-01-01T00:00:00Z"))
        .await
        .unwrap()
        .id;
    // Created with next_run 00:02 (first in-window). Claim 30s late:
    // within grace, fires normally; nothing before starts_at exists.
    let claimed = repo(&pool)
        .claim_due_scheduled(utc("2024-01-01T00:02:30Z"), 10)
        .await
        .unwrap();
    assert_eq!(claimed.len(), 1);
    assert_eq!(claimed[0].scheduled_for, utc("2024-01-01T00:02:00Z"));
    assert_eq!(runs(&pool, job_id).await.len(), 1);
}

#[sqlx::test]
async fn two_workers_same_due_backlog_exactly_once(pool: PgPool) {
    let agent_id = setup(&pool).await;
    let job_id = minute_job(&pool, agent_id, "catch_up").await;
    let repo_a = repo(&pool);
    let repo_b = repo(&pool);
    let (first, second) = tokio::join!(
        repo_a.claim_due_scheduled(utc("2024-01-01T00:03:30Z"), 10),
        repo_b.claim_due_scheduled(utc("2024-01-01T00:03:30Z"), 10),
    );
    let first = first.unwrap();
    let second = second.unwrap();
    assert_eq!(
        first.len() + second.len(),
        3,
        "backlog claimed once in total"
    );
    assert!(first.iter().all(|c| c.job_id == job_id));
    assert!(second.iter().all(|c| c.job_id == job_id));
    assert_eq!(count(&pool, "SELECT count(*) FROM tasks").await, 3);
    assert_eq!(count(&pool, "SELECT count(*) FROM job_runs").await, 3);
    assert_eq!(
        events(&pool, "schedule", job_id)
            .await
            .iter()
            .filter(|t| *t == "schedule.triggered")
            .count(),
        3
    );
}

#[sqlx::test]
async fn post_commit_replay_of_backlog_no_duplicates_completed_preserved(pool: PgPool) {
    let agent_id = setup(&pool).await;
    let job_id = minute_job(&pool, agent_id, "run_once").await;
    let first = repo(&pool)
        .claim_due_scheduled(utc("2024-01-01T00:03:30Z"), 10)
        .await
        .unwrap();
    assert_eq!(first.len(), 1);

    // The fired occurrence completes; its run syncs to succeeded.
    sqlx::query("UPDATE tasks SET status = 'COMPLETED', ended_at = now() WHERE id = $1")
        .bind(first[0].task_id)
        .execute(&pool)
        .await
        .unwrap();
    repo(&pool)
        .sync_job_run_outcome(first[0].task_id, utc("2024-01-01T00:04:00Z"))
        .await
        .unwrap();

    // Simulate a post-commit replay state: next_run_at back at the
    // first missed occurrence, claimed again at the same instant.
    sqlx::query("UPDATE scheduled_jobs SET next_run_at = $2 WHERE id = $1")
        .bind(job_id)
        .bind(utc("2024-01-01T00:01:00Z"))
        .execute(&pool)
        .await
        .unwrap();
    let replay = repo(&pool)
        .claim_due_scheduled(utc("2024-01-01T00:03:30Z"), 10)
        .await
        .unwrap();
    assert_eq!(replay.len(), 1);
    assert_eq!(replay[0].task_id, first[0].task_id);
    assert_eq!(replay[0].job_run_id, first[0].job_run_id);
    assert!(!replay[0].created_task);

    assert_eq!(count(&pool, "SELECT count(*) FROM tasks").await, 1);
    let rows = runs(&pool, job_id).await;
    assert_eq!(rows.len(), 3, "skipped rows not duplicated");
    assert_eq!(
        rows[2].1, "succeeded",
        "completed run never re-run/overwritten"
    );
    assert_eq!(
        events(&pool, "schedule", job_id).await,
        vec!["schedule.created", "config.versioned", "schedule.triggered"]
    );
    let job = repo(&pool).get(job_id).await.unwrap().unwrap();
    assert_eq!(job.next_run_at, Some(utc("2024-01-01T00:04:00Z")));
}

#[sqlx::test]
async fn backlog_claim_rolls_back_atomically_when_task_insert_fails(pool: PgPool) {
    let agent_id = setup(&pool).await;
    let bogus_agent = Uuid::now_v7();
    let job_id = Uuid::now_v7();
    {
        let mut conn = pool.acquire().await.unwrap();
        sqlx::query("SET session_replication_role = 'replica'")
            .execute(&mut *conn)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO scheduled_jobs (id, name, cron, timezone, agent_id, objective, enabled, next_run_at, misfire_policy) \
             VALUES ($1, 'Bogus', '* * * * *', 'UTC', $2, 'Will fail', true, $3, 'catch_up')",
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

    // Backlog claim (3 missed) fails on the first task insert: the
    // whole per-job backlog (runs + advance) rolls back.
    let claimed = repo(&pool)
        .claim_due_scheduled(utc("2024-01-01T00:03:30Z"), 10)
        .await
        .unwrap();
    assert!(claimed.is_empty());
    assert_eq!(count(&pool, "SELECT count(*) FROM tasks").await, 0);
    assert_eq!(count(&pool, "SELECT count(*) FROM job_runs").await, 0);
    let job = repo(&pool).get(job_id).await.unwrap().unwrap();
    assert_eq!(job.next_run_at, Some(utc("2024-01-01T00:01:00Z")));

    // Fix the agent; the same backlog now claims exactly once.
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
        .claim_due_scheduled(utc("2024-01-01T00:03:30Z"), 10)
        .await
        .unwrap();
    assert_eq!(claimed.len(), 3);
    assert_eq!(count(&pool, "SELECT count(*) FROM tasks").await, 3);
    assert_eq!(count(&pool, "SELECT count(*) FROM job_runs").await, 3);
}
