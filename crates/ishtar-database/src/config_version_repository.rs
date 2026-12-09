//! PostgreSQL-backed generic configuration versions (EXT-02):
//! `config_versions` reads for workflow/schedule/project/settings,
//! the settings singleton store, and atomic project/settings
//! rollback. Agent history is read through
//! [`AgentRepository::list_versions`] (never duplicated here).
//!
//! Every write path that appends a snapshot does so in the entity
//! transaction, under the entity row lock (`FOR UPDATE`), so the
//! entity version, its events, and its `config_versions` row commit
//! or roll back together. Snapshots are sanitized again at insert
//! (defense in depth — callers sanitize too).

use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use ishtar_core::ports::{
    AgentRepoError, AgentRepository, ConfigRepoError, ConfigVersion, ConfigVersionRepository,
};
use ishtar_core::services::{CONFIG_ACTOR_UNKNOWN, SETTINGS_ENTITY_ID, sanitize_config_value};
use ishtar_events::EventBus;
use ishtar_protocol::{AggregateRef, EventEnvelope};
use serde_json::{Map, Value};
use sqlx::PgPool;
use uuid::Uuid;

use crate::project_repository::{
    ProjectRow, SELECT_COLUMNS as PROJECT_COLUMNS, project_snapshot, validate_fields,
};
use crate::tx::{AppendedEvent, NewEventRow, append_event};

/// Aggregate id for settings events: the singleton has no UUID row,
/// so the stable nil UUID marks it (payloads carry the real ids).
const SETTINGS_AGGREGATE_ID: Uuid = Uuid::nil();

#[derive(sqlx::FromRow)]
struct ConfigVersionRow {
    id: Uuid,
    entity_type: String,
    entity_id: String,
    version: i32,
    snapshot: Value,
    actor: String,
    created_at: DateTime<Utc>,
}

impl ConfigVersionRow {
    fn into_domain(self) -> ConfigVersion {
        ConfigVersion {
            id: self.id,
            entity_type: self.entity_type,
            entity_id: self.entity_id,
            version: self.version,
            snapshot: sanitize_config_value(&self.snapshot),
            actor: self.actor,
            created_at: self.created_at,
        }
    }
}

/// Append one scrubbed snapshot inside the caller's transaction.
/// Returns the inserted row id and `created_at`.
pub(crate) async fn insert_config_version(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    entity_type: &str,
    entity_id: &str,
    version: i32,
    snapshot: &Value,
    actor: &str,
) -> Result<(Uuid, DateTime<Utc>), sqlx::Error> {
    let snapshot = sanitize_config_value(snapshot);
    sqlx::query_as::<_, (Uuid, DateTime<Utc>)>(
        "INSERT INTO config_versions (id, entity_type, entity_id, version, snapshot, actor) \
         VALUES ($1, $2, $3, $4, $5, $6) RETURNING id, created_at",
    )
    .bind(Uuid::now_v7())
    .bind(entity_type)
    .bind(entity_id)
    .bind(version)
    .bind(&snapshot)
    .bind(actor)
    .fetch_one(&mut **tx)
    .await
}

fn db_err(error: sqlx::Error) -> ConfigRepoError {
    match error {
        sqlx::Error::RowNotFound => ConfigRepoError::NotFound,
        other => ConfigRepoError::Database(other.to_string()),
    }
}

fn validation(field: &str, message: impl Into<String>) -> ConfigRepoError {
    ConfigRepoError::Validation {
        field: field.to_owned(),
        message: message.into(),
    }
}

/// Postgres config-version repository.
pub struct PgConfigVersionRepository {
    pool: PgPool,
    bus: EventBus,
    agents: Option<Arc<dyn AgentRepository>>,
}

impl PgConfigVersionRepository {
    pub fn new(pool: PgPool, bus: EventBus) -> Self {
        Self {
            pool,
            bus,
            agents: None,
        }
    }

    /// Wire the agent repository behind the unified agent read model.
    pub fn with_agents(mut self, agents: Arc<dyn AgentRepository>) -> Self {
        self.agents = Some(agents);
        self
    }

