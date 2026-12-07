//! PostgreSQL-backed agent repository (AGT-01).
//!
//! Writes follow the phase-0 pattern: the agent row, its immutable
//! `agent_versions` snapshot, and the domain event commit in one
//! transaction; the event is published on the bus only after commit.
//! Optimistic concurrency is enforced under a row lock: a stale
//! `expected_version` returns [`AgentRepoError::VersionConflict`] with
//! the current version and writes nothing.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use ishtar_core::ports::{AgentPage, AgentRepoError, AgentRepository};
use ishtar_domain::agent::{Agent, AgentConfig, AgentSnapshot, AgentStatus, MemoryScope};
use ishtar_events::EventBus;
use ishtar_protocol::{AggregateRef, EventEnvelope};
use serde_json::Value;
use sqlx::{PgPool, QueryBuilder};
use uuid::Uuid;

use crate::tx::{AppendedEvent, NewEventRow, append_event};

const SELECT_COLUMNS: &str = "id, name, description, role, instructions, \
     model_provider, model_id, skill_ids, memory_scope, permissions, limits, \
     status, version, created_at, updated_at";

/// SQLx row shape; `status`/`memory_scope` decode from the TEXT columns.
#[derive(sqlx::FromRow)]
struct AgentRow {
    id: Uuid,
    name: String,
    description: Option<String>,
    role: Option<String>,
    instructions: String,
    model_provider: Option<String>,
    model_id: Option<String>,
    skill_ids: Vec<i64>,
    memory_scope: String,
    permissions: Value,
    limits: Value,
    status: String,
    version: i32,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

impl AgentRow {
    fn into_domain(self) -> Agent {
        Agent {
            id: self.id,
            name: self.name,
            description: self.description,
            role: self.role,
            instructions: self.instructions,
            model_provider: self.model_provider,
            model_id: self.model_id,
            skill_ids: self.skill_ids,
            memory_scope: MemoryScope::from_db(&self.memory_scope),
            permissions: self.permissions,
            limits: self.limits,
            status: AgentStatus::from_db(&self.status),
            version: self.version,
            created_at: self.created_at,
            updated_at: self.updated_at,
        }
    }
}

/// SQLx row shape for `agent_versions`.
#[derive(sqlx::FromRow)]
struct AgentVersionRow {
    id: Uuid,
    agent_id: Uuid,
    version: i32,
    snapshot: Value,
    created_at: DateTime<Utc>,
}

impl AgentVersionRow {
    fn into_domain(self) -> Result<AgentSnapshot, AgentRepoError> {
        let snapshot: AgentConfig = serde_json::from_value(self.snapshot).map_err(|error| {
            AgentRepoError::Database(format!("invalid agent snapshot: {error}"))
        })?;
        Ok(AgentSnapshot {
            id: self.id,
            agent_id: self.agent_id,
            version: self.version,
            snapshot,
            created_at: self.created_at,
        })
    }
}

/// Agent repository backed by a Postgres connection pool.
pub struct PgAgentRepository {
    pool: PgPool,
    bus: EventBus,
}

impl PgAgentRepository {
    pub fn new(pool: PgPool, bus: EventBus) -> Self {
        Self { pool, bus }
    }

