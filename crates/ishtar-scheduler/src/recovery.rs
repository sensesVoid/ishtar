//! AUT-06 worker-startup recovery: heartbeat-gated stale-RUNNING
//! recovery, plus the re-arm/reconcile contracts the worker drives
//! immediately afterwards (existing AUT-02/AUT-03 mechanisms).
//!
//! [`PgRecoveryRepository::recover_on_startup`] runs before claiming:
//!
//! 1. It refreshes this worker's own heartbeat row to live/`ok`
//!    (preserving an existing row's `started_at`), so readiness sees
//!    the new worker even if it reuses an id whose row went stale.
//! 2. If any *other* worker heartbeat is live (fresh within
//!    [`HEARTBEAT_FRESH_SECS`], status not `stopping`), that worker
//!    may own the `RUNNING` work, so recovery touches nothing. This
//!    is the multi-worker-safe refinement of AUT-02's unconditional
//!    `recover_worker_restarted`, which remains available unchanged.
//! 3. With no live peer, every `RUNNING` task is stale: it is failed
//!    `worker_restarted` (version + 1, `ended_at = now`, the same
//!    error object and `task.status_changed`/`task.failed` events as
//!    the task repository's transition) and its `RUNNING` executions
//!    are marked `INTERRUPTED` with the same error. Terminal tasks
//!    and `WAITING_APPROVAL` tasks are never touched — waiting
//!    approvals belong to the API's F1 restart recovery
//!    (`approval_expired`), which the workflow reconciler then
//!    observes. No processes are killed and nothing is reset to
//!    `CREATED`, so a single local worker restart recovers exactly
//!    as before; scheduled runs are re-armed afterwards by
//!    `sync_terminal_job_runs` + `claim_due_retries` (transient
//!    `worker_restarted` only, attempts remaining only).
//!
//! The whole check runs in one transaction under task row locks, so
//! concurrent startups recover each stale task exactly once and a
//! replayed startup is a no-op.

use chrono::{DateTime, Utc};
use ishtar_events::EventBus;
use ishtar_protocol::{AggregateRef, EventEnvelope};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use crate::service::ScheduleServiceError;

/// Heartbeat freshness window, aligned with the readiness probe
/// (`WORKER_HEARTBEAT_FRESH_SECS` in `ishtar-database`): a peer seen
/// within 30s (heartbeat cadence is 10s) counts as live.
pub const HEARTBEAT_FRESH_SECS: i64 = 30;

/// Error object recorded on tasks/executions failed by this recovery;
/// identical to the task repository's `worker_restarted` error.
fn worker_restarted_error() -> Value {
    json!({
        "code": "worker_restarted",
        "message": "worker restarted before execution completed; marking stale running task failed",
    })
}

/// Outcome of one startup recovery pass.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct StartupRecoveryReport {
    /// This worker's heartbeat row was marked live.
    pub marked_own_heartbeat: bool,
    /// Another worker's heartbeat was live; stale work was left alone.
    pub live_worker_present: bool,
    /// `RUNNING` tasks failed with `worker_restarted`.
    pub failed_tasks: usize,
    /// Their `RUNNING` executions marked `INTERRUPTED`.
    pub interrupted_executions: usize,
}

/// Postgres-backed startup recovery (own heartbeat + stale tasks).
#[derive(Clone)]
pub struct PgRecoveryRepository {
    pool: PgPool,
    bus: EventBus,
}

impl PgRecoveryRepository {
    pub fn new(pool: PgPool, bus: EventBus) -> Self {
        Self { pool, bus }
    }

    /// Run startup recovery for `worker_id` as of `now` (the row's
    /// original `started_at` is preserved when the id already has
    /// one). See the module docs for the exact contract. Events are
    /// published only after the transaction commits.
    pub async fn recover_on_startup(
        &self,
        worker_id: &str,
        started_at: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> Result<StartupRecoveryReport, ScheduleServiceError> {
        let error = worker_restarted_error();
        let mut tx = self.pool.begin().await.map_err(db_err)?;

        // Live-peer check excludes self: our own row may be a stale
        // leftover from a previous incarnation with the same id.
        let live_worker_present: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM worker_heartbeats \
             WHERE worker_id <> $1 AND status <> 'stopping' \
               AND last_seen >= $2 - make_interval(secs => $3))",
        )
        .bind(worker_id)
        .bind(now)
        .bind(HEARTBEAT_FRESH_SECS as f64)
        .fetch_one(&mut *tx)
        .await
        .map_err(db_err)?;