    fn publish(&self, events: Vec<(NewEventRow, AppendedEvent)>) {
        // Persist before broadcast: only called after commit.
        for (event, appended) in events {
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

    fn agent_versions(&self) -> Result<&Arc<dyn AgentRepository>, ConfigRepoError> {
        self.agents.as_ref().ok_or_else(|| {
            ConfigRepoError::Database("agent versions unavailable (not wired)".to_owned())
        })
    }

    async fn agent_list(&self, entity_id: &str) -> Result<Vec<ConfigVersion>, ConfigRepoError> {
        let agent_id = Uuid::parse_str(entity_id)
            .map_err(|_| validation("entity_id", "entity_id must be a UUID"))?;
        let snapshots = self
            .agent_versions()?
            .list_versions(agent_id)
            .await
            .map_err(|error| match error {
                AgentRepoError::NotFound => ConfigRepoError::NotFound,
                AgentRepoError::Validation(message) => validation("entity_id", message),
                AgentRepoError::VersionConflict { .. } | AgentRepoError::Database(_) => {
                    ConfigRepoError::Database(error.to_string())
                }
            })?;
        let mut items: Vec<ConfigVersion> = snapshots
            .into_iter()
            .map(|snapshot| {
                let value = serde_json::to_value(&snapshot.snapshot)
                    .unwrap_or_else(|_| Value::Object(Map::new()));
                ConfigVersion {
                    id: snapshot.id,
                    entity_type: "agent".to_owned(),
                    entity_id: agent_id.to_string(),
                    version: snapshot.version,
                    snapshot: sanitize_config_value(&value),
                    actor: CONFIG_ACTOR_UNKNOWN.to_owned(),
                    created_at: snapshot.created_at,
                }
            })
            .collect();
        items.reverse();
        Ok(items)
    }

    async fn entity_exists(
        &self,
        entity_type: &str,
        entity_id: &str,
    ) -> Result<bool, ConfigRepoError> {
        let id = Uuid::parse_str(entity_id)
            .map_err(|_| validation("entity_id", "entity_id must be a UUID"))?;
        let table = match entity_type {
            "workflow" => "workflows",
            "schedule" => "scheduled_jobs",
            "project" => "projects",
            _ => return Ok(false),
        };
        let found: Option<Uuid> =
            sqlx::query_scalar(&format!("SELECT id FROM {table} WHERE id = $1"))
                .bind(id)
                .fetch_optional(&self.pool)
                .await
                .map_err(db_err)?;
        Ok(found.is_some())
    }

    async fn settings_current_version<'e, E>(executor: E) -> Result<i32, sqlx::Error>
    where
        E: sqlx::Executor<'e, Database = sqlx::Postgres>,
    {
        sqlx::query_scalar(
            "SELECT COALESCE(MAX(version), 0) FROM config_versions \
             WHERE entity_type = 'settings' AND entity_id = 'settings'",
        )
        .fetch_one(executor)
        .await
    }

    async fn lock_settings(
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            "SELECT pg_advisory_xact_lock(hashtextextended('config:settings:settings', 0))",
        )
        .execute(&mut **tx)
        .await?;
        Ok(())
    }

    async fn apply_settings_values(
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        sanitized: &Value,
    ) -> Result<(), sqlx::Error> {
        sqlx::query("DELETE FROM settings")
            .execute(&mut **tx)
            .await?;
        if let Some(object) = sanitized.as_object() {
            for (key, value) in object {
                sqlx::query("INSERT INTO settings (key, value) VALUES ($1, $2)")
                    .bind(key)
                    .bind(value)
                    .execute(&mut **tx)
                    .await?;
            }
        }
        Ok(())
    }
}

#[async_trait]
impl ConfigVersionRepository for PgConfigVersionRepository {
    async fn list_versions(
        &self,
        entity_type: &str,
        entity_id: &str,
    ) -> Result<Vec<ConfigVersion>, ConfigRepoError> {
        if entity_type == "agent" {
            return self.agent_list(entity_id).await;
        }
        if entity_type == "settings" && entity_id != SETTINGS_ENTITY_ID {
            return Err(ConfigRepoError::NotFound);
        }
        let rows = sqlx::query_as::<_, ConfigVersionRow>(
            "SELECT id, entity_type, entity_id, version, snapshot, actor, created_at \
             FROM config_versions WHERE entity_type = $1 AND entity_id = $2 \
             ORDER BY version DESC",
        )
        .bind(entity_type)
        .bind(entity_id)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        if rows.is_empty() && entity_type != "settings" {
            if !self.entity_exists(entity_type, entity_id).await? {
                return Err(ConfigRepoError::NotFound);
            }
            return Ok(Vec::new());
        }
        Ok(rows
            .into_iter()
            .map(ConfigVersionRow::into_domain)
            .collect())
    }

