//! PostgreSQL readiness check (`SELECT 1` with a 2 s budget) plus
//! AUT-02 worker heartbeats: the worker refreshes its row every
//! 10 s, and readiness reports the fleet healthy while any heartbeat
//! was seen within 30 s with a status other than `stopping`.

use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use ishtar_core::ports::{Readiness, WorkerReadiness};
use sqlx::PgPool;

/// Freshness window for worker heartbeats (heartbeat cadence is 10 s).
pub const WORKER_HEARTBEAT_FRESH_SECS: i64 = 30;

/// Readiness probe that verifies the database answers a trivial query.
pub struct PgReadiness {
    pool: PgPool,
}

impl PgReadiness {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// Worker-fleet status as of `now` (injected for tests; the
    /// `Readiness` impl below uses the database clock).
    pub async fn worker_status_at(&self, now: DateTime<Utc>) -> Result<WorkerReadiness, String> {
        worker_status_at(&self.pool, now).await
    }
}

#[async_trait]
impl Readiness for PgReadiness {
    async fn check(&self) -> Result<(), String> {
        let query = sqlx::query("SELECT 1").execute(&self.pool);
        match tokio::time::timeout(Duration::from_secs(2), query).await {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(error)) => Err(error.to_string()),
            Err(_) => Err("database readiness check timed out".to_owned()),
        }
    }

    async fn worker_status(&self) -> Option<WorkerReadiness> {
        // Database clock avoids app/DB skew; any failure (including a
        // pre-0013 schema without the table) reports degraded rather
        // than failing the primary readiness gate.
        let now: Result<DateTime<Utc>, sqlx::Error> = sqlx::query_scalar("SELECT now()")
            .fetch_one(&self.pool)
            .await;
        match now {
            Ok(now) => Some(
                worker_status_at(&self.pool, now)
                    .await
                    .unwrap_or(WorkerReadiness::Degraded),
            ),
            Err(_) => Some(WorkerReadiness::Degraded),
        }
    }
}

async fn worker_status_at(pool: &PgPool, now: DateTime<Utc>) -> Result<WorkerReadiness, String> {
    PgWorkerHeartbeatRepository::new(pool.clone())
        .is_fresh_at(now)
        .await
        .map(|fresh| {
            if fresh {
                WorkerReadiness::Ok
            } else {
                WorkerReadiness::Degraded
            }
        })
}

/// `worker_heartbeats` writer/readiness (migration `0013_worker`).
#[derive(Clone)]
pub struct PgWorkerHeartbeatRepository {
    pool: PgPool,
}

impl PgWorkerHeartbeatRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// Insert or refresh one worker's heartbeat (`status = 'ok'`,
    /// preserving the original `started_at`).
    pub async fn heartbeat(
        &self,
        worker_id: &str,
        started_at: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> Result<(), String> {
        sqlx::query(
            "INSERT INTO worker_heartbeats (worker_id, status, started_at, last_seen) \
             VALUES ($1, 'ok', $2, $3) \
             ON CONFLICT (worker_id) DO UPDATE SET status = 'ok', last_seen = $3",
        )
        .bind(worker_id)
        .bind(started_at)
        .bind(now)
        .execute(&self.pool)
        .await
        .map_err(|error| error.to_string())?;
        Ok(())
    }

    /// Mark one worker `stopping` (graceful shutdown).
    pub async fn stop(&self, worker_id: &str, now: DateTime<Utc>) -> Result<(), String> {
        sqlx::query(
            "UPDATE worker_heartbeats SET status = 'stopping', last_seen = $2 \
             WHERE worker_id = $1",
        )
        .bind(worker_id)
        .bind(now)
        .execute(&self.pool)
        .await
        .map_err(|error| error.to_string())?;
        Ok(())
    }

    /// Whether any heartbeat was seen within the freshness window
    /// ending at `now` with a status other than `stopping`.
    pub async fn is_fresh_at(&self, now: DateTime<Utc>) -> Result<bool, String> {
        let fresh: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM worker_heartbeats \
             WHERE status <> 'stopping' AND last_seen >= $1 - make_interval(secs => $2))",
        )
        .bind(now)
        .bind(WORKER_HEARTBEAT_FRESH_SECS as f64)
        .fetch_one(&self.pool)
        .await
        .map_err(|error| error.to_string())?;
        Ok(fresh)
    }
}
