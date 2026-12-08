//! Minimal AUT-01 persistence for scheduled jobs (migration
//! `0012_scheduler`): create/update/disable/enable with `next_run_at`
//! maintained from the timezone-aware cron engine, plus the two fire
//! helpers the AUT-02 worker will drive.
//!
//! Contracts (no HTTP API in AUT-01):
//!
//! - Every mutation is one transaction: the `scheduled_jobs` row change
//!   and its `schedule.*` event (aggregate type `schedule`, payload
//!   scrubbed of `_execution_token`) commit or roll back together.
//!   Events are published on the [`EventBus`] only after commit
//!   (persist-before-broadcast).
//! - Invalid cron/timezone/window/name/objective/misfire changes are
//!   rejected with a field error **before** any write, so nothing mutates
//!   and no event is appended.
//! - `next_run_at` is computed on create/update/enable and advanced after
//!   a fire ([`PgScheduleRepository::advance_after_fire`]). It respects
//!   the `[starts_at, ends_at)` window: an occurrence exactly at
//!   `starts_at` is included; none at or after `ends_at` is. Disabling (or
//!   expiry) clears it. A manual run
//!   ([`PgScheduleRepository::record_manual_run`]) never changes it.
//! - `ends_at` in the past at the moment of the write disables the job
//!   and emits `schedule.completed` exactly once, on the
//!   enabled→disabled transition caused by expiry (create with
//!   `enabled=true`, update crossing the end, enable attempt on a live
//!   job, or advance-after-fire past the end). Repeating the operation on
//!   an already-disabled/completed job emits no duplicate event.
//! - Misfire policy execution (`skip`/`run_once`/`catch_up`) and retry
//!   execution belong to AUT-02/AUT-06; here the fields are validated and
//!   persisted (defaults `skip` and `{"max_attempts":3,"backoff_secs":60}`).

use chrono::{DateTime, Utc};
use ishtar_core::permission::scrub_execution_token;
use ishtar_events::EventBus;
use ishtar_protocol::{AggregateRef, EventEnvelope};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use crate::cron::{CronSchedule, ScheduleError};

const SELECT_COLUMNS: &str = "id, project_id, name, cron, timezone, starts_at, ends_at, \
    agent_id, objective, success_criteria, budget, enabled, next_run_at, last_run_at, \
    misfire_policy, retry_policy, created_at, updated_at";

const DEFAULT_MISFIRE_POLICY: &str = "skip";
const DEFAULT_RETRY_POLICY: &str = r#"{"max_attempts":3,"backoff_secs":60}"#;

/// One row of `scheduled_jobs`.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct ScheduledJob {
    pub id: Uuid,
    pub project_id: Option<Uuid>,
    pub name: String,
    pub cron: String,
    pub timezone: String,
    pub starts_at: Option<DateTime<Utc>>,
    pub ends_at: Option<DateTime<Utc>>,
    pub agent_id: Uuid,
    pub objective: String,
    pub success_criteria: Value,
    pub budget: Value,
    pub enabled: bool,
    pub next_run_at: Option<DateTime<Utc>>,
    pub last_run_at: Option<DateTime<Utc>>,
    pub misfire_policy: String,
    pub retry_policy: Value,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// One row of `job_runs` (schema from migration 0012; claiming/retry
/// execution arrives in AUT-02).
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct JobRun {
    pub id: Uuid,
    pub job_id: Uuid,
    pub task_id: Option<Uuid>,
    pub scheduled_for: DateTime<Utc>,
    pub status: String,
    pub attempt: i32,
    pub next_attempt_at: Option<DateTime<Utc>>,
    pub started_at: Option<DateTime<Utc>>,
    pub ended_at: Option<DateTime<Utc>>,
    pub error: Option<Value>,
}

/// Input for [`PgScheduleRepository::create`]. Build with
/// [`NewScheduledJob::new`], then override fields as needed.
#[derive(Debug, Clone)]
pub struct NewScheduledJob {
    pub project_id: Option<Uuid>,
    pub name: String,
    pub cron: String,
    pub timezone: String,
    pub starts_at: Option<DateTime<Utc>>,
    pub ends_at: Option<DateTime<Utc>>,
    pub agent_id: Uuid,
    pub objective: String,
    pub success_criteria: Value,
    pub budget: Value,
    pub enabled: bool,
    pub misfire_policy: Option<String>,
    pub retry_policy: Option<Value>,
}

