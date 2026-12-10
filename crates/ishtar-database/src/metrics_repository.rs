//! PostgreSQL metrics snapshot (EXT-06): aggregates over the
//! operational tables behind the core [`MetricsSource`] port.
//! Counts and ages only — no payloads, prompts, or secrets leave
//! this module.

use async_trait::async_trait;
use ishtar_core::ports::{DbMetrics, MetricsSource};
use sqlx::PgPool;

/// Aggregates the tables `GET /api/v1/metrics` reports on.
pub struct PgMetricsRepository {
    pool: PgPool,
}

impl PgMetricsRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// Snapshot every aggregate (see [`DbMetrics`]). Any query
    /// failure fails the whole snapshot honestly; the API then
    /// serves only its in-process series and logs the omission.
    pub async fn snapshot(&self) -> Result<DbMetrics, String> {
        let tasks: Vec<(String, i64)> = sqlx::query_as(
            "SELECT status, count(*)::bigint FROM tasks GROUP BY status ORDER BY status",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        let tool_calls: Vec<(String, String, String, i64)> = sqlx::query_as(
            "SELECT tool_key, status, risk, count(*)::bigint FROM tool_calls \
             GROUP BY tool_key, status, risk ORDER BY tool_key, status, risk",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        let job_runs: Vec<(String, i64)> = sqlx::query_as(
            "SELECT status, count(*)::bigint FROM job_runs GROUP BY status ORDER BY status",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        let scheduler_due: i64 = sqlx::query_scalar(
            "SELECT count(*)::bigint FROM scheduled_jobs \
             WHERE enabled AND next_run_at IS NOT NULL AND next_run_at <= now()",
        )
        .fetch_one(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        let (artifact_count, artifact_bytes): (i64, i64) = sqlx::query_as(
            "SELECT count(*)::bigint, coalesce(sum(size), 0)::bigint \
             FROM artifacts WHERE deleted_at IS NULL",
        )
        .fetch_one(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        let worker_heartbeat_age_seconds: Option<f64> = sqlx::query_scalar(
            "SELECT EXTRACT(EPOCH FROM (now() - max(last_seen)))::float8 FROM worker_heartbeats",
        )
        .fetch_one(&self.pool)
        .await
        .map_err(|e| e.to_string())?;

        let claimed = job_runs
            .iter()
            .find(|(status, _)| status == "running")
            .map(|(_, count)| *count)
            .unwrap_or(0);
        let failed = job_runs
            .iter()
            .find(|(status, _)| status == "failed")
            .map(|(_, count)| *count)
            .unwrap_or(0);

        Ok(DbMetrics {
            tasks,
            tool_calls,
            job_runs,
            scheduler_due,
            scheduler_claimed: claimed,
            scheduler_failed: failed,
            artifact_bytes,
            artifact_count,
            worker_heartbeat_age_seconds,
        })
    }
}

#[async_trait]
impl MetricsSource for PgMetricsRepository {
    async fn snapshot(&self) -> Result<DbMetrics, String> {
        PgMetricsRepository::snapshot(self).await
    }
}
