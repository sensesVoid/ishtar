//! PostgreSQL-backed tool-call persistence (AGT-04 `tool_calls`).
//!
//! Persist **actual** started/completed/failed calls; merge
//! started + completed/failed by OpenCode tool-call id when present;
//! preserve args/result/error. `risk` comes from the registered tool
//! when available (honest `unknown` fallback). `approval_id` is
//! nullable (AGT-05 fills it). `_execution_token`, secrets, and
//! transcripts are never persisted here; no new logging.

use chrono::{DateTime, Utc};
use ishtar_domain::task::{TaskError, ToolCall, ToolCallStatus};
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

const SELECT_COLUMNS: &str = "id, execution_id, tool_key, args, result, status, risk, approval_id, \
     started_at, ended_at, error, opencode_call_id, server_name";

#[derive(sqlx::FromRow)]
struct ToolCallRow {
    id: Uuid,
    execution_id: Uuid,
    tool_key: String,
    args: Value,
    result: Option<Value>,
    status: String,
    risk: String,
    approval_id: Option<Uuid>,
    started_at: DateTime<Utc>,
    ended_at: Option<DateTime<Utc>>,
    error: Option<Value>,
    opencode_call_id: Option<String>,
    server_name: String,
}

impl ToolCallRow {
    fn into_domain(self) -> Result<ToolCall, TaskError> {
        Ok(ToolCall {
            id: self.id,
            execution_id: self.execution_id,
            tool_key: self.tool_key,
            args: self.args,
            result: self.result,
            status: ToolCallStatus::from_db(&self.status)?,
            risk: self.risk,
            approval_id: self.approval_id,
            started_at: self.started_at,
            ended_at: self.ended_at,
            error: self.error,
            opencode_call_id: self.opencode_call_id,
            server_name: self.server_name,
        })
    }
}

fn db_err(error: sqlx::Error) -> TaskError {
    match error {
        sqlx::Error::RowNotFound => TaskError::NotFound,
        other => TaskError::Database(other.to_string()),
    }
}

/// Honest fallback when the calling tool is not registered.
pub const RISK_UNKNOWN: &str = "unknown";

