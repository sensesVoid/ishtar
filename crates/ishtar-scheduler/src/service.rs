//! Minimal AUT-01 persistence for scheduled jobs (migration
//! `0012_scheduler`): create/update/disable/enable with `next_run_at`
//! maintained from the timezone-aware cron engine, plus the two fire
//! helpers the AUT-02 worker will drive. AUT-02 adds worker claiming
//! (`claim_due_scheduled`), failed-run retry claiming, and `job_runs`
//! outcome tracking on the same repository.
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
//! - Misfire policy execution (`skip`/`run_once`/`catch_up`) is AUT-06
//!   (see [`crate::misfire`]): a due backlog older than the 60s grace
//!   is planned per policy in one claim transaction; within-grace due
//!   occurrences keep the AUT-02 single-fire behaviour. Retry
//!   execution is AUT-02 (`claim_due_retries`).

use async_trait::async_trait;
use chrono::{DateTime, SecondsFormat, Utc};
use ishtar_core::permission::scrub_execution_token;
use ishtar_core::ports::{ConfigRepoError, ConfigVersion, ScheduleConfigRestore};
use ishtar_core::services::{CONFIG_ACTOR_LOCAL_USER, sanitize_config_value};
use ishtar_events::EventBus;
use ishtar_protocol::{AggregateRef, EventEnvelope};
use serde::Serialize;
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use crate::cron::{CronSchedule, ScheduleError};

const SELECT_COLUMNS: &str = "id, project_id, name, cron, timezone, starts_at, ends_at, \
    agent_id, objective, success_criteria, budget, enabled, next_run_at, last_run_at, \
    misfire_policy, retry_policy, version, created_at, updated_at";

const DEFAULT_MISFIRE_POLICY: &str = "skip";
const DEFAULT_RETRY_POLICY: &str = r#"{"max_attempts":3,"backoff_secs":60}"#;

/// One row of `scheduled_jobs`.
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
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
    /// EXT-02 optimistic-concurrency token: bumped (with one
    /// `config_versions` snapshot) by every configuration write —
    /// never by run telemetry (`next_run_at`/`last_run_at` advances).
    pub version: i32,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    /// Latest job-run status; only the list query selects it (other
    /// queries default it to `None`).
    #[sqlx(default)]
    pub last_status: Option<String>,
}

const RUN_COLUMNS: &str = "id, job_id, task_id, scheduled_for, status, attempt, \
    next_attempt_at, started_at, ended_at, error";

/// Page of scheduled jobs (`{items, next_cursor}` at the API layer).
#[derive(Debug, Clone)]
pub struct SchedulePage {
    pub items: Vec<ScheduledJob>,
    pub next_cursor: Option<String>,
}

/// Page of job runs.
#[derive(Debug, Clone)]
pub struct JobRunPage {
    pub items: Vec<JobRun>,
    pub next_cursor: Option<String>,
}

/// One row of `job_runs` (schema from migration 0012; claiming/retry
/// execution arrives in AUT-02).
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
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
    /// `Some(None)` clears the project filing.
    pub project_id: Option<Option<Uuid>>,
    pub agent_id: Option<Uuid>,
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
    /// Optional optimistic-concurrency guard (EXT-02): when present
    /// it must match or the update is a version conflict.
    pub expected_version: Option<i32>,
}

/// Errors returned by the scheduler persistence layer. `Validation`
/// carries the offending field so an API layer can render a field error.
#[derive(Debug, thiserror::Error)]
pub enum ScheduleServiceError {
    #[error("invalid {field}: {message}")]
    Validation { field: String, message: String },
    #[error("scheduled job {0} not found")]
    NotFound(Uuid),
    #[error("version conflict: expected {expected}, current {current}")]
    VersionConflict { expected: i32, current: i32 },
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
        Some(value) if value.is_object() => {
            for key in ["max_attempts", "backoff_secs"] {
                if let Some(raw) = value.get(key) {
                    let valid = raw
                        .as_i64()
                        .or_else(|| raw.as_u64().and_then(|n| i64::try_from(n).ok()))
                        .is_some_and(|n| n >= 1);
                    if !valid {
                        return Err(validation(
                            "retry_policy",
                            format!("{key} must be a positive integer"),
                        ));
                    }
                }
            }
            Ok(scrub_execution_token(&value))
        }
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

/// Parsed `retry_policy` (`{"max_attempts":n,"backoff_secs":n}`).
/// Missing or invalid fields fall back per-field to the defaults
/// (3 attempts, 60 s); only positive values are accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryPolicy {
    pub max_attempts: i32,
    pub backoff_secs: i64,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_attempts: 3,
            backoff_secs: 60,
        }
    }
}

impl RetryPolicy {
    pub fn parse(value: &Value) -> Self {
        let positive = |key: &str| -> Option<i64> {
            let raw = value.get(key)?;
            let n = raw
                .as_i64()
                .or_else(|| raw.as_u64().and_then(|n| i64::try_from(n).ok()))?;
            (n >= 1).then_some(n)
        };
        let fallback = Self::default();
        Self {
            max_attempts: positive("max_attempts")
                .map(|n| i32::try_from(n).unwrap_or(i32::MAX))
                .unwrap_or(fallback.max_attempts),
            backoff_secs: positive("backoff_secs").unwrap_or(fallback.backoff_secs),
        }
    }

    /// Delay before the next attempt after attempt `failed_attempt`
    /// failed: `backoff_secs * 2^(failed_attempt-1)`, capped at 1 hour.
    pub fn delay_secs_for_attempt(&self, failed_attempt: i32) -> i64 {
        let exponent = failed_attempt.saturating_sub(1).clamp(0, 62) as u32;
        let factor = 1i64.checked_shl(exponent).unwrap_or(i64::MAX);
        self.backoff_secs.saturating_mul(factor).clamp(0, 3600)
    }
}

/// Error codes that may be retried automatically. Confirmed against
/// the codes actually emitted today (`provider_unavailable` /
/// `gateway_timeout` from the gateway port, `worker_shutdown` /
/// `worker_restarted` from the worker, plus the database aliases);
/// everything else — deterministic validation/permission/approval/
/// budget failures and unknown codes — is never retried.
pub fn is_transient_error_code(code: &str) -> bool {
    matches!(
        code,
        "provider_unavailable"
            | "gateway_timeout"
            | "gateway_unavailable"
            | "timeout"
            | "worker_shutdown"
            | "worker_restarted"
            | "database_connection_loss"
            | "database_connection"
            | "database"
    )
}

/// Extract the stable `code` from a structured error object, if any.
pub fn error_code(error: &Value) -> Option<&str> {
    error.get("code").and_then(Value::as_str)
}

/// Stable idempotency key for the (single) task created by a scheduled
/// occurrence, e.g. `schedule:<job_id>:2024-01-01T02:30:00Z` with the
/// occurrence rendered as RFC 3339 UTC. Retries of the same occurrence
/// reuse this key (and the same task); they are tracked as new
/// `job_runs` attempts instead.
pub fn scheduled_task_idempotency_key(job_id: Uuid, scheduled_for: DateTime<Utc>) -> String {
    format!(
        "schedule:{job_id}:{}",
        scheduled_for
            .with_timezone(&Utc)
            .to_rfc3339_opts(SecondsFormat::AutoSi, true)
    )
}

/// One claimed scheduled occurrence: the `job_runs` row and task that
/// the claim created (or found already created on a replay).
#[derive(Debug, Clone, PartialEq)]
pub struct ClaimedScheduledJob {
    pub job_run_id: Uuid,
    pub job_id: Uuid,
    pub task_id: Uuid,
    pub scheduled_for: DateTime<Utc>,
    pub attempt: i32,
    pub created_task: bool,
}