impl NewScheduledJob {
    pub fn new(
        agent_id: Uuid,
        name: impl Into<String>,
        cron: impl Into<String>,
        timezone: impl Into<String>,
        objective: impl Into<String>,
    ) -> Self {
        Self {
            project_id: None,
            name: name.into(),
            cron: cron.into(),
            timezone: timezone.into(),
            starts_at: None,
            ends_at: None,
            agent_id,
            objective: objective.into(),
            success_criteria: json!({}),
            budget: json!({}),
            enabled: true,
            misfire_policy: None,
            retry_policy: None,
        }
    }
}

/// Presence-aware patch for [`PgScheduleRepository::update`]: `None`
/// leaves the field unchanged; nullable fields use `Some(None)` to clear.
#[derive(Debug, Clone, Default)]
pub struct SchedulePatch {
    pub name: Option<String>,
    pub cron: Option<String>,
    pub timezone: Option<String>,
    pub starts_at: Option<Option<DateTime<Utc>>>,
    pub ends_at: Option<Option<DateTime<Utc>>>,
    pub objective: Option<String>,
    pub success_criteria: Option<Value>,
    pub budget: Option<Value>,
    pub enabled: Option<bool>,
    pub misfire_policy: Option<String>,
    pub retry_policy: Option<Value>,
}

/// Errors returned by the scheduler persistence layer. `Validation`
/// carries the offending field so an API layer can render a field error.
#[derive(Debug, thiserror::Error)]
pub enum ScheduleServiceError {
    #[error("invalid {field}: {message}")]
    Validation { field: String, message: String },
    #[error("scheduled job {0} not found")]
    NotFound(Uuid),
    #[error("database error: {0}")]
    Database(String),
}

impl From<ScheduleError> for ScheduleServiceError {
    fn from(error: ScheduleError) -> Self {
        let field = error.field().to_owned();
        Self::Validation {
            field,
            message: error.to_string(),
        }
    }
}

pub type ScheduleResult<T> = Result<T, ScheduleServiceError>;

fn validation(field: &str, message: impl Into<String>) -> ScheduleServiceError {
    ScheduleServiceError::Validation {
        field: field.to_owned(),
        message: message.into(),
    }
}

fn check_text(field: &str, value: &str, max: usize) -> ScheduleResult<()> {
    if value.trim().is_empty() {
        return Err(validation(field, "must not be blank"));
    }
    if value.chars().count() > max {
        return Err(validation(
            field,
            format!("must be at most {max} characters"),
        ));
    }
    Ok(())
}

fn check_window(
    starts_at: Option<DateTime<Utc>>,
    ends_at: Option<DateTime<Utc>>,
) -> ScheduleResult<()> {
    if let (Some(start), Some(end)) = (starts_at, ends_at)
        && end <= start
    {
        return Err(validation("ends_at", "ends_at must be after starts_at"));
    }
    Ok(())
}

fn resolve_misfire_policy(policy: Option<&str>) -> ScheduleResult<String> {
    match policy {
        None => Ok(DEFAULT_MISFIRE_POLICY.to_owned()),
        Some(policy @ ("skip" | "run_once" | "catch_up")) => Ok(policy.to_owned()),
        Some(other) => Err(validation(
            "misfire_policy",
            format!("unsupported misfire policy '{other}'"),
        )),
    }
}

fn resolve_retry_policy(policy: Option<Value>) -> ScheduleResult<Value> {
    match policy {
        None => Ok(serde_json::from_str(DEFAULT_RETRY_POLICY)
            .expect("built-in default retry policy is valid JSON")),
        Some(value) if value.is_object() => Ok(scrub_execution_token(&value)),
        Some(_) => Err(validation(
            "retry_policy",
            "retry_policy must be a JSON object",
        )),
    }
}