    async fn get_version(
        &self,
        entity_type: &str,
        entity_id: &str,
        version: i32,
    ) -> Result<ConfigVersion, ConfigRepoError> {
        if entity_type == "agent" {
            let items = self.agent_list(entity_id).await?;
            return items
                .into_iter()
                .find(|item| item.version == version)
                .ok_or(ConfigRepoError::NotFound);
        }
        let row = sqlx::query_as::<_, ConfigVersionRow>(
            "SELECT id, entity_type, entity_id, version, snapshot, actor, created_at \
             FROM config_versions WHERE entity_type = $1 AND entity_id = $2 AND version = $3",
        )
        .bind(entity_type)
        .bind(entity_id)
        .bind(version)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)?
        .ok_or(ConfigRepoError::NotFound)?;
        Ok(row.into_domain())
    }

    async fn current_version(
        &self,
        entity_type: &str,
        entity_id: &str,
    ) -> Result<Option<i32>, ConfigRepoError> {
        match entity_type {
            "agent" => {
                let agent_id = Uuid::parse_str(entity_id)
                    .map_err(|_| validation("entity_id", "entity_id must be a UUID"))?;
                let agent = self
                    .agent_versions()?
                    .get(agent_id)
                    .await
                    .map_err(|error| ConfigRepoError::Database(error.to_string()))?;
                Ok(agent.map(|agent| agent.version))
            }
            "settings" => {
                if entity_id != SETTINGS_ENTITY_ID {
                    return Err(ConfigRepoError::NotFound);
                }
                let version = Self::settings_current_version(&self.pool)
                    .await
                    .map_err(db_err)?;
                Ok(Some(version))
            }
            "workflow" | "schedule" | "project" => {
                let id = Uuid::parse_str(entity_id)
                    .map_err(|_| validation("entity_id", "entity_id must be a UUID"))?;
                let table = match entity_type {
                    "workflow" => "workflows",
                    "schedule" => "scheduled_jobs",
                    _ => "projects",
                };
                let version: Option<i32> =
                    sqlx::query_scalar(&format!("SELECT version FROM {table} WHERE id = $1"))
                        .bind(id)
                        .fetch_optional(&self.pool)
                        .await
                        .map_err(db_err)?;
                Ok(version)
            }
            _ => Err(validation(
                "entity_type",
                "entity_type must be one of workflow, schedule, project, settings, agent",
            )),
        }
    }

    async fn get_settings(&self) -> Result<(i32, Value), ConfigRepoError> {
        let version = Self::settings_current_version(&self.pool)
            .await
            .map_err(db_err)?;
        let rows: Vec<(String, Value)> =
            sqlx::query_as("SELECT key, value FROM settings ORDER BY key ASC")
                .fetch_all(&self.pool)
                .await
                .map_err(db_err)?;
        let mut object = Map::new();
        for (key, value) in rows {
            if !ishtar_core::services::is_secret_config_key(&key) {
                object.insert(key, sanitize_config_value(&value));
            }
        }
        Ok((version, Value::Object(object)))
    }

    async fn put_settings(
        &self,
        values: Value,
        expected_version: i32,
        actor: &str,
    ) -> Result<ConfigVersion, ConfigRepoError> {
        let values = sanitize_config_value(&values);
        let mut tx = self.pool.begin().await.map_err(db_err)?;
        Self::lock_settings(&mut tx).await.map_err(db_err)?;
        let current = Self::settings_current_version(&mut *tx)
            .await
            .map_err(db_err)?;
        if current != expected_version {
            return Err(ConfigRepoError::VersionConflict {
                expected: expected_version,
                current,
            });
        }
        Self::apply_settings_values(&mut tx, &values)
            .await
            .map_err(db_err)?;
        let new_version = current + 1;
        let (id, created_at) = insert_config_version(
            &mut tx,
            "settings",
            SETTINGS_ENTITY_ID,
            new_version,
            &values,
            actor,
        )
        .await
        .map_err(db_err)?;
        let mut published = Vec::new();
        for event_type in ["settings.updated", "config.versioned"] {
            let event = NewEventRow {
                id: Uuid::now_v7(),
                r#type: event_type.to_owned(),
                aggregate_type: "settings".to_owned(),
                aggregate_id: SETTINGS_AGGREGATE_ID,
                payload: serde_json::json!({
                    "entity_type": "settings",
                    "entity_id": SETTINGS_ENTITY_ID,
                    "version": new_version,
                    "actor": actor,
                }),
            };
            let appended = append_event(&mut *tx, &event).await.map_err(db_err)?;
            published.push((event, appended));
        }
        tx.commit().await.map_err(db_err)?;
        self.publish(published);
        Ok(ConfigVersion {
            id,
            entity_type: "settings".to_owned(),
            entity_id: SETTINGS_ENTITY_ID.to_owned(),
            version: new_version,
            snapshot: values,
            actor: actor.to_owned(),
            created_at,
        })
    }