/// One claimed retry: a newly created (or already existing on replay)
/// `job_runs` attempt `attempt` for a previously failed occurrence,
/// with its task transitioned `FAILED|EXPIRED -> READY`.
#[derive(Debug, Clone, PartialEq)]
pub struct ClaimedJobRetry {
    pub job_run_id: Uuid,
    pub previous_job_run_id: Uuid,
    pub job_id: Uuid,
    pub task_id: Uuid,
    pub scheduled_for: DateTime<Utc>,
    pub attempt: i32,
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

/// Reject unknown agent/project ids as field errors before any write
/// (otherwise they would surface as opaque FK database errors).
async fn check_refs_in_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    agent_id: Uuid,
    project_id: Option<Uuid>,
) -> ScheduleResult<()> {
    let agent_exists: Option<Uuid> = sqlx::query_scalar("SELECT id FROM agents WHERE id = $1")
        .bind(agent_id)
        .fetch_optional(&mut **tx)
        .await
        .map_err(db_err)?;
    if agent_exists.is_none() {
        return Err(validation(
            "agent_id",
            format!("agent {agent_id} does not exist"),
        ));
    }
    if let Some(project_id) = project_id {
        let project_exists: Option<Uuid> =
            sqlx::query_scalar("SELECT id FROM projects WHERE id = $1")
                .bind(project_id)
                .fetch_optional(&mut **tx)
                .await
                .map_err(db_err)?;
        if project_exists.is_none() {
            return Err(validation(
                "project_id",
                format!("project {project_id} does not exist"),
            ));
        }
    }
    Ok(())
}

fn validate_fields(fields: JobFields) -> ScheduleResult<(JobFields, CronSchedule)> {
    check_text("name", &fields.name, 120)?;
    check_text("objective", &fields.objective, 8000)?;
    check_window(fields.starts_at, fields.ends_at)?;
    let schedule = CronSchedule::parse(&fields.cron, &fields.timezone)?;
    Ok((fields, schedule))
}

/// EXT-02 scrubbed configuration snapshot of a job (telemetry
/// fields `next_run_at`/`last_run_at`/`last_status` excluded).
fn job_snapshot(job: &ScheduledJob) -> Value {
    sanitize_config_value(&json!({
        "id": job.id,
        "project_id": job.project_id,
        "name": job.name,
        "cron": job.cron,
        "timezone": job.timezone,
        "starts_at": job.starts_at,
        "ends_at": job.ends_at,
        "agent_id": job.agent_id,
        "objective": job.objective,
        "success_criteria": job.success_criteria,
        "budget": job.budget,
        "enabled": job.enabled,
        "misfire_policy": job.misfire_policy,
        "retry_policy": job.retry_policy,
    }))
}

async fn insert_config_version_row(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    job_id: Uuid,
    version: i32,
    snapshot: &Value,
    actor: &str,
) -> ScheduleResult<(Uuid, DateTime<Utc>)> {
    let snapshot = sanitize_config_value(snapshot);
    sqlx::query_as::<_, (Uuid, DateTime<Utc>)>(
        "INSERT INTO config_versions (id, entity_type, entity_id, version, snapshot, actor) \
         VALUES ($1, 'schedule', $2, $3, $4, $5) RETURNING id, created_at",
    )
    .bind(Uuid::now_v7())
    .bind(job_id.to_string())
    .bind(version)
    .bind(&snapshot)
    .bind(actor)
    .fetch_one(&mut **tx)
    .await
    .map_err(db_err)
}

fn versioned_payload(job_id: Uuid, version: i32, actor: &str) -> Value {
    json!({
        "entity_type": "schedule",
        "entity_id": job_id.to_string(),
        "version": version,
        "actor": actor,
    })
}