        // Mark own heartbeat live (refresh in place when present).
        sqlx::query(
            "INSERT INTO worker_heartbeats (worker_id, status, started_at, last_seen) \
             VALUES ($1, 'ok', $2, $3) \
             ON CONFLICT (worker_id) DO UPDATE SET status = 'ok', last_seen = $3",
        )
        .bind(worker_id)
        .bind(started_at)
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;

        let mut report = StartupRecoveryReport {
            marked_own_heartbeat: true,
            live_worker_present,
            failed_tasks: 0,
            interrupted_executions: 0,
        };
        let mut appended: Vec<EventEnvelope> = Vec::new();

        if !live_worker_present {
            #[derive(sqlx::FromRow)]
            struct StaleTask {
                id: Uuid,
                agent_id: Uuid,
                project_id: Option<Uuid>,
                version: i32,
            }
            let rows: Vec<StaleTask> = sqlx::query_as(
                "SELECT id, agent_id, project_id, version FROM tasks \
                 WHERE status = 'RUNNING' ORDER BY created_at ASC, id ASC FOR UPDATE",
            )
            .fetch_all(&mut *tx)
            .await
            .map_err(db_err)?;

            let mut failed_ids: Vec<Uuid> = Vec::new();
            for row in &rows {
                let new_version = row.version + 1;
                // Row-locked above; the status guard keeps a racing
                // committer's transition authoritative.
                let updated = sqlx::query(
                    "UPDATE tasks SET status = 'FAILED', version = $2, ended_at = $3, \
                     error = $4 WHERE id = $1 AND status = 'RUNNING'",
                )
                .bind(row.id)
                .bind(new_version)
                .bind(now)
                .bind(&error)
                .execute(&mut *tx)
                .await
                .map_err(db_err)?;
                if updated.rows_affected() == 0 {
                    continue;
                }
                failed_ids.push(row.id);
                report.failed_tasks += 1;

                let payload = json!({
                    "id": row.id,
                    "task_id": row.id,
                    "from": "RUNNING",
                    "to": "FAILED",
                    "version": new_version,
                    "detail": {"error": error.clone()},
                    "agent_id": row.agent_id,
                    "project_id": row.project_id,
                });
                for event_type in ["task.status_changed", "task.failed"] {
                    appended
                        .push(append_event(&mut tx, event_type, row.id, payload.clone()).await?);
                }
            }

            if !failed_ids.is_empty() {
                let interrupted = sqlx::query(
                    "UPDATE executions SET status = 'INTERRUPTED', ended_at = $2, error = $3 \
                     WHERE status = 'RUNNING' AND task_id = ANY($1)",
                )
                .bind(&failed_ids)
                .bind(now)
                .bind(&error)
                .execute(&mut *tx)
                .await
                .map_err(db_err)?;
                report.interrupted_executions =
                    usize::try_from(interrupted.rows_affected()).unwrap_or(usize::MAX);
            }
        }

        tx.commit().await.map_err(db_err)?;
        for envelope in appended {
            self.bus.publish(&envelope);
        }
        Ok(report)
    }
}

async fn append_event(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    event_type: &str,
    task_id: Uuid,
    payload: Value,
) -> Result<EventEnvelope, ScheduleServiceError> {
    let event_id = Uuid::now_v7();
    let row = sqlx::query_as::<_, (i64, DateTime<Utc>)>(
        "INSERT INTO events (id, type, aggregate_type, aggregate_id, payload) \
         VALUES ($1, $2, 'task', $3, $4) RETURNING seq, created_at",
    )
    .bind(event_id)
    .bind(event_type)
    .bind(task_id)
    .bind(&payload)
    .fetch_one(&mut **tx)
    .await
    .map_err(db_err)?;
    Ok(EventEnvelope {
        id: event_id,
        seq: row.0,
        r#type: event_type.to_owned(),
        occurred_at: row.1,
        aggregate: AggregateRef {
            r#type: "task".to_owned(),
            id: task_id,
        },
        data: payload,
    })
}

fn db_err(error: sqlx::Error) -> ScheduleServiceError {
    ScheduleServiceError::Database(error.to_string())
}