/// First occurrence strictly after `reference` inside `[starts_at, ends_at)`.
/// An occurrence exactly at `starts_at` is included even when `reference`
/// is at or before it; an occurrence exactly at `ends_at` is not.
pub fn window_next_run(
    schedule: &CronSchedule,
    starts_at: Option<DateTime<Utc>>,
    ends_at: Option<DateTime<Utc>>,
    reference: DateTime<Utc>,
) -> Option<DateTime<Utc>> {
    let effective = match starts_at {
        Some(start) if start >= reference => start
            .checked_sub_signed(chrono::Duration::microseconds(1))
            .unwrap_or(start),
        _ => reference,
    };
    let candidate = schedule.next_after(effective)?;
    match ends_at {
        Some(end) if candidate >= end => None,
        _ => Some(candidate),
    }
}

fn is_expired(ends_at: Option<DateTime<Utc>>, now: DateTime<Utc>) -> bool {
    ends_at.is_some_and(|end| end <= now)
}

/// Validated, scrubbed field set shared by create/update.
struct JobFields {
    project_id: Option<Uuid>,
    name: String,
    cron: String,
    timezone: String,
    starts_at: Option<DateTime<Utc>>,
    ends_at: Option<DateTime<Utc>>,
    agent_id: Uuid,
    objective: String,
    success_criteria: Value,
    budget: Value,
    enabled: bool,
    misfire_policy: String,
    retry_policy: Value,
}

fn validate_fields(fields: JobFields) -> ScheduleResult<(JobFields, CronSchedule)> {
    check_text("name", &fields.name, 120)?;
    check_text("objective", &fields.objective, 8000)?;
    check_window(fields.starts_at, fields.ends_at)?;
    let schedule = CronSchedule::parse(&fields.cron, &fields.timezone)?;
    Ok((fields, schedule))
}

/// Scrubbed event payload describing the job after a mutation.
fn event_payload(job: &ScheduledJob) -> Value {
    scrub_execution_token(&json!({
        "schedule_id": job.id,
        "name": job.name,
        "cron": job.cron,
        "timezone": job.timezone,
        "enabled": job.enabled,
        "next_run_at": job.next_run_at,
        "misfire_policy": job.misfire_policy,
        "retry_policy": job.retry_policy,
        "success_criteria": job.success_criteria,
        "budget": job.budget,
    }))
}

struct AppendedEvent {
    envelope: EventEnvelope,
}

/// Postgres-backed scheduler persistence: `scheduled_jobs` mutations with
/// their `schedule.*` events in one transaction each, published to the
/// bus only after commit.
pub struct PgScheduleRepository {
    pool: PgPool,
    bus: EventBus,
}

impl PgScheduleRepository {
    pub fn new(pool: PgPool, bus: EventBus) -> Self {
        Self { pool, bus }
    }

    /// Create a job, computing `next_run_at` from `now`. Emits
    /// `schedule.created`; if `ends_at` is already past and the job was
    /// requested enabled, it is stored disabled and `schedule.completed`
    /// follows in the same transaction.
    pub async fn create(
        &self,
        new: NewScheduledJob,
        now: DateTime<Utc>,
    ) -> ScheduleResult<ScheduledJob> {
        let misfire_policy = resolve_misfire_policy(new.misfire_policy.as_deref())?;
        let retry_policy = resolve_retry_policy(new.retry_policy)?;
        let fields = JobFields {
            project_id: new.project_id,
            name: new.name,
            cron: new.cron,
            timezone: new.timezone,
            starts_at: new.starts_at,
            ends_at: new.ends_at,
            agent_id: new.agent_id,
            objective: new.objective,
            success_criteria: scrub_execution_token(&new.success_criteria),
            budget: scrub_execution_token(&new.budget),
            enabled: new.enabled,
            misfire_policy,
            retry_policy,
        };
        let (fields, schedule) = validate_fields(fields)?;

        let expired = is_expired(fields.ends_at, now);
        let enabled = fields.enabled && !expired;
        let next_run_at = compute_next(&schedule, &fields, enabled, now);

        let mut tx = self.pool.begin().await.map_err(db_err)?;
        let job: ScheduledJob = sqlx::query_as(&format!(
            "INSERT INTO scheduled_jobs \
             (id, project_id, name, cron, timezone, starts_at, ends_at, agent_id, \
              objective, success_criteria, budget, enabled, next_run_at, misfire_policy, \
              retry_policy) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15) \
             RETURNING {SELECT_COLUMNS}"
        ))
        .bind(Uuid::now_v7())
        .bind(fields.project_id)
        .bind(&fields.name)
        .bind(&fields.cron)
        .bind(&fields.timezone)
        .bind(fields.starts_at)
        .bind(fields.ends_at)
        .bind(fields.agent_id)
        .bind(&fields.objective)
        .bind(&fields.success_criteria)
        .bind(&fields.budget)
        .bind(enabled)
        .bind(next_run_at)
        .bind(&fields.misfire_policy)
        .bind(&fields.retry_policy)
        .fetch_one(&mut *tx)
        .await
        .map_err(db_err)?;

        let mut appended = vec![append_event(&mut tx, "schedule.created", &job).await?];
        if expired && fields.enabled {
            appended.push(append_event(&mut tx, "schedule.completed", &job).await?);
        }
        tx.commit().await.map_err(db_err)?;
        self.publish(appended);
        Ok(job)
    }