/// Scrubbed event payload describing the job after a mutation.
fn event_payload(job: &ScheduledJob) -> Value {
    sanitize_config_value(&json!({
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
#[derive(Clone)]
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
        check_refs_in_tx(&mut tx, fields.agent_id, fields.project_id).await?;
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

        insert_config_version_row(
            &mut tx,
            job.id,
            job.version,
            &job_snapshot(&job),
            CONFIG_ACTOR_LOCAL_USER,
        )
        .await?;
        let mut appended = vec![append_event(&mut tx, "schedule.created", &job).await?];
        if expired && fields.enabled {
            appended.push(append_event(&mut tx, "schedule.completed", &job).await?);
        }
        appended.push(
            append_raw_event(
                &mut tx,
                "config.versioned",
                "schedule",
                job.id,
                versioned_payload(job.id, job.version, CONFIG_ACTOR_LOCAL_USER),
            )
            .await?,
        );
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

    /// List jobs newest first, optionally filtered by enabled state and
    /// a case-insensitive name search. Cursor is
    /// `<created_at_rfc3339>|<id>` of the previous page's last item.
    pub async fn list(
        &self,
        limit: i64,
        cursor: Option<String>,
        enabled: Option<bool>,
        search: Option<String>,
    ) -> ScheduleResult<SchedulePage> {
        let limit = limit.clamp(1, 500);
        let mut query = sqlx::QueryBuilder::new(format!(
            "SELECT {SELECT_COLUMNS}, \
             (SELECT status FROM job_runs WHERE job_id = scheduled_jobs.id \
              ORDER BY scheduled_for DESC, id DESC LIMIT 1) AS last_status \
             FROM scheduled_jobs WHERE 1=1"
        ));
        if let Some(enabled) = enabled {
            query.push(" AND enabled = ").push_bind(enabled);
        }
        if let Some(search) = search.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            query.push(" AND name ILIKE ").push_bind(format!(
                "%{}%",
                search.replace('%', "\\%").replace('_', "\\_")
            ));
        }
        if let Some(cursor) = cursor
            && !cursor.trim().is_empty()
        {
            let (ts_raw, id_raw) = cursor
                .trim()
                .split_once('|')
                .ok_or_else(|| validation("cursor", "cursor must be '<created_at>|<id>'"))?;
            let ts: DateTime<Utc> = ts_raw
                .parse()
                .map_err(|_| validation("cursor", "cursor timestamp is invalid"))?;
            let id = Uuid::parse_str(id_raw.trim())
                .map_err(|_| validation("cursor", "cursor id must be a UUID"))?;
            query
                .push(" AND (created_at, id) < (")
                .push_bind(ts)
                .push(", ")
                .push_bind(id)
                .push(")");
        }
        query
            .push(" ORDER BY created_at DESC, id DESC LIMIT ")
            .push_bind(limit + 1);
        let mut items: Vec<ScheduledJob> = query
            .build_query_as()
            .fetch_all(&self.pool)
            .await
            .map_err(db_err)?;
        let next_cursor = if items.len() as i64 > limit {
            items.truncate(limit as usize);
            items
                .last()
                .map(|j| format!("{}|{}", j.created_at.to_rfc3339(), j.id))
        } else {
            None
        };
        Ok(SchedulePage { items, next_cursor })
    }

    /// Delete a job (its runs cascade). Emits `schedule.deleted` in the
    /// same transaction; deleting an unknown id is `NotFound`.
    pub async fn delete(&self, id: Uuid) -> ScheduleResult<()> {
        let mut tx = self.pool.begin().await.map_err(db_err)?;
        let current = lock_job(&mut tx, id).await?;
        // EXT-02: the final configuration snapshot lands before the
        // row goes (history stays readable; the entity is gone).
        let final_version = current.version + 1;
        insert_config_version_row(
            &mut tx,
            id,
            final_version,
            &job_snapshot(&current),
            CONFIG_ACTOR_LOCAL_USER,
        )
        .await?;
        sqlx::query("DELETE FROM scheduled_jobs WHERE id = $1")
            .bind(id)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
        let appended = vec![
            append_event(&mut tx, "schedule.deleted", &current).await?,
            append_raw_event(
                &mut tx,
                "config.versioned",
                "schedule",
                id,
                versioned_payload(id, final_version, CONFIG_ACTOR_LOCAL_USER),
            )
            .await?,
        ];
        tx.commit().await.map_err(db_err)?;
        self.publish(appended);
        Ok(())
    }

    /// Runs of one job, most recently scheduled first. Cursor is
    /// `<scheduled_for_rfc3339>|<id>`.
    pub async fn list_runs(
        &self,
        job_id: Uuid,
        limit: i64,
        cursor: Option<String>,
    ) -> ScheduleResult<JobRunPage> {
        let limit = limit.clamp(1, 500);
        if self.get(job_id).await?.is_none() {
            return Err(ScheduleServiceError::NotFound(job_id));
        }
        let mut query = sqlx::QueryBuilder::new(format!(
            "SELECT {RUN_COLUMNS} FROM job_runs WHERE job_id = "
        ));
        query.push_bind(job_id);
        if let Some(cursor) = cursor
            && !cursor.trim().is_empty()
        {
            let (ts_raw, id_raw) = cursor
                .trim()
                .split_once('|')
                .ok_or_else(|| validation("cursor", "cursor must be '<scheduled_for>|<id>'"))?;
            let ts: DateTime<Utc> = ts_raw
                .parse()
                .map_err(|_| validation("cursor", "cursor timestamp is invalid"))?;
            let id = Uuid::parse_str(id_raw.trim())
                .map_err(|_| validation("cursor", "cursor id must be a UUID"))?;
            query
                .push(" AND (scheduled_for, id) < (")
                .push_bind(ts)
                .push(", ")
                .push_bind(id)
                .push(")");
        }
        query
            .push(" ORDER BY scheduled_for DESC, id DESC LIMIT ")
            .push_bind(limit + 1);
        let mut items: Vec<JobRun> = query
            .build_query_as()
            .fetch_all(&self.pool)
            .await
            .map_err(db_err)?;
        let next_cursor = if items.len() as i64 > limit {
            items.truncate(limit as usize);
            items
                .last()
                .map(|r| format!("{}|{}", r.scheduled_for.to_rfc3339(), r.id))
        } else {
            None
        };
        Ok(JobRunPage { items, next_cursor })
    }

    /// One run of one job; a run belonging to another job is `NotFound`.
    pub async fn get_run(&self, job_id: Uuid, run_id: Uuid) -> ScheduleResult<Option<JobRun>> {
        sqlx::query_as(&format!(
            "SELECT {RUN_COLUMNS} FROM job_runs WHERE id = $1 AND job_id = $2"
        ))
        .bind(run_id)
        .bind(job_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)
    }

    /// Manual "run now" (AUT-05): creates the task (`CREATED`) and its
    /// pending `job_runs` row atomically, updates `last_run_at`, and
    /// deliberately leaves `next_run_at` untouched. The task's
    /// idempotency key is unique per manual invocation, so repeated
    /// run-now clicks each create their own run.
    pub async fn create_manual_run(&self, id: Uuid, now: DateTime<Utc>) -> ScheduleResult<JobRun> {
        let mut tx = self.pool.begin().await.map_err(db_err)?;
        let job = lock_job(&mut tx, id).await?;
        let task_id = Uuid::now_v7();
        let run_id = Uuid::now_v7();
        let key = format!("schedule:{id}:manual:{run_id}");
        insert_scheduled_task(&mut tx, &job, task_id, &key).await?;
        insert_job_run(&mut tx, run_id, id, now, 1, task_id).await?;
        sqlx::query("UPDATE scheduled_jobs SET last_run_at = $2, updated_at = $2 WHERE id = $1")
            .bind(id)
            .bind(now)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
        let updated = fetch(&mut tx, id).await?;
        let mut payload = event_payload(&updated);
        if let Some(object) = payload.as_object_mut() {
            object.insert("scheduled_for".to_owned(), json!(now));
            object.insert("task_id".to_owned(), json!(task_id));
            object.insert("job_run_id".to_owned(), json!(run_id));
            object.insert("attempt".to_owned(), json!(1));
            object.insert("manual".to_owned(), json!(true));
        }
        let appended = vec![
            append_raw_event(
                &mut tx,
                "task.created",
                "task",
                task_id,
                task_created_payload(&job, task_id),
            )
            .await?,
            append_raw_event(&mut tx, "schedule.triggered", "schedule", id, payload).await?,
        ];
        let run: JobRun =
            sqlx::query_as(&format!("SELECT {RUN_COLUMNS} FROM job_runs WHERE id = $1"))
                .bind(run_id)
                .fetch_one(&mut *tx)
                .await
                .map_err(db_err)?;
        tx.commit().await.map_err(db_err)?;
        self.publish(appended);
        Ok(run)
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
        if let Some(expected) = patch.expected_version
            && expected != current.version
        {
            return Err(ScheduleServiceError::VersionConflict {
                expected,
                current: current.version,
            });
        }

        let fields = JobFields {
            project_id: patch.project_id.unwrap_or(current.project_id),
            name: patch.name.unwrap_or(current.name.clone()),
            cron: patch.cron.unwrap_or(current.cron.clone()),
            timezone: patch.timezone.unwrap_or(current.timezone.clone()),
            starts_at: patch.starts_at.unwrap_or(current.starts_at),
            ends_at: patch.ends_at.unwrap_or(current.ends_at),
            agent_id: patch.agent_id.unwrap_or(current.agent_id),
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
        check_refs_in_tx(&mut tx, fields.agent_id, fields.project_id).await?;

        let expired = is_expired(fields.ends_at, now);
        let completed_transition = expired && current.enabled;
        let enabled = fields.enabled && !expired;
        let next_run_at = compute_next(&schedule, &fields, enabled, now);

        let job = update_row(&mut tx, id, &fields, enabled, next_run_at, now).await?;
        insert_config_version_row(
            &mut tx,
            id,
            job.version,
            &job_snapshot(&job),
            CONFIG_ACTOR_LOCAL_USER,
        )
        .await?;

        let mut appended = vec![append_event(&mut tx, "schedule.updated", &job).await?];
        if completed_transition {
            appended.push(append_event(&mut tx, "schedule.completed", &job).await?);
        }
        appended.push(
            append_raw_event(
                &mut tx,
                "config.versioned",
                "schedule",
                id,
                versioned_payload(id, job.version, CONFIG_ACTOR_LOCAL_USER),
            )
            .await?,
        );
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
             version = version + 1, updated_at = $2 WHERE id = $1",
        )
        .bind(id)
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
        let job = fetch(&mut tx, id).await?;
        insert_config_version_row(
            &mut tx,
            id,
            job.version,
            &job_snapshot(&job),
            CONFIG_ACTOR_LOCAL_USER,
        )
        .await?;
        let appended = vec![
            append_event(&mut tx, "schedule.disabled", &job).await?,
            append_raw_event(
                &mut tx,
                "config.versioned",
                "schedule",
                id,
                versioned_payload(id, job.version, CONFIG_ACTOR_LOCAL_USER),
            )
            .await?,
        ];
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
             version = version + 1, updated_at = $3 WHERE id = $1",
        )
        .bind(id)
        .bind(next_run_at)
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
        let job = fetch(&mut tx, id).await?;
        insert_config_version_row(
            &mut tx,
            id,
            job.version,
            &job_snapshot(&job),
            CONFIG_ACTOR_LOCAL_USER,
        )
        .await?;
        let appended = vec![
            append_event(&mut tx, "schedule.enabled", &job).await?,
            append_raw_event(
                &mut tx,
                "config.versioned",
                "schedule",
                id,
                versioned_payload(id, job.version, CONFIG_ACTOR_LOCAL_USER),
            )
            .await?,
        ];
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

    /// Claim due scheduled occurrences (`enabled` and
    /// `next_run_at <= now`, ordered by `next_run_at`, at most 10).
    ///
    /// Due job rows are locked with `FOR UPDATE SKIP LOCKED` in one
    /// transaction, so concurrent workers claim disjoint occurrences.
    /// Per occurrence (under its own savepoint, so one bad job cannot
    /// poison the batch): the `job_runs` row, the `CREATED` task
    /// (idempotency key `schedule:<job_id>:<scheduled_for>`), the
    /// `schedule.triggered` event, and the
    /// `next_run_at`/`last_run_at`/`updated_at` advancement commit or
    /// roll back together. Events are published only after the batch
    /// commits. A replay of an already-created occurrence creates
    /// nothing and preserves the existing `next_run_at`. Occurrences
    /// outside `[starts_at, ends_at)` never fire; an invalid
    /// cron/timezone is logged and skipped without affecting other
    /// due jobs. A misfired backlog (oldest due occurrence more than
    /// the 60s grace old; AUT-06) is handled whole per policy — see
    /// [`crate::misfire`] — advancing strictly past `now`.
    pub async fn claim_due_scheduled(
        &self,
        now: DateTime<Utc>,
        limit: i64,
    ) -> ScheduleResult<Vec<ClaimedScheduledJob>> {
        let limit = limit.clamp(1, 10);
        let mut tx = self.pool.begin().await.map_err(db_err)?;
        let jobs: Vec<ScheduledJob> = sqlx::query_as(&format!(
            "SELECT {SELECT_COLUMNS} FROM scheduled_jobs \
             WHERE enabled AND next_run_at IS NOT NULL AND next_run_at <= $1 \
             ORDER BY next_run_at ASC, id ASC FOR UPDATE SKIP LOCKED LIMIT $2"
        ))
        .bind(now)
        .bind(limit)
        .fetch_all(&mut *tx)
        .await
        .map_err(db_err)?;
        let mut claimed = Vec::new();
        let mut appended_all = Vec::new();
        for (index, job) in jobs.iter().enumerate() {
            let sp = format!("aut02_claim_{index}");
            savepoint(&mut tx, &sp).await?;
            match self.claim_one_scheduled_in_tx(&mut tx, job, now).await {
                Ok((claims, appended)) => {
                    release_savepoint(&mut tx, &sp).await?;
                    claimed.extend(claims);
                    appended_all.extend(appended);
                }
                Err(error) => {
                    rollback_to_savepoint(&mut tx, &sp).await?;
                    release_savepoint(&mut tx, &sp).await?;
                    tracing::warn!(job_id = %job.id, error = %error, "scheduled claim failed; rolling back occurrence");
                }
            }
        }
        tx.commit().await.map_err(db_err)?;
        self.publish(appended_all);
        Ok(claimed)
    }

    async fn claim_one_scheduled_in_tx(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        job: &ScheduledJob,
        now: DateTime<Utc>,
    ) -> ScheduleResult<(Vec<ClaimedScheduledJob>, Vec<AppendedEvent>)> {
        let Some(scheduled_for) = job.next_run_at else {
            return Ok((Vec::new(), Vec::new()));
        };
        let schedule = match CronSchedule::parse(&job.cron, &job.timezone) {
            Ok(schedule) => schedule,
            Err(error) => {
                tracing::warn!(job_id = %job.id, error = %error, "invalid schedule on due job; skipping occurrence");
                return Ok((Vec::new(), Vec::new()));
            }
        };

        let in_window = job.starts_at.is_none_or(|start| scheduled_for >= start)
            && job.ends_at.is_none_or(|end| scheduled_for < end);
        if !in_window {
            let appended = advance_without_firing(tx, job, &schedule, scheduled_for, now).await?;
            return Ok((Vec::new(), appended));
        }

        // AUT-06 misfire backlog: when the oldest due occurrence is
        // past the grace window, handle every due in-window
        // occurrence per policy in this transaction instead of
        // trickling one fire per claim cycle. Within-grace due jobs
        // keep the AUT-02 single-fire path below unchanged.
        let missed = crate::misfire::missed_occurrences(
            &schedule,
            scheduled_for,
            now,
            job.starts_at,
            job.ends_at,
        );
        if missed
            .first()
            .is_some_and(|oldest| crate::misfire::is_misfired(*oldest, now))
        {
            return self
                .claim_misfired_in_tx(tx, job, &schedule, &missed, now)
                .await;
        }

        let key = scheduled_task_idempotency_key(job.id, scheduled_for);
        let existing_task: Option<Uuid> =
            sqlx::query_scalar("SELECT id FROM tasks WHERE idempotency_key = $1")
                .bind(&key)
                .fetch_optional(&mut **tx)
                .await
                .map_err(db_err)?;
        let existing_run: Option<(Uuid, Option<Uuid>)> = sqlx::query_as(
            "SELECT id, task_id FROM job_runs \
             WHERE job_id = $1 AND scheduled_for = $2 AND attempt = 1",
        )
        .bind(job.id)
        .bind(scheduled_for)
        .fetch_optional(&mut **tx)
        .await
        .map_err(db_err)?;

        if existing_task.is_some() || existing_run.is_some() {
            // Post-commit replay (or a partially repaired state):
            // create only the missing side, never duplicate rows or
            // events, and preserve the existing `next_run_at`.
            let (run_id, task_id, created_task, appended) = match (existing_task, existing_run) {
                (Some(task_id), Some((run_id, _))) => (run_id, task_id, false, Vec::new()),
                (Some(task_id), None) => {
                    let run_id = Uuid::now_v7();
                    insert_job_run(tx, run_id, job.id, scheduled_for, 1, task_id).await?;
                    (run_id, task_id, false, Vec::new())
                }
                (None, Some((run_id, _))) => {
                    let task_id = Uuid::now_v7();
                    insert_scheduled_task(tx, job, task_id, &key).await?;
                    sqlx::query("UPDATE job_runs SET task_id = $2 WHERE id = $1")
                        .bind(run_id)
                        .bind(task_id)
                        .execute(&mut **tx)
                        .await
                        .map_err(db_err)?;
                    let appended = vec![
                        append_raw_event(
                            tx,
                            "task.created",
                            "task",
                            task_id,
                            task_created_payload(job, task_id),
                        )
                        .await?,
                    ];
                    (run_id, task_id, true, appended)
                }
                (None, None) => unreachable!("replay branch requires an existing side"),
            };
            return Ok((
                vec![ClaimedScheduledJob {
                    job_run_id: run_id,
                    job_id: job.id,
                    task_id,
                    scheduled_for,
                    attempt: 1,
                    created_task,
                }],
                appended,
            ));
        }

        let task_id = Uuid::now_v7();
        let run_id = Uuid::now_v7();
        insert_scheduled_task(tx, job, task_id, &key).await?;
        insert_job_run(tx, run_id, job.id, scheduled_for, 1, task_id).await?;

        let expired = is_expired(job.ends_at, now);
        let completed_transition = expired && job.enabled;
        let enabled_after = job.enabled && !expired;
        let next_run_at = if enabled_after {
            window_next_run(&schedule, job.starts_at, job.ends_at, scheduled_for)
        } else {
            None
        };
        sqlx::query(
            "UPDATE scheduled_jobs SET enabled = $2, next_run_at = $3, \
             last_run_at = $4, updated_at = $5 WHERE id = $1",
        )
        .bind(job.id)
        .bind(enabled_after)
        .bind(next_run_at)
        .bind(scheduled_for)
        .bind(now)
        .execute(&mut **tx)
        .await
        .map_err(db_err)?;
        let updated_job = fetch(tx, job.id).await?;

        let mut appended = vec![
            append_raw_event(
                tx,
                "task.created",
                "task",
                task_id,
                task_created_payload(job, task_id),
            )
            .await?,
            {
                let mut payload = event_payload(&updated_job);
                if let Some(object) = payload.as_object_mut() {
                    object.insert("scheduled_for".to_owned(), json!(scheduled_for));
                    object.insert("task_id".to_owned(), json!(task_id));
                    object.insert("job_run_id".to_owned(), json!(run_id));
                    object.insert("attempt".to_owned(), json!(1));
                }
                append_raw_event(tx, "schedule.triggered", "schedule", job.id, payload).await?
            },
        ];
        if completed_transition {
            appended.push(append_event(tx, "schedule.completed", &updated_job).await?);
        }
        Ok((
            vec![ClaimedScheduledJob {
                job_run_id: run_id,
                job_id: job.id,
                task_id,
                scheduled_for,
                attempt: 1,
                created_task: true,
            }],
            appended,
        ))
    }

    /// AUT-06 misfire handling for one due job (already row-locked by
    /// the batch `FOR UPDATE SKIP LOCKED` select, under the caller's
    /// per-job savepoint): apply the job's policy to the whole missed
    /// backlog, then advance strictly past `now`. Run occurrences
    /// reuse the AUT-02 idempotent task/run creation per occurrence
    /// (existing sides are repaired/reused, never duplicated, and a
    /// completed run is never overwritten); skipped occurrences get
    /// a `skipped` run row preserving their `scheduled_for`, unless
    /// a run/task already exists for them (replay), which is left
    /// untouched. `schedule.triggered` fires per freshly created
    /// occurrence; `schedule.completed` fires once when the window
    /// end has passed.
    async fn claim_misfired_in_tx(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        job: &ScheduledJob,
        schedule: &CronSchedule,
        missed: &[DateTime<Utc>],
        now: DateTime<Utc>,
    ) -> ScheduleResult<(Vec<ClaimedScheduledJob>, Vec<AppendedEvent>)> {
        let policy = crate::misfire::MisfirePolicy::parse(&job.misfire_policy)
            .unwrap_or(crate::misfire::MisfirePolicy::Skip);
        let plan =
            crate::misfire::plan_misfire(policy, missed, crate::misfire::max_catch_up_from_env());

        let mut claimed: Vec<ClaimedScheduledJob> = Vec::new();
        let mut fresh: Vec<ClaimedScheduledJob> = Vec::new();
        let mut appended: Vec<AppendedEvent> = Vec::new();

        for occurrence in &plan.run {
            let (claim, task_created, was_fresh) =
                ensure_scheduled_occurrence(tx, job, *occurrence).await?;
            if task_created {
                appended.push(
                    append_raw_event(
                        tx,
                        "task.created",
                        "task",
                        claim.task_id,
                        task_created_payload(job, claim.task_id),
                    )
                    .await?,
                );
            }
            if was_fresh {
                fresh.push(claim.clone());
            }
            claimed.push(claim);
        }
        for occurrence in &plan.skipped {
            insert_misfired_skipped(tx, job, *occurrence, now).await?;
        }

        let expired = is_expired(job.ends_at, now);
        let completed_transition = expired && job.enabled;
        let enabled_after = job.enabled && !expired;
        let next_run_at = if enabled_after {
            window_next_run(schedule, job.starts_at, job.ends_at, now)
        } else {
            None
        };
        let last_run_at = claimed.last().map(|c| c.scheduled_for).or(job.last_run_at);
        sqlx::query(
            "UPDATE scheduled_jobs SET enabled = $2, next_run_at = $3, \
             last_run_at = $4, updated_at = $5 WHERE id = $1",
        )
        .bind(job.id)
        .bind(enabled_after)
        .bind(next_run_at)
        .bind(last_run_at)
        .bind(now)
        .execute(&mut **tx)
        .await
        .map_err(db_err)?;
        let updated_job = fetch(tx, job.id).await?;

        for occurrence_claim in &fresh {
            let mut payload = event_payload(&updated_job);
            if let Some(object) = payload.as_object_mut() {
                object.insert(
                    "scheduled_for".to_owned(),
                    json!(occurrence_claim.scheduled_for),
                );
                object.insert("task_id".to_owned(), json!(occurrence_claim.task_id));
                object.insert("job_run_id".to_owned(), json!(occurrence_claim.job_run_id));
                object.insert("attempt".to_owned(), json!(1));
            }
            appended.push(
                append_raw_event(tx, "schedule.triggered", "schedule", job.id, payload).await?,
            );
        }
        if completed_transition {
            appended.push(append_event(tx, "schedule.completed", &updated_job).await?);
        }

        Ok((claimed, appended))
    }

    /// Claim due failed runs for retry (`status = 'failed'` and
    /// `next_attempt_at <= now`, oldest first). Due rows are locked
    /// with `FOR UPDATE SKIP LOCKED` in one transaction, so
    /// concurrent workers claim disjoint runs. Per run (under its own
    /// savepoint): create the attempt N+1 `job_runs` row (same task,
    /// same `scheduled_for`), consume the previous row's due time,
    /// and transition the task `FAILED|EXPIRED -> READY` with its
    /// `task.status_changed` event — all atomically. Deterministic
    /// errors and exhausted attempts are never claimed; their due
    /// time is cleared so they cannot poison later claim cycles.
    /// Execution/tool-call history of earlier attempts is untouched.
    pub async fn claim_due_retries(
        &self,
        now: DateTime<Utc>,
        limit: i64,
    ) -> ScheduleResult<Vec<ClaimedJobRetry>> {
        let limit = limit.clamp(1, 100);
        let mut tx = self.pool.begin().await.map_err(db_err)?;
        let previous_runs: Vec<JobRun> = sqlx::query_as(
            "SELECT id, job_id, task_id, scheduled_for, status, attempt, \
             next_attempt_at, started_at, ended_at, error \
             FROM job_runs \
             WHERE status = 'failed' AND next_attempt_at IS NOT NULL \
               AND next_attempt_at <= $1 \
             ORDER BY next_attempt_at ASC, id ASC FOR UPDATE SKIP LOCKED LIMIT $2",
        )
        .bind(now)
        .bind(limit)
        .fetch_all(&mut *tx)
        .await
        .map_err(db_err)?;
        let mut claimed = Vec::new();
        let mut appended_all = Vec::new();
        for (index, previous) in previous_runs.iter().enumerate() {
            let sp = format!("aut02_retry_{index}");
            savepoint(&mut tx, &sp).await?;
            match self.claim_one_retry_in_tx(&mut tx, previous).await {
                Ok((claim, appended)) => {
                    release_savepoint(&mut tx, &sp).await?;
                    if let Some(claim) = claim {
                        claimed.push(claim);
                    }
                    appended_all.extend(appended);
                }
                Err(error) => {
                    rollback_to_savepoint(&mut tx, &sp).await?;
                    release_savepoint(&mut tx, &sp).await?;
                    tracing::warn!(job_run_id = %previous.id, error = %error, "retry claim failed; rolling back run");
                }
            }
        }
        tx.commit().await.map_err(db_err)?;
        self.publish(appended_all);
        Ok(claimed)
    }

    async fn claim_one_retry_in_tx(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        previous: &JobRun,
    ) -> ScheduleResult<(Option<ClaimedJobRetry>, Vec<AppendedEvent>)> {
        let policy_value: Option<Value> =
            sqlx::query_scalar("SELECT retry_policy FROM scheduled_jobs WHERE id = $1 FOR UPDATE")
                .bind(previous.job_id)
                .fetch_optional(&mut **tx)
                .await
                .map_err(db_err)?;
        let Some(policy_value) = policy_value else {
            clear_next_attempt(tx, previous.id).await?;
            return Ok((None, Vec::new()));
        };
        let policy = RetryPolicy::parse(&policy_value);

        let Some(task_id) = previous.task_id else {
            clear_next_attempt(tx, previous.id).await?;
            return Ok((None, Vec::new()));
        };
        let code = previous.error.as_ref().and_then(error_code);
        let claimable =
            previous.attempt < policy.max_attempts && code.is_some_and(is_transient_error_code);
        let Some(next_attempt) = previous.attempt.checked_add(1) else {
            clear_next_attempt(tx, previous.id).await?;
            return Ok((None, Vec::new()));
        };
        if !claimable {
            clear_next_attempt(tx, previous.id).await?;
            return Ok((None, Vec::new()));
        }

        let existing_next: Option<Uuid> = sqlx::query_scalar(
            "SELECT id FROM job_runs WHERE job_id = $1 AND scheduled_for = $2 AND attempt = $3",
        )
        .bind(previous.job_id)
        .bind(previous.scheduled_for)
        .bind(next_attempt)
        .fetch_optional(&mut **tx)
        .await
        .map_err(db_err)?;

        let task_row: Option<(String, i32, Uuid, Option<Uuid>)> = sqlx::query_as(
            "SELECT status, version, agent_id, project_id FROM tasks WHERE id = $1 FOR UPDATE",
        )
        .bind(task_id)
        .fetch_optional(&mut **tx)
        .await
        .map_err(db_err)?;
        let Some((task_status, version, agent_id, project_id)) = task_row else {
            clear_next_attempt(tx, previous.id).await?;
            return Ok((None, Vec::new()));
        };
        let retryable_task = task_status == "FAILED" || task_status == "EXPIRED";

        let run_id = match existing_next {
            Some(run_id) => run_id,
            None => {
                if !retryable_task {
                    clear_next_attempt(tx, previous.id).await?;
                    return Ok((None, Vec::new()));
                }
                let run_id = Uuid::now_v7();
                insert_job_run(
                    tx,
                    run_id,
                    previous.job_id,
                    previous.scheduled_for,
                    next_attempt,
                    task_id,
                )
                .await?;
                run_id
            }
        };

        clear_next_attempt(tx, previous.id).await?;
        let mut appended = Vec::new();
        if retryable_task {
            let new_version = version + 1;
            sqlx::query(
                "UPDATE tasks SET status = 'READY', version = $2, error = NULL, \
                 ended_at = NULL WHERE id = $1",
            )
            .bind(task_id)
            .bind(new_version)
            .execute(&mut **tx)
            .await
            .map_err(db_err)?;
            appended.push(
                append_raw_event(
                    tx,
                    "task.status_changed",
                    "task",
                    task_id,
                    json!({
                        "id": task_id,
                        "task_id": task_id,
                        "from": task_status,
                        "to": "READY",
                        "version": new_version,
                        "detail": {"retry": true},
                        "agent_id": agent_id,
                        "project_id": project_id,
                    }),
                )
                .await?,
            );
        }
        Ok((
            Some(ClaimedJobRetry {
                job_run_id: run_id,
                previous_job_run_id: previous.id,
                job_id: previous.job_id,
                task_id,
                scheduled_for: previous.scheduled_for,
                attempt: next_attempt,
            }),
            appended,
        ))
    }

    /// Mark the pending `job_runs` row for `task_id` as running at
    /// `now`. Returns `false` for non-scheduled tasks (no pending row).
    pub async fn mark_job_run_started(
        &self,
        task_id: Uuid,
        now: DateTime<Utc>,
    ) -> ScheduleResult<bool> {
        let mut tx = self.pool.begin().await.map_err(db_err)?;
        let run: Option<Uuid> = sqlx::query_scalar(
            "SELECT id FROM job_runs WHERE task_id = $1 AND status = 'pending' \
             ORDER BY attempt ASC LIMIT 1 FOR UPDATE",
        )
        .bind(task_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_err)?;
        let Some(run_id) = run else {
            return Ok(false);
        };
        sqlx::query(
            "UPDATE job_runs SET status = 'running', started_at = $2, ended_at = NULL, \
             error = NULL, next_attempt_at = NULL WHERE id = $1",
        )
        .bind(run_id)
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
        tx.commit().await.map_err(db_err)?;
        Ok(true)
    }

    /// Sync the in-flight `job_runs` row for `task_id` (the pending or
    /// running attempt, highest attempt first) from the task's current
    /// persisted status/error: `COMPLETED -> succeeded`,
    /// `FAILED -> failed` (with a backoff due time only for transient
    /// errors with attempts remaining), `CANCELLED -> cancelled`,
    /// `EXPIRED -> skipped`, anything else stays `running`. Returns
    /// `false` when the task has no in-flight scheduled run.
    pub async fn sync_job_run_outcome(
        &self,
        task_id: Uuid,
        now: DateTime<Utc>,
    ) -> ScheduleResult<bool> {
        let mut tx = self.pool.begin().await.map_err(db_err)?;
        let run: Option<(Uuid, Uuid, i32)> = sqlx::query_as(
            "SELECT id, job_id, attempt FROM job_runs \
             WHERE task_id = $1 AND status IN ('pending', 'running') \
             ORDER BY attempt DESC LIMIT 1 FOR UPDATE",
        )
        .bind(task_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_err)?;
        let Some((run_id, job_id, attempt)) = run else {
            return Ok(false);
        };
        let task: Option<(String, Option<Value>)> =
            sqlx::query_as("SELECT status, error FROM tasks WHERE id = $1 FOR UPDATE")
                .bind(task_id)
                .fetch_optional(&mut *tx)
                .await
                .map_err(db_err)?;
        let Some((task_status, task_error)) = task else {
            return Ok(false);
        };
        let policy_value: Option<Value> =
            sqlx::query_scalar("SELECT retry_policy FROM scheduled_jobs WHERE id = $1 FOR UPDATE")
                .bind(job_id)
                .fetch_optional(&mut *tx)
                .await
                .map_err(db_err)?;
        let Some(policy_value) = policy_value else {
            return Ok(false);
        };
        let policy = RetryPolicy::parse(&policy_value);
        apply_job_run_outcome(
            &mut tx,
            run_id,
            &task_status,
            &task_error,
            attempt,
            policy,
            now,
        )
        .await?;
        tx.commit().await.map_err(db_err)?;
        Ok(true)
    }

    /// Sweep: sync every in-flight (`pending`/`running`) `job_runs`
    /// row whose task already reached a terminal outcome — e.g. a
    /// stale `RUNNING` task marked failed by worker-restart recovery,
    /// or a crash between the task transition and its outcome sync.
    /// Returns how many runs were synced.
    pub async fn sync_terminal_job_runs(
        &self,
        now: DateTime<Utc>,
        limit: i64,
    ) -> ScheduleResult<usize> {
        let limit = limit.clamp(1, 100);
        let task_ids: Vec<Uuid> = sqlx::query_scalar(
            "SELECT DISTINCT jr.task_id FROM job_runs jr \
             JOIN tasks t ON t.id = jr.task_id \
             WHERE jr.status IN ('pending', 'running') \
               AND t.status IN ('COMPLETED', 'FAILED', 'CANCELLED', 'EXPIRED') \
             ORDER BY jr.task_id LIMIT $1",
        )
        .bind(limit)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        let mut synced = 0usize;
        for task_id in task_ids {
            if self.sync_job_run_outcome(task_id, now).await? {
                synced += 1;
            }
        }
        Ok(synced)
    }

    fn publish(&self, appended: Vec<AppendedEvent>) {
        for event in appended {
            self.bus.publish(&event.envelope);
        }
    }
}

/// Advance a due job whose `next_run_at` falls outside its
/// `[starts_at, ends_at)` window without firing: recompute the
/// next in-window occurrence strictly after `scheduled_for`, or
/// complete the job when `now` is past `ends_at` (exactly once,
/// mirroring `advance_after_fire`).
async fn advance_without_firing(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    job: &ScheduledJob,
    schedule: &CronSchedule,
    scheduled_for: DateTime<Utc>,
    now: DateTime<Utc>,
) -> ScheduleResult<Vec<AppendedEvent>> {
    let expired = is_expired(job.ends_at, now);
    let completed_transition = expired && job.enabled;
    let enabled_after = job.enabled && !expired;
    // `window_next_run` is strictly after `scheduled_for` inside
    // the window, and yields the first in-window occurrence when
    // `scheduled_for` predates `starts_at`.
    let next_run_at = if enabled_after {
        window_next_run(schedule, job.starts_at, job.ends_at, scheduled_for)
    } else {
        None
    };
    sqlx::query(
        "UPDATE scheduled_jobs SET enabled = $2, next_run_at = $3, updated_at = $4 \
         WHERE id = $1",
    )
    .bind(job.id)
    .bind(enabled_after)
    .bind(next_run_at)
    .bind(now)
    .execute(&mut **tx)
    .await
    .map_err(db_err)?;
    let mut appended = Vec::new();
    if completed_transition {
        let updated_job = fetch(tx, job.id).await?;
        appended.push(append_event(tx, "schedule.completed", &updated_job).await?);
    }
    Ok(appended)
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
        "UPDATE scheduled_jobs SET project_id = $2, agent_id = $3, name = $4, \
         cron = $5, timezone = $6, starts_at = $7, ends_at = $8, objective = $9, \
         success_criteria = $10, budget = $11, enabled = $12, next_run_at = $13, \
         misfire_policy = $14, retry_policy = $15, version = version + 1, \
         updated_at = $16 WHERE id = $1 \
         RETURNING {SELECT_COLUMNS}"
    ))
    .bind(id)
    .bind(fields.project_id)
    .bind(fields.agent_id)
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
    append_raw_event(tx, event_type, "schedule", job.id, event_payload(job)).await
}