    async fn rollback_simple(
        &self,
        entity_type: &str,
        entity_id: &str,
        target_version: i32,
        expected_version: i32,
        actor: &str,
    ) -> Result<ConfigVersion, ConfigRepoError> {
        match entity_type {
            "project" => {
                self.rollback_project(entity_id, target_version, expected_version, actor)
                    .await
            }
            "settings" => {
                self.rollback_settings(entity_id, target_version, expected_version, actor)
                    .await
            }
            _ => Err(validation(
                "entity_type",
                "rollback_simple handles project and settings only",
            )),
        }
    }
}

impl PgConfigVersionRepository {
    async fn rollback_project(
        &self,
        entity_id: &str,
        target_version: i32,
        expected_version: i32,
        actor: &str,
    ) -> Result<ConfigVersion, ConfigRepoError> {
        let id = Uuid::parse_str(entity_id)
            .map_err(|_| validation("entity_id", "entity_id must be a UUID"))?;
        let mut tx = self.pool.begin().await.map_err(db_err)?;
        let current = sqlx::query_as::<_, ProjectRow>(&format!(
            "SELECT {PROJECT_COLUMNS} FROM projects WHERE id = $1 FOR UPDATE"
        ))
        .bind(id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_err)?
        .ok_or(ConfigRepoError::NotFound)?;
        if current.version != expected_version {
            return Err(ConfigRepoError::VersionConflict {
                expected: expected_version,
                current: current.version,
            });
        }
        let snapshot: Value = sqlx::query_scalar(
            "SELECT snapshot FROM config_versions \
             WHERE entity_type = 'project' AND entity_id = $1 AND version = $2",
        )
        .bind(entity_id)
        .bind(target_version)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_err)?
        .ok_or_else(|| validation("version", format!("unknown version {target_version}")))?;
        let snapshot = sanitize_config_value(&snapshot);

