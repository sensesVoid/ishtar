//! PostgreSQL-backed tool registry projection + agent tool
//! assignments (AGT-02).
//!
//! Semantics the rest of the system relies on:
//!
//! - `upsert` refreshes a tool's contract by `key` but preserves the
//!   stored `id`, `created_at`, and operator-controlled `enabled`
//!   flag — re-registering built-ins at startup never re-enables a
//!   tool an operator disabled, and never touches `agent_tools`.
//! - `assign` upserts the `(agent_id, tool_id)` row and reports
//!   unknown agents/tools as [`RepoError::NotFound`] (checked
//!   explicitly rather than surfacing driver FK errors).
//! - Deleting an agent or a tool cascades its assignments (schema).

use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use ishtar_core::ports::{
    AgentToolAssignment, NewToolRecord, RepoError, Risk, ToolDescriptor, ToolRecord, ToolRepository,
};
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

const TOOL_COLUMNS: &str = "id, key, name, description, input_schema, output_schema, \
     risk, handler, timeout_ms, enabled, created_at";
const ASSIGNMENT_COLUMNS: &str = "at.agent_id, at.tool_id, t.key AS tool_key, \
     at.config, at.enabled";

#[derive(sqlx::FromRow)]
struct ToolRow {
    id: Uuid,
    key: String,
    name: String,
    description: String,
    input_schema: Value,
    output_schema: Value,
    risk: String,
    handler: String,
    timeout_ms: i32,
    enabled: bool,
    created_at: DateTime<Utc>,
}

impl ToolRow {
    fn into_domain(self) -> ToolRecord {
        ToolRecord {
            id: self.id,
            descriptor: ToolDescriptor {
                key: self.key,
                name: self.name,
                description: self.description,
                input_schema: self.input_schema,
                output_schema: self.output_schema,
                risk: Risk::from_db(&self.risk),
                timeout: Duration::from_millis(u64::try_from(self.timeout_ms.max(0)).unwrap_or(0)),
            },
            handler: self.handler,
            enabled: self.enabled,
            created_at: self.created_at,
        }
    }
}

#[derive(sqlx::FromRow)]
struct AssignmentRow {
    agent_id: Uuid,
    tool_id: Uuid,
    tool_key: String,
    config: Value,
    enabled: bool,
}

impl AssignmentRow {
    fn into_domain(self) -> AgentToolAssignment {
        AgentToolAssignment {
            agent_id: self.agent_id,
            tool_id: self.tool_id,
            tool_key: self.tool_key,
            config: self.config,
            enabled: self.enabled,
        }
    }
}

/// Tool registry/assignment repository backed by a Postgres pool.
pub struct PgToolRepository {
    pool: PgPool,
}

impl PgToolRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    async fn assignment_for(
        &self,
        agent_id: Uuid,
        tool_id: Uuid,
    ) -> Result<AgentToolAssignment, RepoError> {
        let row = sqlx::query_as::<_, AssignmentRow>(&format!(
            "SELECT {ASSIGNMENT_COLUMNS} FROM agent_tools at \
             JOIN tools t ON t.id = at.tool_id \
             WHERE at.agent_id = $1 AND at.tool_id = $2"
        ))
        .bind(agent_id)
        .bind(tool_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)?;
        row.map(AssignmentRow::into_domain)
            .ok_or(RepoError::NotFound)
    }
}

fn db_err(error: sqlx::Error) -> RepoError {
    match error {
        sqlx::Error::RowNotFound => RepoError::NotFound,
        other => RepoError::Database(other.to_string()),
    }
}

