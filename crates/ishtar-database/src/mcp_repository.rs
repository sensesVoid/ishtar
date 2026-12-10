//! PostgreSQL-backed external MCP server persistence (EXT-03).
//!
//! Single-statement writes throughout: status transitions are
//! guarded `UPDATE`s (the `WHERE status = ANY($from)` guard makes
//! connect/health writers atomic), config updates carry the
//! optimistic `version` check in the same statement, and external
//! `tool_calls` rows land with `server_name` + `risk='medium'` and
//! scrubbed args/result/error (defense-in-depth scrubbing here on
//! top of the manager's own scrub).

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use ishtar_core::ports::{
    McpServer, McpServerRepository, McpServerStatus, McpTransport, NewMcpServer, NewMcpToolCall,
    RepoError,
};
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

const SERVER_COLUMNS: &str = "id, name, transport, config, status, capabilities, last_error, \
     version, created_at, updated_at";

#[derive(sqlx::FromRow)]
struct McpServerRow {
    id: Uuid,
    name: String,
    transport: String,
    config: Value,
    status: String,
    capabilities: Value,
    last_error: Option<String>,
    version: i32,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

impl McpServerRow {
    fn into_domain(self) -> McpServer {
        McpServer {
            id: self.id,
            name: self.name,
            transport: McpTransport::parse(&self.transport).unwrap_or(McpTransport::Stdio),
            config: self.config,
            status: McpServerStatus::parse(&self.status).unwrap_or(McpServerStatus::Failed),
            capabilities: self.capabilities,
            last_error: self.last_error,
            version: self.version,
            created_at: self.created_at,
            updated_at: self.updated_at,
        }
    }
}

fn db_err(error: sqlx::Error) -> RepoError {
    match error {
        sqlx::Error::RowNotFound => RepoError::NotFound,
        sqlx::Error::Database(ref db) if db.code().as_deref() == Some("23505") => {
            RepoError::Conflict("an MCP server with this name already exists".to_owned())
        }
        other => RepoError::Database(other.to_string()),
    }
}

/// Recursively strip per-execution tokens (never persisted).
fn scrub_execution_tokens(value: &Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.iter()
                .filter(|(key, _)| {
                    !key.eq_ignore_ascii_case("_execution_token")
                        && !key.eq_ignore_ascii_case("execution_token")
                })
                .map(|(key, entry)| (key.clone(), scrub_execution_tokens(entry)))
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.iter().map(scrub_execution_tokens).collect()),
        other => other.clone(),
    }
}

/// External MCP server repository backed by a Postgres pool.
#[derive(Clone)]
pub struct PgMcpServerRepository {
    pool: PgPool,
}

impl PgMcpServerRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    async fn fetch(&self, id: Uuid) -> Result<Option<McpServer>, RepoError> {
        let row = sqlx::query_as::<_, McpServerRow>(&format!(
            "SELECT {SERVER_COLUMNS} FROM mcp_servers WHERE id = $1"
        ))
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(row.map(McpServerRow::into_domain))
    }
}

#[async_trait]
impl McpServerRepository for PgMcpServerRepository {
    async fn create(&self, new: NewMcpServer) -> Result<McpServer, RepoError> {
        let row = sqlx::query_as::<_, McpServerRow>(&format!(
            "INSERT INTO mcp_servers (id, name, transport, config) \
             VALUES ($1, $2, $3, $4) RETURNING {SERVER_COLUMNS}"
        ))
        .bind(Uuid::now_v7())
        .bind(&new.name)
        .bind(new.transport.as_str())
        .bind(&new.config)
        .fetch_one(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(row.into_domain())
    }

    async fn get(&self, id: Uuid) -> Result<Option<McpServer>, RepoError> {
        self.fetch(id).await
    }

    async fn get_by_name(&self, name: &str) -> Result<Option<McpServer>, RepoError> {
        let row = sqlx::query_as::<_, McpServerRow>(&format!(
            "SELECT {SERVER_COLUMNS} FROM mcp_servers WHERE name = $1"
        ))
        .bind(name)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(row.map(McpServerRow::into_domain))
    }

    async fn list(&self) -> Result<Vec<McpServer>, RepoError> {
        let rows = sqlx::query_as::<_, McpServerRow>(&format!(
            "SELECT {SERVER_COLUMNS} FROM mcp_servers ORDER BY name, id"
        ))
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(rows.into_iter().map(McpServerRow::into_domain).collect())
    }

    async fn update(
        &self,
        id: Uuid,
        name: &str,
        transport: McpTransport,
        config: &Value,
        expected_version: Option<i32>,
    ) -> Result<McpServer, RepoError> {
        // Existence first so a missing id is NotFound, not a
        // spurious version conflict.
        if self.fetch(id).await?.is_none() {
            return Err(RepoError::NotFound);
        }
        let row = sqlx::query_as::<_, McpServerRow>(&format!(
            "UPDATE mcp_servers SET name = $2, transport = $3, config = $4, \
             version = version + 1, updated_at = now() \
             WHERE id = $1 AND ($5::bigint IS NULL OR version = $5) \
             RETURNING {SERVER_COLUMNS}"
        ))
        .bind(id)
        .bind(name)
        .bind(transport.as_str())
        .bind(config)
        .bind(expected_version)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)?;
        match row {
            Some(row) => Ok(row.into_domain()),
            None => {
                let current = self
                    .fetch(id)
                    .await?
                    .expect("existence checked above")
                    .version;
                Err(RepoError::VersionConflict {
                    expected: expected_version.unwrap_or_default(),
                    current,
                })
            }
        }
    }