/// Append an arbitrary event inside the caller's transaction; the
/// caller publishes the returned envelope only after commit.
async fn append_raw_event(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    event_type: &str,
    aggregate_type: &str,
    aggregate_id: Uuid,
    payload: Value,
) -> ScheduleResult<AppendedEvent> {
    let event_id = Uuid::now_v7();
    let row = sqlx::query_as::<_, (i64, DateTime<Utc>)>(
        "INSERT INTO events (id, type, aggregate_type, aggregate_id, payload) \
         VALUES ($1, $2, $3, $4, $5) RETURNING seq, created_at",
    )
    .bind(event_id)
    .bind(event_type)
    .bind(aggregate_type)
    .bind(aggregate_id)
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
                r#type: aggregate_type.to_owned(),
                id: aggregate_id,
            },
            data: payload,
        },
    })
}

/// `task.created` payload mirroring the task repository's shape.
fn task_created_payload(job: &ScheduledJob, task_id: Uuid) -> Value {
    json!({
        "id": task_id,
        "task_id": task_id,
        "from": Value::Null,
        "to": "CREATED",
        "version": 1,
        "detail": {},
        "agent_id": job.agent_id,
        "project_id": job.project_id,
    })
}

async fn insert_scheduled_task(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    job: &ScheduledJob,
    task_id: Uuid,
    idempotency_key: &str,
) -> ScheduleResult<()> {
    sqlx::query(
        "INSERT INTO tasks (id, project_id, agent_id, parent_task_id, objective, \
         success_criteria, plan, status, priority, budget, usage, version, idempotency_key) \
         VALUES ($1, $2, $3, NULL, $4, $5, NULL, 'CREATED', 0, $6, '{}'::jsonb, 1, $7)",
    )
    .bind(task_id)
    .bind(job.project_id)
    .bind(job.agent_id)
    .bind(&job.objective)
    .bind(&job.success_criteria)
    .bind(&job.budget)
    .bind(idempotency_key)
    .execute(&mut **tx)
    .await
    .map_err(db_err)?;
    Ok(())
}