    /// Fetch one job by id.
    pub async fn get(&self, id: Uuid) -> ScheduleResult<Option<ScheduledJob>> {
        sqlx::query_as(&format!(
            "SELECT {SELECT_COLUMNS} FROM scheduled_jobs WHERE id = $1"
        ))
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)
    }

    /// Apply a patch to a job, recomputing `next_run_at` from `now` when
    /// the merged job is enabled. Emits `schedule.updated` (plus
    /// `schedule.completed` on the expiry transition). Invalid merged
    /// state rejects with no mutation and no event.
    pub async fn update(
        &self,
        id: Uuid,
        patch: SchedulePatch,
        now: DateTime<Utc>,
    ) -> ScheduleResult<ScheduledJob> {
        let mut tx = self.pool.begin().await.map_err(db_err)?;
        let current = lock_job(&mut tx, id).await?;

        let fields = JobFields {
            project_id: current.project_id,
            name: patch.name.unwrap_or(current.name.clone()),
            cron: patch.cron.unwrap_or(current.cron.clone()),
            timezone: patch.timezone.unwrap_or(current.timezone.clone()),
            starts_at: patch.starts_at.unwrap_or(current.starts_at),
            ends_at: patch.ends_at.unwrap_or(current.ends_at),
            agent_id: current.agent_id,
            objective: patch.objective.unwrap_or(current.objective.clone()),
            success_criteria: patch
                .success_criteria
                .map(|value| scrub_execution_token(&value))
                .unwrap_or(current.success_criteria.clone()),
            budget: patch
                .budget
                .map(|value| scrub_execution_token(&value))
                .unwrap_or(current.budget.clone()),
            enabled: patch.enabled.unwrap_or(current.enabled),
            misfire_policy: resolve_misfire_policy(
                patch
                    .misfire_policy
                    .as_deref()
                    .or(Some(&current.misfire_policy)),
            )?,
            retry_policy: resolve_retry_policy(
                patch.retry_policy.or(Some(current.retry_policy.clone())),
            )?,
        };
        // NOTE: `?` above returns before any write; the tx is dropped
        // (rolled back) with no mutation and no event.
        let (fields, schedule) = validate_fields(fields)?;

        let expired = is_expired(fields.ends_at, now);
        let completed_transition = expired && current.enabled;
        let enabled = fields.enabled && !expired;
        let next_run_at = compute_next(&schedule, &fields, enabled, now);

        let job = update_row(&mut tx, id, &fields, enabled, next_run_at, now).await?;

        let mut appended = vec![append_event(&mut tx, "schedule.updated", &job).await?];
        if completed_transition {
            appended.push(append_event(&mut tx, "schedule.completed", &job).await?);
        }
        tx.commit().await.map_err(db_err)?;
        self.publish(appended);
        Ok(job)
    }

    /// Disable a job: clears `next_run_at`, emits `schedule.disabled`.
    /// Already-disabled jobs are returned unchanged with no event.
    pub async fn disable(&self, id: Uuid, now: DateTime<Utc>) -> ScheduleResult<ScheduledJob> {
        let mut tx = self.pool.begin().await.map_err(db_err)?;
        let current = lock_job(&mut tx, id).await?;
        if !current.enabled {
            tx.commit().await.map_err(db_err)?;
            return Ok(current);
        }
        sqlx::query(
            "UPDATE scheduled_jobs SET enabled = false, next_run_at = NULL, \
             updated_at = $2 WHERE id = $1",
        )
        .bind(id)
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
        let job = fetch(&mut tx, id).await?;
        let appended = vec![append_event(&mut tx, "schedule.disabled", &job).await?];
        tx.commit().await.map_err(db_err)?;
        self.publish(appended);
        Ok(job)
    }

    /// Enable a job, recomputing `next_run_at` from `now`; emits
    /// `schedule.enabled`. Already-enabled jobs are returned unchanged.
    /// A job whose `ends_at` is past stays disabled and emits nothing:
    /// completion was already reported on the expiry transition (or the
    /// job never ran).
    pub async fn enable(&self, id: Uuid, now: DateTime<Utc>) -> ScheduleResult<ScheduledJob> {
        let mut tx = self.pool.begin().await.map_err(db_err)?;
        let current = lock_job(&mut tx, id).await?;
        if current.enabled {
            tx.commit().await.map_err(db_err)?;
            return Ok(current);
        }
        if is_expired(current.ends_at, now) {
            tx.commit().await.map_err(db_err)?;
            return Ok(current);
        }
        let fields = fields_of(&current);
        let (_fields, schedule) = validate_fields(fields)?;
        let next_run_at = window_next_run(&schedule, current.starts_at, current.ends_at, now);
        sqlx::query(
            "UPDATE scheduled_jobs SET enabled = true, next_run_at = $2, \
             updated_at = $3 WHERE id = $1",
        )
        .bind(id)
        .bind(next_run_at)
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
        let job = fetch(&mut tx, id).await?;
        let appended = vec![append_event(&mut tx, "schedule.enabled", &job).await?];
        tx.commit().await.map_err(db_err)?;
        self.publish(appended);
        Ok(job)
    }

    /// Record a manual ("run now") invocation: updates `last_run_at`
    /// only — `next_run_at` is deliberately left untouched.
    pub async fn record_manual_run(
        &self,
        id: Uuid,
        at: DateTime<Utc>,
    ) -> ScheduleResult<ScheduledJob> {
        let mut tx = self.pool.begin().await.map_err(db_err)?;
        let _current = lock_job(&mut tx, id).await?;
        sqlx::query("UPDATE scheduled_jobs SET last_run_at = $2, updated_at = $2 WHERE id = $1")
            .bind(id)
            .bind(at)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
        let job = fetch(&mut tx, id).await?;
        tx.commit().await.map_err(db_err)?;
        Ok(job)
    }

    /// Advance a job after a scheduled fire at `fired_at`: sets
    /// `last_run_at = fired_at` and recomputes `next_run_at` strictly
    /// after `fired_at` within the window. If `now` is past `ends_at`
    /// the job is disabled and `schedule.completed` is emitted (once, on
    /// the transition). Run/task creation itself is AUT-02's job.
    pub async fn advance_after_fire(
        &self,
        id: Uuid,
        fired_at: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> ScheduleResult<ScheduledJob> {
        let mut tx = self.pool.begin().await.map_err(db_err)?;
        let current = lock_job(&mut tx, id).await?;
        let fields = fields_of(&current);
        let (_fields, schedule) = validate_fields(fields)?;

        let expired = is_expired(current.ends_at, now);
        let completed_transition = expired && current.enabled;
        let enabled = current.enabled && !expired;
        let next_run_at = if enabled {
            window_next_run(&schedule, current.starts_at, current.ends_at, fired_at)
        } else {
            None
        };

        sqlx::query(
            "UPDATE scheduled_jobs SET enabled = $2, next_run_at = $3, \
             last_run_at = $4, updated_at = $5 WHERE id = $1",
        )
        .bind(id)
        .bind(enabled)
        .bind(next_run_at)
        .bind(fired_at)
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
        let job = fetch(&mut tx, id).await?;

        let mut appended = Vec::new();
        if completed_transition {
            appended.push(append_event(&mut tx, "schedule.completed", &job).await?);
        }
        tx.commit().await.map_err(db_err)?;
        self.publish(appended);
        Ok(job)
    }

    fn publish(&self, appended: Vec<AppendedEvent>) {
        for event in appended {
            self.bus.publish(&event.envelope);
        }
    }
}