    fn publish(&self, event: NewEventRow, appended: AppendedEvent) {
        // Persist before broadcast: only called after the transaction commits.
        self.bus.publish(&EventEnvelope {
            id: event.id,
            seq: appended.seq,
            r#type: event.r#type,
            occurred_at: appended.occurred_at,
            aggregate: AggregateRef {
                r#type: event.aggregate_type,
                id: event.aggregate_id,
            },
            data: event.payload,
        });
    }
}

/// Map a SQLx error into the port error.
fn db_err(error: sqlx::Error) -> AgentRepoError {
    match error {
        sqlx::Error::RowNotFound => AgentRepoError::NotFound,
        other => AgentRepoError::Database(other.to_string()),
    }
}

/// The event payload for an agent write: identity and bookkeeping only.
/// Instructions, permissions, and limits stay in the snapshot; skill
/// ids are references — skill content never appears in events.
fn event_payload(agent: &Agent) -> Value {
    serde_json::json!({
        "id": agent.id,
        "name": agent.name,
        "version": agent.version,
        "status": agent.status.as_str(),
        "skill_ids": agent.skill_ids,
        "memory_scope": agent.memory_scope.as_str(),
    })
}

#[async_trait]
impl AgentRepository for PgAgentRepository {
    async fn create(&self, config: AgentConfig) -> Result<Agent, AgentRepoError> {
        let id = Uuid::now_v7();
        let snapshot = serde_json::to_value(&config)
            .map_err(|error| AgentRepoError::Database(error.to_string()))?;

        let mut tx = self.pool.begin().await.map_err(db_err)?;
        let row = sqlx::query_as::<_, AgentRow>(&format!(
            "INSERT INTO agents (id, name, description, role, instructions, \
             model_provider, model_id, skill_ids, memory_scope, permissions, limits, status) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12) \
             RETURNING {SELECT_COLUMNS}"
        ))
        .bind(id)
        .bind(&config.name)
        .bind(&config.description)
        .bind(&config.role)
        .bind(&config.instructions)
        .bind(&config.model_provider)
        .bind(&config.model_id)
        .bind(&config.skill_ids)
        .bind(config.memory_scope.as_str())
        .bind(&config.permissions)
        .bind(&config.limits)
        .bind(config.status.as_str())
        .fetch_one(&mut *tx)
        .await
        .map_err(db_err)?;
        let agent = row.into_domain();

        sqlx::query(
            "INSERT INTO agent_versions (id, agent_id, version, snapshot) \
             VALUES ($1, $2, 1, $3)",
        )
        .bind(Uuid::now_v7())
        .bind(id)
        .bind(&snapshot)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;

        let event = NewEventRow {
            id: Uuid::now_v7(),
            r#type: "agent.created".to_owned(),
            aggregate_type: "agent".to_owned(),
            aggregate_id: id,
            payload: event_payload(&agent),
        };
        let appended = append_event(&mut *tx, &event).await.map_err(db_err)?;
        tx.commit().await.map_err(db_err)?;
        self.publish(event, appended);
        Ok(agent)
    }

    async fn get(&self, id: Uuid) -> Result<Option<Agent>, AgentRepoError> {
        let row = sqlx::query_as::<_, AgentRow>(&format!(
            "SELECT {SELECT_COLUMNS} FROM agents WHERE id = $1"
        ))
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(row.map(AgentRow::into_domain))
    }

    async fn list(
        &self,
        status: Option<AgentStatus>,
        cursor: Option<Uuid>,
        limit: u32,
    ) -> Result<AgentPage, AgentRepoError> {
        if let Some(cursor) = cursor {
            let exists: Option<Uuid> = sqlx::query_scalar("SELECT id FROM agents WHERE id = $1")
                .bind(cursor)
                .fetch_optional(&self.pool)
                .await
                .map_err(db_err)?;
            if exists.is_none() {
                return Err(AgentRepoError::Validation(format!(
                    "invalid cursor '{cursor}'"
                )));
            }
        }

        let mut query =
            QueryBuilder::new(format!("SELECT {SELECT_COLUMNS} FROM agents WHERE 1 = 1"));
        if let Some(status) = status {
            query.push(" AND status = ").push_bind(status.as_str());
        }
        if let Some(cursor) = cursor {
            query
                .push(" AND (created_at, id) < (SELECT created_at, id FROM agents WHERE id = ")
                .push_bind(cursor)
                .push(")");
        }
        query
            .push(" ORDER BY created_at DESC, id DESC LIMIT ")
            .push_bind(i64::from(limit) + 1);
        let rows: Vec<AgentRow> = query
            .build_query_as()
            .fetch_all(&self.pool)
            .await
            .map_err(db_err)?;

        let mut items: Vec<Agent> = rows.into_iter().map(AgentRow::into_domain).collect();
        let next_cursor = if items.len() > limit as usize {
            items.truncate(limit as usize);
            items.last().map(|agent| agent.id)
        } else {
            None
        };
        Ok(AgentPage { items, next_cursor })
    }