#[async_trait]
impl ToolRepository for PgToolRepository {
    async fn upsert(&self, new: NewToolRecord) -> Result<ToolRecord, RepoError> {
        let descriptor = &new.descriptor;
        let timeout_ms = i32::try_from(descriptor.timeout_ms().min(u64::from(i32::MAX as u32)))
            .unwrap_or(i32::MAX);
        let row = sqlx::query_as::<_, ToolRow>(&format!(
            "INSERT INTO tools (id, key, name, description, input_schema, output_schema, \
             risk, handler, timeout_ms, enabled) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10) \
             ON CONFLICT (key) DO UPDATE SET \
               name = EXCLUDED.name, \
               description = EXCLUDED.description, \
               input_schema = EXCLUDED.input_schema, \
               output_schema = EXCLUDED.output_schema, \
               risk = EXCLUDED.risk, \
               handler = EXCLUDED.handler, \
               timeout_ms = EXCLUDED.timeout_ms \
             RETURNING {TOOL_COLUMNS}"
        ))
        .bind(Uuid::now_v7())
        .bind(&descriptor.key)
        .bind(&descriptor.name)
        .bind(&descriptor.description)
        .bind(&descriptor.input_schema)
        .bind(&descriptor.output_schema)
        .bind(descriptor.risk.as_str())
        .bind(&new.handler)
        .bind(timeout_ms)
        .bind(new.enabled)
        .fetch_one(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(row.into_domain())
    }

    async fn list(&self, enabled_only: bool) -> Result<Vec<ToolRecord>, RepoError> {
        let rows = if enabled_only {
            sqlx::query_as::<_, ToolRow>(&format!(
                "SELECT {TOOL_COLUMNS} FROM tools WHERE enabled = true ORDER BY key"
            ))
            .fetch_all(&self.pool)
            .await
        } else {
            sqlx::query_as::<_, ToolRow>(&format!("SELECT {TOOL_COLUMNS} FROM tools ORDER BY key"))
                .fetch_all(&self.pool)
                .await
        }
        .map_err(db_err)?;
        Ok(rows.into_iter().map(ToolRow::into_domain).collect())
    }

    async fn find_by_key(&self, key: &str) -> Result<Option<ToolRecord>, RepoError> {
        let row = sqlx::query_as::<_, ToolRow>(&format!(
            "SELECT {TOOL_COLUMNS} FROM tools WHERE key = $1"
        ))
        .bind(key)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(row.map(ToolRow::into_domain))
    }

    async fn set_enabled(&self, key: &str, enabled: bool) -> Result<ToolRecord, RepoError> {
        let row = sqlx::query_as::<_, ToolRow>(&format!(
            "UPDATE tools SET enabled = $2 WHERE key = $1 RETURNING {TOOL_COLUMNS}"
        ))
        .bind(key)
        .bind(enabled)
        .fetch_one(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(row.into_domain())
    }

    async fn assign(
        &self,
        agent_id: Uuid,
        tool_id: Uuid,
        config: Value,
        enabled: bool,
    ) -> Result<AgentToolAssignment, RepoError> {
        let agent: Option<Uuid> = sqlx::query_scalar("SELECT id FROM agents WHERE id = $1")
            .bind(agent_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(db_err)?;
        if agent.is_none() {
            return Err(RepoError::NotFound);
        }
        let tool: Option<Uuid> = sqlx::query_scalar("SELECT id FROM tools WHERE id = $1")
            .bind(tool_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(db_err)?;
        if tool.is_none() {
            return Err(RepoError::NotFound);
        }
        sqlx::query(
            "INSERT INTO agent_tools (agent_id, tool_id, config, enabled) \
             VALUES ($1, $2, $3, $4) \
             ON CONFLICT (agent_id, tool_id) DO UPDATE SET \
               config = EXCLUDED.config, enabled = EXCLUDED.enabled",
        )
        .bind(agent_id)
        .bind(tool_id)
        .bind(&config)
        .bind(enabled)
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        self.assignment_for(agent_id, tool_id).await
    }

    async fn unassign(&self, agent_id: Uuid, tool_id: Uuid) -> Result<bool, RepoError> {
        let result = sqlx::query("DELETE FROM agent_tools WHERE agent_id = $1 AND tool_id = $2")
            .bind(agent_id)
            .bind(tool_id)
            .execute(&self.pool)
            .await
            .map_err(db_err)?;
        Ok(result.rows_affected() > 0)
    }

    async fn list_agent_tools(
        &self,
        agent_id: Uuid,
    ) -> Result<Vec<AgentToolAssignment>, RepoError> {
        let rows = sqlx::query_as::<_, AssignmentRow>(&format!(
            "SELECT {ASSIGNMENT_COLUMNS} FROM agent_tools at \
             JOIN tools t ON t.id = at.tool_id \
             WHERE at.agent_id = $1 ORDER BY t.key"
        ))
        .bind(agent_id)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(rows.into_iter().map(AssignmentRow::into_domain).collect())
    }

    async fn agent_tool(
        &self,
        agent_id: Uuid,
        tool_key: &str,
    ) -> Result<Option<AgentToolAssignment>, RepoError> {
        let row = sqlx::query_as::<_, AssignmentRow>(&format!(
            "SELECT {ASSIGNMENT_COLUMNS} FROM agent_tools at \
             JOIN tools t ON t.id = at.tool_id \
             WHERE at.agent_id = $1 AND t.key = $2"
        ))
        .bind(agent_id)
        .bind(tool_key)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(row.map(AssignmentRow::into_domain))
    }
}