fn fields_of(job: &ScheduledJob) -> JobFields {
    JobFields {
        project_id: job.project_id,
        name: job.name.clone(),
        cron: job.cron.clone(),
        timezone: job.timezone.clone(),
        starts_at: job.starts_at,
        ends_at: job.ends_at,
        agent_id: job.agent_id,
        objective: job.objective.clone(),
        success_criteria: job.success_criteria.clone(),
        budget: job.budget.clone(),
        enabled: job.enabled,
        misfire_policy: job.misfire_policy.clone(),
        retry_policy: job.retry_policy.clone(),
    }
}

fn compute_next(
    schedule: &CronSchedule,
    fields: &JobFields,
    enabled: bool,
    reference: DateTime<Utc>,
) -> Option<DateTime<Utc>> {
    if enabled {
        window_next_run(schedule, fields.starts_at, fields.ends_at, reference)
    } else {
        None
    }
}

async fn lock_job(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    id: Uuid,
) -> ScheduleResult<ScheduledJob> {
    sqlx::query_as(&format!(
        "SELECT {SELECT_COLUMNS} FROM scheduled_jobs WHERE id = $1 FOR UPDATE"
    ))
    .bind(id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db_err)?
    .ok_or(ScheduleServiceError::NotFound(id))
}

async fn fetch(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    id: Uuid,
) -> ScheduleResult<ScheduledJob> {
    sqlx::query_as(&format!(
        "SELECT {SELECT_COLUMNS} FROM scheduled_jobs WHERE id = $1"
    ))
    .bind(id)
    .fetch_one(&mut **tx)
    .await
    .map_err(db_err)
}