async fn clear_next_attempt(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    run_id: Uuid,
) -> ScheduleResult<()> {
    sqlx::query("UPDATE job_runs SET next_attempt_at = NULL WHERE id = $1")
        .bind(run_id)
        .execute(&mut **tx)
        .await
        .map_err(db_err)?;
    Ok(())
}

/// Map a task's persisted status/error onto its `job_runs` row (see
/// [`PgScheduleRepository::sync_job_run_outcome`]). `started_at` is
/// preserved when already set and filled from `now` otherwise.
#[allow(clippy::too_many_arguments)]
async fn apply_job_run_outcome(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    run_id: Uuid,
    task_status: &str,
    task_error: &Option<Value>,
    attempt: i32,
    policy: RetryPolicy,
    now: DateTime<Utc>,
) -> ScheduleResult<()> {
    let code = task_error.as_ref().and_then(error_code);
    struct Outcome {
        status: &'static str,
        error: Option<Value>,
        next_attempt_at: Option<DateTime<Utc>>,
        ended_at: Option<DateTime<Utc>>,
    }
    let outcome = match task_status {
        "COMPLETED" => Outcome {
            status: "succeeded",
            error: None,
            next_attempt_at: None,
            ended_at: Some(now),
        },
        "FAILED" => {
            let error = task_error
                .clone()
                .unwrap_or_else(|| json!({"code": "task_failed", "message": "task failed"}));
            let next_attempt_at =
                if attempt < policy.max_attempts && code.is_some_and(is_transient_error_code) {
                    let delay = policy.delay_secs_for_attempt(attempt);
                    now.checked_add_signed(chrono::Duration::seconds(delay))
                } else {
                    None
                };
            Outcome {
                status: "failed",
                error: Some(error),
                next_attempt_at,
                ended_at: Some(now),
            }
        }
        "CANCELLED" => {
            let error = task_error
                .clone()
                .unwrap_or_else(|| json!({"code": "cancelled", "message": "execution cancelled"}));
            Outcome {
                status: "cancelled",
                error: Some(error),
                next_attempt_at: None,
                ended_at: Some(now),
            }
        }
        "EXPIRED" => Outcome {
            status: "skipped",
            error: task_error.clone(),
            next_attempt_at: None,
            ended_at: Some(now),
        },
        _ => Outcome {
            status: "running",
            error: None,
            next_attempt_at: None,
            ended_at: None,
        },
    };
    sqlx::query(
        "UPDATE job_runs SET status = $2, error = $3, next_attempt_at = $4, \
         ended_at = $5, started_at = COALESCE(started_at, $6) WHERE id = $1",
    )
    .bind(run_id)
    .bind(outcome.status)
    .bind(&outcome.error)
    .bind(outcome.next_attempt_at)
    .bind(outcome.ended_at)
    .bind(now)
    .execute(&mut **tx)
    .await
    .map_err(db_err)?;
    Ok(())
}