    async fn update(
        &self,
        id: Uuid,
        expected_version: i32,
        config: AgentConfig,
    ) -> Result<Agent, AgentRepoError> {
        let snapshot = serde_json::to_value(&config)
            .map_err(|error| AgentRepoError::Database(error.to_string()))?;

        let mut tx = self.pool.begin().await.map_err(db_err)?;
        let current = sqlx::query_as::<_, AgentRow>(&format!(
            "SELECT {SELECT_COLUMNS} FROM agents WHERE id = $1 FOR UPDATE"
        ))
        .bind(id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_err)?;
        let Some(current) = current else {
            return Err(AgentRepoError::NotFound);
        };
        if current.version != expected_version {
            return Err(AgentRepoError::VersionConflict {
                expected: expected_version,
                current: current.version,
            });
        }
        let new_version = expected_version + 1;

        let row = sqlx::query_as::<_, AgentRow>(&format!(
            "UPDATE agents SET name = $2, description = $3, role = $4, \
             instructions = $5, model_provider = $6, model_id = $7, \
             skill_ids = $8, memory_scope = $9, permissions = $10, limits = $11, \
             status = $12, version = $13, updated_at = now() \
             WHERE id = $1 RETURNING {SELECT_COLUMNS}"
        ))
        .bind(id)
        .bind(&config.name)
        .bind(&config.description)
        .bind(&config.role)
        .bind(&config.instructions)
        .bind(&config.model_provider)
        .bind(&config.model_id)
        .bind(&config.skill_ids)
        .bind(config.memory_scope.as_str())
        .bind(&config.permissions)
        .bind(&config.limits)
        .bind(config.status.as_str())
        .bind(new_version)
        .fetch_one(&mut *tx)
        .await
        .map_err(db_err)?;
        let agent = row.into_domain();

        sqlx::query(
            "INSERT INTO agent_versions (id, agent_id, version, snapshot) \
             VALUES ($1, $2, $3, $4)",
        )
        .bind(Uuid::now_v7())
        .bind(id)
        .bind(new_version)
        .bind(&snapshot)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;

        let mut payload = event_payload(&agent);
        payload["expected_version"] = serde_json::json!(expected_version);
        let event = NewEventRow {
            id: Uuid::now_v7(),
            r#type: "agent.updated".to_owned(),
            aggregate_type: "agent".to_owned(),
            aggregate_id: id,
            payload,
        };
        let appended = append_event(&mut *tx, &event).await.map_err(db_err)?;
        tx.commit().await.map_err(db_err)?;
        self.publish(event, appended);
        Ok(agent)
    }

    async fn set_status(
        &self,
        id: Uuid,
        expected_version: Option<i32>,
        status: AgentStatus,
    ) -> Result<Agent, AgentRepoError> {
        let mut tx = self.pool.begin().await.map_err(db_err)?;
        let current = sqlx::query_as::<_, AgentRow>(&format!(
            "SELECT {SELECT_COLUMNS} FROM agents WHERE id = $1 FOR UPDATE"
        ))
        .bind(id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_err)?;
        let Some(current) = current else {
            return Err(AgentRepoError::NotFound);
        };
        if let Some(expected) = expected_version
            && expected != current.version
        {
            return Err(AgentRepoError::VersionConflict {
                expected,
                current: current.version,
            });
        }
        let new_version = current.version + 1;
        let agent_before = current.into_domain();
        let mut config = agent_before.config();
        config.status = status;

        let row = sqlx::query_as::<_, AgentRow>(&format!(
            "UPDATE agents SET status = $2, version = $3, updated_at = now() \
             WHERE id = $1 RETURNING {SELECT_COLUMNS}"
        ))
        .bind(id)
        .bind(status.as_str())
        .bind(new_version)
        .fetch_one(&mut *tx)
        .await
        .map_err(db_err)?;
        let agent = row.into_domain();

        let snapshot = serde_json::to_value(&config)
            .map_err(|error| AgentRepoError::Database(error.to_string()))?;
        sqlx::query(
            "INSERT INTO agent_versions (id, agent_id, version, snapshot) \
             VALUES ($1, $2, $3, $4)",
        )
        .bind(Uuid::now_v7())
        .bind(id)
        .bind(new_version)
        .bind(&snapshot)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;

        let event = NewEventRow {
            id: Uuid::now_v7(),
            r#type: "agent.updated".to_owned(),
            aggregate_type: "agent".to_owned(),
            aggregate_id: id,
            payload: event_payload(&agent),
        };
        let appended = append_event(&mut *tx, &event).await.map_err(db_err)?;
        tx.commit().await.map_err(db_err)?;
        self.publish(event, appended);
        Ok(agent)
    }

    async fn list_versions(&self, id: Uuid) -> Result<Vec<AgentSnapshot>, AgentRepoError> {
        let exists: Option<Uuid> = sqlx::query_scalar("SELECT id FROM agents WHERE id = $1")
            .bind(id)
            .fetch_optional(&self.pool)
            .await
            .map_err(db_err)?;
        if exists.is_none() {
            return Err(AgentRepoError::NotFound);
        }
        let rows = sqlx::query_as::<_, AgentVersionRow>(
            "SELECT id, agent_id, version, snapshot, created_at FROM agent_versions \
             WHERE agent_id = $1 ORDER BY version ASC",
        )
        .bind(id)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        rows.into_iter().map(AgentVersionRow::into_domain).collect()
    }
}