async fn update_row(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    id: Uuid,
    fields: &JobFields,
    enabled: bool,
    next_run_at: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> ScheduleResult<ScheduledJob> {
    sqlx::query_as::<_, ScheduledJob>(&format!(
        "UPDATE scheduled_jobs SET name = $2, cron = $3, timezone = $4, \
         starts_at = $5, ends_at = $6, objective = $7, success_criteria = $8, \
         budget = $9, enabled = $10, next_run_at = $11, misfire_policy = $12, \
         retry_policy = $13, updated_at = $14 WHERE id = $1 \
         RETURNING {SELECT_COLUMNS}"
    ))
    .bind(id)
    .bind(&fields.name)
    .bind(&fields.cron)
    .bind(&fields.timezone)
    .bind(fields.starts_at)
    .bind(fields.ends_at)
    .bind(&fields.objective)
    .bind(&fields.success_criteria)
    .bind(&fields.budget)
    .bind(enabled)
    .bind(next_run_at)
    .bind(&fields.misfire_policy)
    .bind(&fields.retry_policy)
    .bind(now)
    .fetch_one(&mut **tx)
    .await
    .map_err(db_err)
}

async fn append_event(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    event_type: &str,
    job: &ScheduledJob,
) -> ScheduleResult<AppendedEvent> {
    let event_id = Uuid::now_v7();
    let payload = event_payload(job);
    let row = sqlx::query_as::<_, (i64, DateTime<Utc>)>(
        "INSERT INTO events (id, type, aggregate_type, aggregate_id, payload) \
         VALUES ($1, $2, 'schedule', $3, $4) RETURNING seq, created_at",
    )
    .bind(event_id)
    .bind(event_type)
    .bind(job.id)
    .bind(&payload)
    .fetch_one(&mut **tx)
    .await
    .map_err(db_err)?;
    Ok(AppendedEvent {
        envelope: EventEnvelope {
            id: event_id,
            seq: row.0,
            r#type: event_type.to_owned(),
            occurred_at: row.1,
            aggregate: AggregateRef {
                r#type: "schedule".to_owned(),
                id: job.id,
            },
            data: payload,
        },
    })
}

fn db_err(error: sqlx::Error) -> ScheduleServiceError {
    ScheduleServiceError::Database(error.to_string())
}