fn non_empty(value: Option<String>) -> Option<String> {
    value
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn json_or_null(value: Option<Value>) -> Value {
    scrub_execution_token(value.unwrap_or(Value::Null))
}

/// Never persist per-execution injected tokens; recursively scrub.
fn scrub_execution_token(value: Value) -> Value {
    match value {
        Value::Object(mut map) => {
            map.remove("_execution_token");
            map.remove("execution_token");
            for entry in map.values_mut() {
                let taken = std::mem::take(entry);
                *entry = scrub_execution_token(taken);
            }
            Value::Object(map)
        }
        Value::Array(items) => Value::Array(items.into_iter().map(scrub_execution_token).collect()),
        other => other,
    }
}

/// `tool_calls` repository backed by Postgres.
#[derive(Clone)]
pub struct PgToolCallRepository {
    pool: PgPool,
}

/// AGT-05: link a matching approval to this call (approval `action`
/// == tool key, stored payload == scrubbed args) and set
/// `approvals.tool_call_id`; matching also occurs on completion in
/// case `permission.asked` arrived after `started`. Never matches
/// across executions; `_execution_token` was already scrubbed.
async fn link_matching_approval(
    pool: &PgPool,
    execution_id: Uuid,
    tool_call_id: Uuid,
) -> Result<(), TaskError> {
    let snapshot = sqlx::query_as::<_, (String, Value, Option<Uuid>)>(
        "SELECT tool_key, args, approval_id FROM tool_calls WHERE id = $1",
    )
    .bind(tool_call_id)
    .fetch_optional(pool)
    .await
    .map_err(db_err)?;
    let Some((tool_key, args, existing_approval)) = snapshot else {
        return Ok(());
    };
    if existing_approval.is_some() || tool_key.trim().is_empty() || tool_key == "unknown" {
        return Ok(());
    }
    let matching: Option<Uuid> = sqlx::query_scalar(
        "SELECT id FROM approvals \
         WHERE execution_id = $1 AND action = $2 AND payload = $3::jsonb AND tool_call_id IS NULL \
         ORDER BY requested_at DESC, id DESC LIMIT 1",
    )
    .bind(execution_id)
    .bind(&tool_key)
    .bind(&args)
    .fetch_optional(pool)
    .await
    .map_err(db_err)?;
    let Some(approval_id) = matching else {
        return Ok(());
    };
    sqlx::query("UPDATE tool_calls SET approval_id = $1 WHERE id = $2 AND approval_id IS NULL")
        .bind(approval_id)
        .bind(tool_call_id)
        .execute(pool)
        .await
        .map_err(db_err)?;
    sqlx::query("UPDATE approvals SET tool_call_id = $1 WHERE id = $2 AND tool_call_id IS NULL")
        .bind(tool_call_id)
        .bind(approval_id)
        .execute(pool)
        .await
        .map_err(db_err)?;
    Ok(())
}

impl PgToolCallRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    async fn find_by_opencode_call_id(
        &self,
        execution_id: Uuid,
        opencode_call_id: &str,
    ) -> Result<Option<ToolCallRow>, TaskError> {
        let row = sqlx::query_as::<_, ToolCallRow>(&format!(
            "SELECT {SELECT_COLUMNS} FROM tool_calls \
             WHERE execution_id = $1 AND opencode_call_id = $2"
        ))
        .bind(execution_id)
        .bind(opencode_call_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(row)
    }

    /// Record `started`. When `opencode_call_id` is present and a
    /// started/finished row exists for it, merge (update args when new
    /// args are present; never overwrite result/error on a mere
    /// duplicate started); otherwise insert a `running` row.
    pub async fn record_started(
        &self,
        execution_id: Uuid,
        tool_key: &str,
        args: Option<Value>,
        risk: Option<String>,
        opencode_call_id: Option<String>,
    ) -> Result<ToolCall, TaskError> {
        let opencode_call_id = non_empty(opencode_call_id);
        let risk = non_empty(risk).unwrap_or_else(|| RISK_UNKNOWN.to_owned());
        let key = tool_key.trim().to_owned();

        if let Some(call_id) = &opencode_call_id
            && let Some(existing) = self.find_by_opencode_call_id(execution_id, call_id).await?
        {
            let merged_args = match &args {
                Some(Value::Null) | None => existing.args.clone(),
                Some(value) => scrub_execution_token(value.clone()),
            };
            // Never regress an already-finished call back to running.
            let row = sqlx::query_as::<_, ToolCallRow>(&format!(
                "UPDATE tool_calls SET args = $3 WHERE id = $1 AND execution_id = $2 \
                 RETURNING {SELECT_COLUMNS}"
            ))
            .bind(existing.id)
            .bind(execution_id)
            .bind(&merged_args)
            .fetch_one(&self.pool)
            .await
            .map_err(db_err)?;
            let recorded = row.into_domain()?;
            link_matching_approval(&self.pool, execution_id, recorded.id).await?;
            return Ok(recorded);
        }

        let inserted_id = Uuid::now_v7();
        let row = sqlx::query_as::<_, ToolCallRow>(&format!(
            "INSERT INTO tool_calls \
             (id, execution_id, tool_key, args, result, status, risk, approval_id, opencode_call_id) \
             VALUES ($1, $2, $3, $4, NULL, 'running', $5, NULL, $6) \
             RETURNING {SELECT_COLUMNS}"
        ))
        .bind(inserted_id)
        .bind(execution_id)
        .bind(if key.is_empty() { "unknown".to_owned() } else { key })
        .bind(json_or_null(args))
        .bind(&risk)
        .bind(opencode_call_id)
        .fetch_one(&self.pool)
        .await
        .map_err(db_err)?;
        let recorded = row.into_domain()?;
        link_matching_approval(&self.pool, execution_id, recorded.id).await?;
        Ok(recorded)
    }

    /// Record `completed`. Merge with an existing started row by
    /// OpenCode tool-call id when present; preserve/merge args; store
    /// `result`; `status='succeeded'`; `ended_at`.
    pub async fn record_completed(
        &self,
        execution_id: Uuid,
        tool_key: &str,
        args: Option<Value>,
        result: Option<Value>,
        opencode_call_id: Option<String>,
        risk: Option<String>,
    ) -> Result<ToolCall, TaskError> {
        let result = result.map(scrub_execution_token);
        let opencode_call_id = non_empty(opencode_call_id);
        let risk = non_empty(risk).unwrap_or_else(|| RISK_UNKNOWN.to_owned());
        let key = tool_key.trim().to_owned();

        if let Some(call_id) = &opencode_call_id
            && let Some(existing) = self.find_by_opencode_call_id(execution_id, call_id).await?
        {
            let merged_args = match &args {
                Some(Value::Null) | None => existing.args.clone(),
                Some(value) => scrub_execution_token(value.clone()),
            };
            let merged_key = if key.is_empty() {
                existing.tool_key.clone()
            } else {
                key.clone()
            };
            let row = sqlx::query_as::<_, ToolCallRow>(&format!(
                "UPDATE tool_calls SET args = $3, result = $4, status = 'succeeded', \
                 error = NULL, ended_at = now(), tool_key = $5 \
                 WHERE id = $1 AND execution_id = $2 RETURNING {SELECT_COLUMNS}"
            ))
            .bind(existing.id)
            .bind(execution_id)
            .bind(&merged_args)
            .bind(&result)
            .bind(&merged_key)
            .fetch_one(&self.pool)
            .await
            .map_err(db_err)?;
            let recorded = row.into_domain()?;
            link_matching_approval(&self.pool, execution_id, recorded.id).await?;
            return Ok(recorded);
        }

        let inserted_id = Uuid::now_v7();
        let row = sqlx::query_as::<_, ToolCallRow>(&format!(
            "INSERT INTO tool_calls \
             (id, execution_id, tool_key, args, result, status, risk, approval_id, ended_at, opencode_call_id) \
             VALUES ($1, $2, $3, $4, $5, 'succeeded', $6, NULL, now(), $7) \
             RETURNING {SELECT_COLUMNS}"
        ))
        .bind(inserted_id)
        .bind(execution_id)
        .bind(if key.is_empty() { "unknown".to_owned() } else { key })
        .bind(match &args {
            Some(Value::Null) | None => Value::Null,
            Some(value) => scrub_execution_token(value.clone()),
        })
        .bind(&result)
        .bind(&risk)
        .bind(opencode_call_id)
        .fetch_one(&self.pool)
        .await
        .map_err(db_err)?;
        let recorded = row.into_domain()?;
        link_matching_approval(&self.pool, execution_id, recorded.id).await?;
        Ok(recorded)
    }

    /// Record `failed`. Merge with an existing started row by OpenCode
    /// tool-call id when present; preserve/merge args; store `error`;
    /// `status='failed'`; `ended_at`.
    pub async fn record_failed(
        &self,
        execution_id: Uuid,
        tool_key: &str,
        args: Option<Value>,
        error: Option<String>,
        opencode_call_id: Option<String>,
        risk: Option<String>,
    ) -> Result<ToolCall, TaskError> {
        let opencode_call_id = non_empty(opencode_call_id);
        let risk = non_empty(risk).unwrap_or_else(|| RISK_UNKNOWN.to_owned());
        let key = tool_key.trim().to_owned();
        let error_value: Option<Value> = error.map(Value::String);

        if let Some(call_id) = &opencode_call_id
            && let Some(existing) = self.find_by_opencode_call_id(execution_id, call_id).await?
        {
            let merged_args = match &args {
                Some(Value::Null) | None => existing.args.clone(),
                Some(value) => scrub_execution_token(value.clone()),
            };
            let merged_key = if key.is_empty() {
                existing.tool_key.clone()
            } else {
                key.clone()
            };
            let row = sqlx::query_as::<_, ToolCallRow>(&format!(
                "UPDATE tool_calls SET args = $3, status = 'failed', error = $4, \
                 ended_at = now(), tool_key = $5 \
                 WHERE id = $1 AND execution_id = $2 RETURNING {SELECT_COLUMNS}"
            ))
            .bind(existing.id)
            .bind(execution_id)
            .bind(&merged_args)
            .bind(&error_value)
            .bind(&merged_key)
            .fetch_one(&self.pool)
            .await
            .map_err(db_err)?;
            let recorded = row.into_domain()?;
            link_matching_approval(&self.pool, execution_id, recorded.id).await?;
            return Ok(recorded);
        }

        let inserted_id = Uuid::now_v7();
        let row = sqlx::query_as::<_, ToolCallRow>(&format!(
            "INSERT INTO tool_calls \
             (id, execution_id, tool_key, args, result, status, risk, approval_id, ended_at, error, opencode_call_id) \
             VALUES ($1, $2, $3, $4, NULL, 'failed', $5, NULL, now(), $6, $7) \
             RETURNING {SELECT_COLUMNS}"
        ))
        .bind(inserted_id)
        .bind(execution_id)
        .bind(if key.is_empty() { "unknown".to_owned() } else { key })
        .bind(match &args {
            Some(Value::Null) | None => Value::Null,
            Some(value) => scrub_execution_token(value.clone()),
        })
        .bind(&risk)
        .bind(&error_value)
        .bind(opencode_call_id)
        .fetch_one(&self.pool)
        .await
        .map_err(db_err)?;
        let recorded = row.into_domain()?;
        link_matching_approval(&self.pool, execution_id, recorded.id).await?;
        Ok(recorded)
    }

    /// Record `denied` (only when actually emitted; never
    /// fabricated). Merge with an existing started row by OpenCode
    /// tool-call id when present; preserve/merge args + error.
    pub async fn record_denied(
        &self,
        execution_id: Uuid,
        tool_key: &str,
        args: Option<Value>,
        error: Option<String>,
        opencode_call_id: Option<String>,
        risk: Option<String>,
    ) -> Result<ToolCall, TaskError> {
        let recorded = self
            .record_failed(execution_id, tool_key, args, error, opencode_call_id, risk)
            .await?;
        let row = sqlx::query_as::<_, ToolCallRow>(&format!(
            "UPDATE tool_calls SET status = 'denied' WHERE id = $1 RETURNING {SELECT_COLUMNS}"
        ))
        .bind(recorded.id)
        .fetch_one(&self.pool)
        .await
        .map_err(db_err)?;
        row.into_domain()
    }

    /// All calls for an execution, ascending start time.
    pub async fn list(&self, execution_id: Uuid) -> Result<Vec<ToolCall>, TaskError> {
        let rows = sqlx::query_as::<_, ToolCallRow>(&format!(
            "SELECT {SELECT_COLUMNS} FROM tool_calls \
             WHERE execution_id = $1 ORDER BY started_at ASC, id ASC"
        ))
        .bind(execution_id)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        rows.into_iter().map(ToolCallRow::into_domain).collect()
    }
}
