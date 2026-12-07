//! PostgreSQL-backed execution attempts (AGT-04 `executions`).
//!
//! One execution per task attempt; `UNIQUE(task_id, attempt)`;
//! `create_next` allocates `max(attempt)+1` under the task row lock.
//! Failed attempts remain queryable; retry creates attempt N+1 without
//! deleting history. Finalization is guarded (only a `RUNNING`
//! execution can be finished) and records `usage`, `error`, `ended_at`,
//! and `opencode_session_id` when known.

use chrono::{DateTime, Utc};
use ishtar_domain::task::{Execution, ExecutionStatus, TaskError};
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

const SELECT_COLUMNS: &str = "id, task_id, attempt, status, opencode_session_id, usage, \
     started_at, ended_at, error";

#[derive(sqlx::FromRow)]
struct ExecutionRow {
    id: Uuid,
    task_id: Uuid,
    attempt: i32,
    status: String,
    opencode_session_id: Option<String>,
    usage: Value,
    started_at: DateTime<Utc>,
    ended_at: Option<DateTime<Utc>>,
    error: Option<Value>,
}

impl ExecutionRow {
    fn into_domain(self) -> Result<Execution, TaskError> {
        Ok(Execution {
            id: self.id,
            task_id: self.task_id,
            attempt: self.attempt,
            status: ExecutionStatus::from_db(&self.status)?,
            opencode_session_id: self.opencode_session_id,
            usage: self.usage,
            started_at: self.started_at,
            ended_at: self.ended_at,
            error: self.error,
        })
    }
}

fn db_err(error: sqlx::Error) -> TaskError {
    match error {
        sqlx::Error::RowNotFound => TaskError::NotFound,
        other => TaskError::Database(other.to_string()),
    }
}

/// `executions` repository backed by Postgres.
#[derive(Clone)]
pub struct PgExecutionRepository {
    pool: PgPool,
}

impl PgExecutionRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// Create the next attempt (`attempt = max + 1`, `RUNNING`) for a
    /// task; returns `NotFound` for an unknown task.
    pub async fn create_next(&self, task_id: Uuid) -> Result<Execution, TaskError> {
        let mut tx = self.pool.begin().await.map_err(db_err)?;
        let locked: Option<Uuid> =
            sqlx::query_scalar("SELECT id FROM tasks WHERE id = $1 FOR UPDATE")
                .bind(task_id)
                .fetch_optional(&mut *tx)
                .await
                .map_err(db_err)?;
        if locked.is_none() {
            return Err(TaskError::NotFound);
        }
        let attempt: i32 = sqlx::query_scalar(
            "SELECT COALESCE(MAX(attempt), 0) + 1 FROM executions WHERE task_id = $1",
        )
        .bind(task_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(db_err)?;
        let row = sqlx::query_as::<_, ExecutionRow>(&format!(
            "INSERT INTO executions (id, task_id, attempt, status) \
             VALUES ($1, $2, $3, 'RUNNING') RETURNING {SELECT_COLUMNS}"
        ))
        .bind(Uuid::now_v7())
        .bind(task_id)
        .bind(attempt)
        .fetch_one(&mut *tx)
        .await
        .map_err(db_err)?;
        tx.commit().await.map_err(db_err)?;
        row.into_domain()
    }

    pub async fn get(&self, id: Uuid) -> Result<Option<Execution>, TaskError> {
        let row = sqlx::query_as::<_, ExecutionRow>(&format!(
            "SELECT {SELECT_COLUMNS} FROM executions WHERE id = $1"
        ))
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)?;
        row.map(ExecutionRow::into_domain).transpose()
    }

    /// All attempts for a task, ascending attempt; prior attempts +
    /// current; nothing is deleted.
    pub async fn list(&self, task_id: Uuid) -> Result<Vec<Execution>, TaskError> {
        let rows = sqlx::query_as::<_, ExecutionRow>(&format!(
            "SELECT {SELECT_COLUMNS} FROM executions WHERE task_id = $1 ORDER BY attempt ASC"
        ))
        .bind(task_id)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        rows.into_iter().map(ExecutionRow::into_domain).collect()
    }

    /// Record `opencode_session_id` as soon as the session exists
    /// (best-effort mid-execution visibility; cancel needs it).
    pub async fn set_opencode_session_id(
        &self,
        execution_id: Uuid,
        opencode_session_id: &str,
    ) -> Result<(), TaskError> {
        let result = sqlx::query("UPDATE executions SET opencode_session_id = $2 WHERE id = $1")
            .bind(execution_id)
            .bind(opencode_session_id)
            .execute(&self.pool)
            .await
            .map_err(db_err)?;
        if result.rows_affected() == 0 {
            return Err(TaskError::NotFound);
        }
        Ok(())
    }

    /// Finalize one `RUNNING` execution: terminal status, `usage`,
    /// `error`, `ended_at`; `opencode_session_id`, when known, is
    /// preserved. Returns the updated row. Failed attempts remain.
    pub async fn finish(
        &self,
        execution_id: Uuid,
        status: ExecutionStatus,
        usage: Value,
        error: Option<Value>,
    ) -> Result<Execution, TaskError> {
        let row = sqlx::query_as::<_, ExecutionRow>(&format!(
            "UPDATE executions SET status = $2, usage = $3, error = $4, ended_at = now() \
             WHERE id = $1 AND status = 'RUNNING' RETURNING {SELECT_COLUMNS}"
        ))
        .bind(execution_id)
        .bind(status.as_str())
        .bind(&usage)
        .bind(&error)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)?;
        match row {
            Some(row) => row.into_domain(),
            None => {
                // Either unknown or already finalized; return current
                // if it exists (idempotent finalization), else NotFound.
                match self.get(execution_id).await? {
                    Some(existing) => Ok(existing),
                    None => Err(TaskError::NotFound),
                }
            }
        }
    }

    /// Worker-restart recovery for orphan `RUNNING` executions
    /// (structured `worker_restarted`, `ended_at`; never re-run).
    pub async fn recover_worker_restarted(&self) -> Result<u64, TaskError> {
        let error = serde_json::json!({
            "code": "worker_restarted",
            "message": "worker restarted before execution completed; marking stale running execution failed",
        });
        let result = sqlx::query(
            "UPDATE executions SET status = 'FAILED', ended_at = now(), error = $1 \
             WHERE status = 'RUNNING'",
        )
        .bind(&error)
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(result.rows_affected())
    }
}
