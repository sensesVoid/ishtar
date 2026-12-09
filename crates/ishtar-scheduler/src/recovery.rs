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
//!    may own the `RUNNING` work, so the immediate pass recovers
//!    nothing. This is the multi-worker-safe refinement of AUT-02's
//!    unconditional `recover_worker_restarted`, which remains
//!    available unchanged.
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
//! 4. **Quick hard restart (I-1):** when the previous incarnation was
//!    hard-killed <30s ago, its heartbeat still looks live at startup
//!    (new incarnations use fresh random ids), so pass (2) engages.
//!    The startup pass then snapshots the currently-`RUNNING` task
//!    ids and the peer heartbeats it saw
//!    ([`StaleRecoverySnapshot`], returned in the report's `pending`)
//!    and the worker's scheduler loop rechecks via
//!    [`PgRecoveryRepository::recover_pending`] every cycle: only
//!    when **no** peer heartbeat is fresh at recheck time are the
//!    snapshot candidates (still `RUNNING` then) failed. Work that
//!    became `RUNNING` after the snapshot — including anything this
//!    incarnation claimed itself — is never touched, and a peer
//!    that keeps refreshing its heartbeat blocks the recheck until
//!    it actually goes stale.
//!
//! Each pass runs in one transaction under task row locks, so
//! concurrent startups/rechecks recover each stale task exactly
//! once and a replayed pass is a no-op.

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

/// One peer heartbeat row as seen at snapshot time.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct PeerHeartbeatSnapshot {
    pub worker_id: String,
    pub status: String,
    pub last_seen: DateTime<Utc>,
}

/// Point-in-time stale-work snapshot taken at startup when a peer
/// heartbeat still looked live (quick hard restart, I-1). The
/// pending recheck may only ever recover `candidate_task_ids` that
/// are still `RUNNING` at recheck time; tasks claimed later (by
/// this or any other incarnation) are excluded by construction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StaleRecoverySnapshot {
    /// Worker that took the snapshot.
    pub worker_id: String,
    /// Snapshot instant (injected clock).
    pub taken_at: DateTime<Utc>,
    /// `RUNNING` task ids at snapshot time, oldest first.
    pub candidate_task_ids: Vec<Uuid>,
    /// Non-self heartbeat rows at snapshot time.
    pub peer_heartbeats: Vec<PeerHeartbeatSnapshot>,
}

/// Outcome of one recovery pass.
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
    /// Snapshot retained for a later pending recheck (quick hard
    /// restart); `None` once recovery is done or nothing was pending.
    pub pending: Option<StaleRecoverySnapshot>,
}

/// Postgres-backed startup recovery (own heartbeat + stale tasks).
#[derive(Clone)]
pub struct PgRecoveryRepository {
    pool: PgPool,
    bus: EventBus,
}

#[derive(sqlx::FromRow)]
struct StaleTask {
    id: Uuid,
    agent_id: Uuid,
    project_id: Option<Uuid>,
    version: i32,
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
        let mut tx = self.pool.begin().await.map_err(db_err)?;
        let live_worker_present = live_peer_present_in_tx(&mut tx, worker_id, now).await?;
        mark_own_heartbeat_in_tx(&mut tx, worker_id, started_at, now).await?;

        let mut report = StartupRecoveryReport {
            marked_own_heartbeat: true,
            live_worker_present,
            failed_tasks: 0,
            interrupted_executions: 0,
            pending: None,
        };
        let mut appended: Vec<EventEnvelope> = Vec::new();

        if !live_worker_present {
            let rows: Vec<StaleTask> = sqlx::query_as(
                "SELECT id, agent_id, project_id, version FROM tasks \
                 WHERE status = 'RUNNING' ORDER BY created_at ASC, id ASC FOR UPDATE",
            )
            .fetch_all(&mut *tx)
            .await
            .map_err(db_err)?;
            let (failed, interrupted, events) = fail_stale_tasks_in_tx(&mut tx, &rows, now).await?;
            report.failed_tasks = failed;
            report.interrupted_executions = interrupted;
            appended = events;
        } else {
            // Quick hard restart: a peer heartbeat is fresh but may
            // belong to a dead previous incarnation. Snapshot the
            // stale candidates + peer heartbeats now; the pending
            // recheck decides later (see module docs, point 4).
            let candidate_task_ids: Vec<Uuid> = sqlx::query_scalar(
                "SELECT id FROM tasks WHERE status = 'RUNNING' \
                 ORDER BY created_at ASC, id ASC",
            )
            .fetch_all(&mut *tx)
            .await
            .map_err(db_err)?;
            if !candidate_task_ids.is_empty() {
                let peer_heartbeats = peer_heartbeats_in_tx(&mut tx, worker_id).await?;
                report.pending = Some(StaleRecoverySnapshot {
                    worker_id: worker_id.to_owned(),
                    taken_at: now,
                    candidate_task_ids,
                    peer_heartbeats,
                });
            }
        }