async fn savepoint(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    name: &str,
) -> ScheduleResult<()> {
    sqlx::query(&format!("SAVEPOINT {name}"))
        .execute(&mut **tx)
        .await
        .map_err(db_err)?;
    Ok(())
}

async fn rollback_to_savepoint(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    name: &str,
) -> ScheduleResult<()> {
    sqlx::query(&format!("ROLLBACK TO SAVEPOINT {name}"))
        .execute(&mut **tx)
        .await
        .map_err(db_err)?;
    Ok(())
}

async fn release_savepoint(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    name: &str,
) -> ScheduleResult<()> {
    sqlx::query(&format!("RELEASE SAVEPOINT {name}"))
        .execute(&mut **tx)
        .await
        .map_err(db_err)?;
    Ok(())
}

/// Idempotently ensure the attempt-1 task + run for one schedulable
/// occurrence (AUT-06 misfire path; mirrors the AUT-02 single-fire
/// creation/replay rules per occurrence). Returns the claim, whether
/// a task was newly created, and whether both sides were freshly
/// created (the only case that emits `schedule.triggered`).
async fn ensure_scheduled_occurrence(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    job: &ScheduledJob,
    scheduled_for: DateTime<Utc>,
) -> ScheduleResult<(ClaimedScheduledJob, bool, bool)> {
    let key = scheduled_task_idempotency_key(job.id, scheduled_for);
    let existing_task: Option<Uuid> =
        sqlx::query_scalar("SELECT id FROM tasks WHERE idempotency_key = $1")
            .bind(&key)
            .fetch_optional(&mut **tx)
            .await
            .map_err(db_err)?;
    let existing_run: Option<(Uuid, Option<Uuid>)> = sqlx::query_as(
        "SELECT id, task_id FROM job_runs \
         WHERE job_id = $1 AND scheduled_for = $2 AND attempt = 1",
    )
    .bind(job.id)
    .bind(scheduled_for)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db_err)?;

    let (run_id, task_id, created_task, fresh) = match (existing_task, existing_run) {
        (Some(task_id), Some((run_id, _))) => (run_id, task_id, false, false),
        (Some(task_id), None) => {
            let run_id = Uuid::now_v7();
            insert_job_run(tx, run_id, job.id, scheduled_for, 1, task_id).await?;
            (run_id, task_id, false, false)
        }
        (None, Some((run_id, _))) => {
            let task_id = Uuid::now_v7();
            insert_scheduled_task(tx, job, task_id, &key).await?;
            sqlx::query("UPDATE job_runs SET task_id = $2 WHERE id = $1")
                .bind(run_id)
                .bind(task_id)
                .execute(&mut **tx)
                .await
                .map_err(db_err)?;
            (run_id, task_id, true, false)
        }
        (None, None) => {
            let task_id = Uuid::now_v7();
            let run_id = Uuid::now_v7();
            insert_scheduled_task(tx, job, task_id, &key).await?;
            insert_job_run(tx, run_id, job.id, scheduled_for, 1, task_id).await?;
            (run_id, task_id, true, true)
        }
    };
    Ok((
        ClaimedScheduledJob {
            job_run_id: run_id,
            job_id: job.id,
            task_id,
            scheduled_for,
            attempt: 1,
            created_task,
        },
        created_task,
        fresh,
    ))
}

