//! Database-backed metrics snapshot port (EXT-06).
//!
//! The Postgres implementation ([`PgMetricsRepository`] in
//! `ishtar-database`) aggregates the operational tables; this port is
//! the plain-data snapshot the API renders as Prometheus text. All
//! values are counts/ages — no payloads, prompts, or secrets.

use async_trait::async_trait;

/// One point-in-time aggregate over the operational tables.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DbMetrics {
    /// `(status, count)` from `tasks`.
    pub tasks: Vec<(String, i64)>,
    /// `(tool_key, status, risk, count)` from `tool_calls`.
    pub tool_calls: Vec<(String, String, String, i64)>,
    /// `(status, count)` from `job_runs`.
    pub job_runs: Vec<(String, i64)>,
    /// Enabled `scheduled_jobs` with `next_run_at <= now()`.
    pub scheduler_due: i64,
    /// `job_runs` currently `running` (claimed, in-flight).
    pub scheduler_claimed: i64,
    /// `job_runs` in `failed` status.
    pub scheduler_failed: i64,
    /// Sum of live artifact sizes (`deleted_at IS NULL`).
    pub artifact_bytes: i64,
    /// Live artifact count (`deleted_at IS NULL`).
    pub artifact_count: i64,
    /// Seconds since the newest worker heartbeat; `None` when no
    /// heartbeat row exists yet (the series is then omitted, never
    /// faked).
    pub worker_heartbeat_age_seconds: Option<f64>,
}

/// Source of database aggregates for `GET /api/v1/metrics`.
#[async_trait]
pub trait MetricsSource: Send + Sync {
    async fn snapshot(&self) -> Result<DbMetrics, String>;
}