        tx.commit().await.map_err(db_err)?;
        self.publish(appended);
        Ok(report)
    }

    /// Pending recheck for a snapshot taken by
    /// [`Self::recover_on_startup`] (I-1). Refreshes this worker's
    /// heartbeat, then — only when **no** peer heartbeat is fresh at
    /// `now` — fails the snapshot candidates that are still
    /// `RUNNING` (row-locked, status-guarded). While any peer is
    /// fresh the snapshot is returned in `pending` for the next
    /// cycle; this worker's own heartbeat never counts as a peer.
    pub async fn recover_pending(
        &self,
        worker_id: &str,
        started_at: DateTime<Utc>,
        snapshot: &StaleRecoverySnapshot,
        now: DateTime<Utc>,
    ) -> Result<StartupRecoveryReport, ScheduleServiceError> {
        let mut tx = self.pool.begin().await.map_err(db_err)?;
        let live_worker_present = live_peer_present_in_tx(&mut tx, worker_id, now).await?;
        mark_own_heartbeat_in_tx(&mut tx, worker_id, started_at, now).await?;

        let mut report = StartupRecoveryReport {
            marked_own_heartbeat: true,
            live_worker_present,
            failed_tasks: 0,
            interrupted_executions: 0,
            pending: None,
        };
        let mut appended: Vec<EventEnvelope> = Vec::new();

        if live_worker_present {
            report.pending = Some(snapshot.clone());
        } else {
            let rows: Vec<StaleTask> = sqlx::query_as(
                "SELECT id, agent_id, project_id, version FROM tasks \
                 WHERE status = 'RUNNING' AND id = ANY($1) \
                 ORDER BY created_at ASC, id ASC FOR UPDATE",
            )
            .bind(&snapshot.candidate_task_ids)
            .fetch_all(&mut *tx)
            .await
            .map_err(db_err)?;
            let (failed, interrupted, events) = fail_stale_tasks_in_tx(&mut tx, &rows, now).await?;
            report.failed_tasks = failed;
            report.interrupted_executions = interrupted;
            appended = events;
        }

        tx.commit().await.map_err(db_err)?;
        self.publish(appended);
        Ok(report)
    }

    fn publish(&self, appended: Vec<EventEnvelope>) {
        for envelope in appended {
            self.bus.publish(&envelope);
        }
    }
}

/// Whether any heartbeat other than `worker_id`'s is fresh at `now`
/// (status not `stopping`, `last_seen` within the freshness window).
/// Self is excluded: our own row may be a stale leftover from a
/// previous incarnation with the same id.
async fn live_peer_present_in_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    worker_id: &str,
    now: DateTime<Utc>,
) -> Result<bool, ScheduleServiceError> {
    let live: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM worker_heartbeats \
         WHERE worker_id <> $1 AND status <> 'stopping' \
           AND last_seen >= $2 - make_interval(secs => $3))",
    )
    .bind(worker_id)
    .bind(now)
    .bind(HEARTBEAT_FRESH_SECS as f64)
    .fetch_one(&mut **tx)
    .await
    .map_err(db_err)?;
    Ok(live)
}

/// Mark this worker's heartbeat live (refresh in place when present,
/// preserving the original `started_at`).
async fn mark_own_heartbeat_in_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    worker_id: &str,
    started_at: DateTime<Utc>,
    now: DateTime<Utc>,
) -> Result<(), ScheduleServiceError> {
    sqlx::query(
        "INSERT INTO worker_heartbeats (worker_id, status, started_at, last_seen) \
         VALUES ($1, 'ok', $2, $3) \
         ON CONFLICT (worker_id) DO UPDATE SET status = 'ok', last_seen = $3",
    )
    .bind(worker_id)
    .bind(started_at)
    .bind(now)
    .execute(&mut **tx)
    .await
    .map_err(db_err)?;
    Ok(())
}

/// All non-self heartbeat rows, oldest worker id first.
async fn peer_heartbeats_in_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    worker_id: &str,
) -> Result<Vec<PeerHeartbeatSnapshot>, ScheduleServiceError> {
    let rows: Vec<PeerHeartbeatSnapshot> = sqlx::query_as(
        "SELECT worker_id, status, last_seen FROM worker_heartbeats \
         WHERE worker_id <> $1 ORDER BY worker_id ASC",
    )
    .bind(worker_id)
    .fetch_all(&mut **tx)
    .await
    .map_err(db_err)?;
    Ok(rows)
}

/// Fail row-locked `RUNNING` tasks `worker_restarted` and interrupt
/// their `RUNNING` executions. Returns (failed_tasks,
/// interrupted_executions, events to publish after commit). The
/// status guard keeps a racing committer's transition authoritative.
async fn fail_stale_tasks_in_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    rows: &[StaleTask],
    now: DateTime<Utc>,
) -> Result<(usize, usize, Vec<EventEnvelope>), ScheduleServiceError> {
    let error = worker_restarted_error();
    let mut failed_ids: Vec<Uuid> = Vec::new();
    let mut appended: Vec<EventEnvelope> = Vec::new();
    for row in rows {
        let new_version = row.version + 1;
        let updated = sqlx::query(
            "UPDATE tasks SET status = 'FAILED', version = $2, ended_at = $3, \
             error = $4 WHERE id = $1 AND status = 'RUNNING'",
        )
        .bind(row.id)
        .bind(new_version)
        .bind(now)
        .bind(&error)
        .execute(&mut **tx)
        .await
        .map_err(db_err)?;
        if updated.rows_affected() == 0 {
            continue;
        }
        failed_ids.push(row.id);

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
            appended.push(append_event(tx, event_type, row.id, payload.clone()).await?);
        }
    }

    let mut interrupted = 0usize;
    if !failed_ids.is_empty() {
        let result = sqlx::query(
            "UPDATE executions SET status = 'INTERRUPTED', ended_at = $2, error = $3 \
             WHERE status = 'RUNNING' AND task_id = ANY($1)",
        )
        .bind(&failed_ids)
        .bind(now)
        .bind(&error)
        .execute(&mut **tx)
        .await
        .map_err(db_err)?;
        interrupted = usize::try_from(result.rows_affected()).unwrap_or(usize::MAX);
    }
    Ok((failed_ids.len(), interrupted, appended))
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