    async fn transition(
        &self,
        id: Uuid,
        from: &[McpServerStatus],
        to: McpServerStatus,
        last_error: Option<&str>,
        capabilities: Option<&Value>,
    ) -> Result<Option<McpServer>, RepoError> {
        let from_strs: Vec<&str> = from.iter().map(|s| s.as_str()).collect();
        let row = sqlx::query_as::<_, McpServerRow>(&format!(
            "UPDATE mcp_servers SET status = $2, last_error = $3, \
             capabilities = COALESCE($4::jsonb, capabilities), updated_at = now() \
             WHERE id = $1 AND status = ANY($5::text[]) \
             RETURNING {SERVER_COLUMNS}"
        ))
        .bind(id)
        .bind(to.as_str())
        .bind(last_error)
        .bind(capabilities)
        .bind(&from_strs)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(row.map(McpServerRow::into_domain))
    }

    async fn update_status(
        &self,
        id: Uuid,
        to: McpServerStatus,
        last_error: Option<&str>,
        capabilities: Option<&Value>,
    ) -> Result<McpServer, RepoError> {
        let row = sqlx::query_as::<_, McpServerRow>(&format!(
            "UPDATE mcp_servers SET status = $2, last_error = $3, \
             capabilities = COALESCE($4::jsonb, capabilities), updated_at = now() \
             WHERE id = $1 RETURNING {SERVER_COLUMNS}"
        ))
        .bind(id)
        .bind(to.as_str())
        .bind(last_error)
        .bind(capabilities)
        .fetch_one(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(row.into_domain())
    }

    async fn delete(&self, id: Uuid) -> Result<bool, RepoError> {
        let result = sqlx::query("DELETE FROM mcp_servers WHERE id = $1")
            .bind(id)
            .execute(&self.pool)
            .await
            .map_err(db_err)?;
        Ok(result.rows_affected() > 0)
    }

    async fn delete_tools(&self, keys: &[String]) -> Result<(), RepoError> {
        if keys.is_empty() {
            return Ok(());
        }
        // agent_tools rows cascade via the tools FK (schema 0009).
        sqlx::query("DELETE FROM tools WHERE key = ANY($1::text[])")
            .bind(keys)
            .execute(&self.pool)
            .await
            .map_err(db_err)?;
        Ok(())
    }

    async fn record_tool_call(&self, call: NewMcpToolCall) -> Result<(), RepoError> {
        let args = scrub_execution_tokens(&call.args);
        let (status, result, error) = match (&call.result, &call.error) {
            (Some(result), _) => ("succeeded", Some(scrub_execution_tokens(result)), None),
            (None, Some(error)) => (
                "failed",
                None,
                Some(scrub_execution_tokens(&serde_json::json!(error))),
            ),
            (None, None) => ("succeeded", None, None),
        };
        sqlx::query(
            "INSERT INTO tool_calls \
             (id, execution_id, tool_key, args, result, status, risk, ended_at, error, server_name) \
             VALUES ($1, $2, $3, $4, $5, $6, 'medium', now(), $7, $8)",
        )
        .bind(Uuid::now_v7())
        .bind(call.execution_id)
        .bind(&call.tool_key)
        .bind(&args)
        .bind(&result)
        .bind(status)
        .bind(&error)
        .bind(&call.server_name)
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(())
    }
}