/// Record one misfired occurrence as `skipped` (AUT-06), preserving
/// its `scheduled_for` evidence. Replay-safe: an existing run row
/// (any status — e.g. an already-completed occurrence) is left
/// untouched, and a lone existing task is repaired with its pending
/// run instead of being orphaned by a skipped row.
async fn insert_misfired_skipped(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    job: &ScheduledJob,
    scheduled_for: DateTime<Utc>,
    now: DateTime<Utc>,
) -> ScheduleResult<()> {
    let existing_run: Option<Uuid> = sqlx::query_scalar(
        "SELECT id FROM job_runs WHERE job_id = $1 AND scheduled_for = $2 AND attempt = 1",
    )
    .bind(job.id)
    .bind(scheduled_for)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db_err)?;
    if existing_run.is_some() {
        return Ok(());
    }
    let key = scheduled_task_idempotency_key(job.id, scheduled_for);
    let existing_task: Option<Uuid> =
        sqlx::query_scalar("SELECT id FROM tasks WHERE idempotency_key = $1")
            .bind(&key)
            .fetch_optional(&mut **tx)
            .await
            .map_err(db_err)?;
    if let Some(task_id) = existing_task {
        let run_id = Uuid::now_v7();
        insert_job_run(tx, run_id, job.id, scheduled_for, 1, task_id).await?;
        return Ok(());
    }
    let run_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO job_runs (id, job_id, task_id, scheduled_for, status, attempt, ended_at, error) \
         VALUES ($1, $2, NULL, $3, 'skipped', 1, $4, $5)",
    )
    .bind(run_id)
    .bind(job.id)
    .bind(scheduled_for)
    .bind(now)
    .bind(json!({
        "code": "misfire_skipped",
        "message": "occurrence skipped by misfire policy",
    }))
    .execute(&mut **tx)
    .await
    .map_err(db_err)?;
    Ok(())
}