        let name_raw = snapshot
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| validation("snapshot", "snapshot is missing a string 'name'"))?;
        let description = match snapshot.get("description") {
            None | Some(Value::Null) => None,
            Some(Value::String(text)) => Some(text.clone()),
            Some(_) => {
                return Err(validation(
                    "snapshot",
                    "snapshot 'description' must be a string or null",
                ));
            }
        };
        let instructions = snapshot
            .get("instructions")
            .and_then(Value::as_str)
            .ok_or_else(|| validation("snapshot", "snapshot is missing a string 'instructions'"))?;
        let name = validate_fields(name_raw, &description, instructions)
            .map_err(|error| validation("snapshot", error.to_string()))?;
        let status = snapshot
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("active");
        if status != "active" && status != "archived" {
            return Err(validation(
                "snapshot",
                format!("snapshot has unknown project status '{status}'"),
            ));
        }
        let metadata = match snapshot.get("metadata") {
            None | Some(Value::Null) => serde_json::json!({}),
            Some(value) if value.is_object() => sanitize_config_value(value),
            Some(_) => {
                return Err(validation(
                    "snapshot",
                    "snapshot 'metadata' must be an object",
                ));
            }
        };

        let new_version = current.version + 1;
        let row = sqlx::query_as::<_, ProjectRow>(&format!(
            "UPDATE projects SET name = $2, description = $3, instructions = $4, \
             status = $5, metadata = $6, version = $7, \
             archived_at = CASE WHEN $5 = 'archived' \
               THEN COALESCE(archived_at, now()) ELSE NULL END, \
             updated_at = now() WHERE id = $1 RETURNING {PROJECT_COLUMNS}"
        ))
        .bind(id)
        .bind(&name)
        .bind(&description)
        .bind(instructions)
        .bind(status)
        .bind(&metadata)
        .bind(new_version)
        .fetch_one(&mut *tx)
        .await
        .map_err(db_err)?;
        let project = row.into_domain();
        let applied_snapshot = project_snapshot(&project);
        let (row_id, created_at) = insert_config_version(
            &mut tx,
            "project",
            entity_id,
            new_version,
            &applied_snapshot,
            actor,
        )
        .await
        .map_err(db_err)?;

        let mut published = Vec::new();
        for (event_type, payload) in [
            (
                "project.updated",
                serde_json::json!({
                    "id": id,
                    "name": name,
                    "description": description,
                    "instructions": instructions,
                }),
            ),
            (
                "config.rollback",
                serde_json::json!({
                    "entity_type": "project",
                    "entity_id": entity_id,
                    "version": new_version,
                    "restored_from": target_version,
                    "actor": actor,
                }),
            ),
            (
                "config.versioned",
                serde_json::json!({
                    "entity_type": "project",
                    "entity_id": entity_id,
                    "version": new_version,
                    "actor": actor,
                }),
            ),
        ] {
            let event = NewEventRow {
                id: Uuid::now_v7(),
                r#type: event_type.to_owned(),
                aggregate_type: "project".to_owned(),
                aggregate_id: id,
                payload,
            };
            let appended = append_event(&mut *tx, &event).await.map_err(db_err)?;
            published.push((event, appended));
        }
        tx.commit().await.map_err(db_err)?;
        self.publish(published);
        Ok(ConfigVersion {
            id: row_id,
            entity_type: "project".to_owned(),
            entity_id: entity_id.to_owned(),
            version: new_version,
            snapshot: applied_snapshot,
            actor: actor.to_owned(),
            created_at,
        })
    }

    async fn rollback_settings(
        &self,
        entity_id: &str,
        target_version: i32,
        expected_version: i32,
        actor: &str,
    ) -> Result<ConfigVersion, ConfigRepoError> {
        if entity_id != SETTINGS_ENTITY_ID {
            return Err(ConfigRepoError::NotFound);
        }
        let mut tx = self.pool.begin().await.map_err(db_err)?;
        Self::lock_settings(&mut tx).await.map_err(db_err)?;
        let current = Self::settings_current_version(&mut *tx)
            .await
            .map_err(db_err)?;
        if current != expected_version {
            return Err(ConfigRepoError::VersionConflict {
                expected: expected_version,
                current,
            });
        }
        let snapshot: Value = sqlx::query_scalar(
            "SELECT snapshot FROM config_versions \
             WHERE entity_type = 'settings' AND entity_id = 'settings' AND version = $1",
        )
        .bind(target_version)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_err)?
        .ok_or_else(|| validation("version", format!("unknown version {target_version}")))?;
        let snapshot = sanitize_config_value(&snapshot);
        if !snapshot.is_object() {
            return Err(validation(
                "snapshot",
                "settings snapshot must be an object",
            ));
        }
        Self::apply_settings_values(&mut tx, &snapshot)
            .await
            .map_err(db_err)?;
        let new_version = current + 1;
        let (row_id, created_at) = insert_config_version(
            &mut tx,
            "settings",
            SETTINGS_ENTITY_ID,
            new_version,
            &snapshot,
            actor,
        )
        .await
        .map_err(db_err)?;
        let mut published = Vec::new();
        for (event_type, payload) in [
            (
                "settings.updated",
                serde_json::json!({
                    "entity_type": "settings",
                    "entity_id": SETTINGS_ENTITY_ID,
                    "version": new_version,
                    "actor": actor,
                }),
            ),
            (
                "config.rollback",
                serde_json::json!({
                    "entity_type": "settings",
                    "entity_id": SETTINGS_ENTITY_ID,
                    "version": new_version,
                    "restored_from": target_version,
                    "actor": actor,
                }),
            ),
            (
                "config.versioned",
                serde_json::json!({
                    "entity_type": "settings",
                    "entity_id": SETTINGS_ENTITY_ID,
                    "version": new_version,
                    "actor": actor,
                }),
            ),
        ] {
            let event = NewEventRow {
                id: Uuid::now_v7(),
                r#type: event_type.to_owned(),
                aggregate_type: "settings".to_owned(),
                aggregate_id: SETTINGS_AGGREGATE_ID,
                payload,
            };
            let appended = append_event(&mut *tx, &event).await.map_err(db_err)?;
            published.push((event, appended));
        }
        tx.commit().await.map_err(db_err)?;
        self.publish(published);
        Ok(ConfigVersion {
            id: row_id,
            entity_type: "settings".to_owned(),
            entity_id: SETTINGS_ENTITY_ID.to_owned(),
            version: new_version,
            snapshot,
            actor: actor.to_owned(),
            created_at,
        })
    }
}