async fn insert_job_run(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    run_id: Uuid,
    job_id: Uuid,
    scheduled_for: DateTime<Utc>,
    attempt: i32,
    task_id: Uuid,
) -> ScheduleResult<()> {
    sqlx::query(
        "INSERT INTO job_runs (id, job_id, task_id, scheduled_for, status, attempt) \
         VALUES ($1, $2, $3, $4, 'pending', $5)",
    )
    .bind(run_id)
    .bind(job_id)
    .bind(task_id)
    .bind(scheduled_for)
    .bind(attempt)
    .execute(&mut **tx)
    .await
    .map_err(db_err)?;
    Ok(())
}

fn db_err(error: sqlx::Error) -> ScheduleServiceError {
    ScheduleServiceError::Database(error.to_string())
}

fn map_restore_error(error: ScheduleServiceError) -> ConfigRepoError {
    match error {
        ScheduleServiceError::Validation { field, message } => {
            ConfigRepoError::Validation { field, message }
        }
        ScheduleServiceError::NotFound(_) => ConfigRepoError::NotFound,
        ScheduleServiceError::VersionConflict { expected, current } => {
            ConfigRepoError::VersionConflict { expected, current }
        }
        ScheduleServiceError::Database(message) => ConfigRepoError::Database(message),
    }
}

fn restore_validation(field: &str, message: impl Into<String>) -> ConfigRepoError {
    ConfigRepoError::Validation {
        field: field.to_owned(),
        message: message.into(),
    }
}

fn snapshot_required_string<'a>(
    snapshot: &'a Value,
    key: &str,
) -> Result<&'a str, ConfigRepoError> {
    snapshot.get(key).and_then(Value::as_str).ok_or_else(|| {
        restore_validation("snapshot", format!("snapshot is missing a string '{key}'"))
    })
}

fn snapshot_optional_uuid(snapshot: &Value, key: &str) -> Result<Option<Uuid>, ConfigRepoError> {
    match snapshot.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Uuid::parse_str(text.trim())
            .map(Some)
            .map_err(|_| restore_validation(key, format!("invalid {key} '{text}'"))),
        Some(_) => Err(restore_validation(
            "snapshot",
            format!("snapshot '{key}' must be a string or null"),
        )),
    }
}

fn snapshot_optional_datetime(
    snapshot: &Value,
    key: &str,
) -> Result<Option<DateTime<Utc>>, ConfigRepoError> {
    match snapshot.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => text
            .trim()
            .parse::<DateTime<Utc>>()
            .map(Some)
            .map_err(|_| restore_validation(key, format!("invalid {key} '{text}'"))),
        Some(_) => Err(restore_validation(
            "snapshot",
            format!("snapshot '{key}' must be a string or null"),
        )),
    }
}

/// EXT-02 schedule rollback: apply a stored snapshot atomically
/// (row lock + expected-version check + cron/window validation +
/// `next_run_at` recomputation + version bump + config append).
#[async_trait]
impl ScheduleConfigRestore for PgScheduleRepository {
    async fn restore_schedule(
        &self,
        id: Uuid,
        target_version: i32,
        snapshot: &Value,
        expected_version: i32,
        actor: &str,
    ) -> Result<ConfigVersion, ConfigRepoError> {
        let snapshot = sanitize_config_value(snapshot);
        let now = Utc::now();
        let run = async move {
            let mut tx = self.pool.begin().await.map_err(db_err)?;
            let current = lock_job(&mut tx, id).await?;
            if current.version != expected_version {
                return Err(ScheduleServiceError::VersionConflict {
                    expected: expected_version,
                    current: current.version,
                });
            }
            let agent_id = snapshot_required_string(&snapshot, "agent_id")
                .map_err(|error| match error {
                    ConfigRepoError::Validation { field, message } => {
                        ScheduleServiceError::Validation { field, message }
                    }
                    other => ScheduleServiceError::Database(other.to_string()),
                })
                .and_then(|text| {
                    Uuid::parse_str(text.trim()).map_err(|_| ScheduleServiceError::Validation {
                        field: "agent_id".to_owned(),
                        message: format!("invalid agent_id '{text}'"),
                    })
                })?;
            let project_id =
                snapshot_optional_uuid(&snapshot, "project_id").map_err(|error| match error {
                    ConfigRepoError::Validation { field, message } => {
                        ScheduleServiceError::Validation { field, message }
                    }
                    other => ScheduleServiceError::Database(other.to_string()),
                })?;
            let starts_at = snapshot_optional_datetime(&snapshot, "starts_at").map_err(
                |error| match error {
                    ConfigRepoError::Validation { field, message } => {
                        ScheduleServiceError::Validation { field, message }
                    }
                    other => ScheduleServiceError::Database(other.to_string()),
                },
            )?;
            let ends_at =
                snapshot_optional_datetime(&snapshot, "ends_at").map_err(|error| match error {
                    ConfigRepoError::Validation { field, message } => {
                        ScheduleServiceError::Validation { field, message }
                    }
                    other => ScheduleServiceError::Database(other.to_string()),
                })?;
            let required = |key: &str| {
                snapshot_required_string(&snapshot, key).map_err(|error| match error {
                    ConfigRepoError::Validation { field, message } => {
                        ScheduleServiceError::Validation { field, message }
                    }
                    other => ScheduleServiceError::Database(other.to_string()),
                })
            };
            let fields = JobFields {
                project_id,
                name: required("name")?.to_owned(),
                cron: required("cron")?.to_owned(),
                timezone: required("timezone")?.to_owned(),
                starts_at,
                ends_at,
                agent_id,
                objective: required("objective")?.to_owned(),
                success_criteria: snapshot
                    .get("success_criteria")
                    .cloned()
                    .unwrap_or_else(|| json!({})),
                budget: snapshot.get("budget").cloned().unwrap_or_else(|| json!({})),
                enabled: snapshot
                    .get("enabled")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                misfire_policy: resolve_misfire_policy(
                    snapshot.get("misfire_policy").and_then(Value::as_str),
                )?,
                retry_policy: resolve_retry_policy(snapshot.get("retry_policy").cloned())?,
            };
            let (fields, schedule) = validate_fields(fields)?;
            check_refs_in_tx(&mut tx, fields.agent_id, fields.project_id).await?;

            let expired = is_expired(fields.ends_at, now);
            let enabled = fields.enabled && !expired;
            let next_run_at = compute_next(&schedule, &fields, enabled, now);
            let job = update_row(&mut tx, id, &fields, enabled, next_run_at, now).await?;
            let applied = job_snapshot(&job);
            let (row_id, created_at) =
                insert_config_version_row(&mut tx, id, job.version, &applied, actor).await?;

            let mut appended = vec![append_event(&mut tx, "schedule.updated", &job).await?];
            appended.push(
                append_raw_event(
                    &mut tx,
                    "config.rollback",
                    "schedule",
                    id,
                    json!({
                        "entity_type": "schedule",
                        "entity_id": id.to_string(),
                        "version": job.version,
                        "restored_from": target_version,
                        "actor": actor,
                    }),
                )
                .await?,
            );
            appended.push(
                append_raw_event(
                    &mut tx,
                    "config.versioned",
                    "schedule",
                    id,
                    versioned_payload(id, job.version, actor),
                )
                .await?,
            );
            tx.commit().await.map_err(db_err)?;
            self.publish(appended);
            Ok(ConfigVersion {
                id: row_id,
                entity_type: "schedule".to_owned(),
                entity_id: id.to_string(),
                version: job.version,
                snapshot: applied,
                actor: actor.to_owned(),
                created_at,
            })
        };
        run.await.map_err(map_restore_error)
    }
}
