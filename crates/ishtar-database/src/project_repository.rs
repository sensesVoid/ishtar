//! PostgreSQL-backed project repository.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use ishtar_core::ports::{ProjectRepository, RepoError};
use ishtar_domain::project::{NewProject, Project, ProjectPatch, ProjectStatus};
use ishtar_events::EventBus;
use ishtar_protocol::{AggregateRef, EventEnvelope};
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

use crate::tx::{AppendedEvent, NewEventRow, append_event};

const MAX_NAME: usize = 120;
const MAX_DESCRIPTION: usize = 2_000;
const MAX_INSTRUCTIONS: usize = 50_000;

const SELECT_COLUMNS: &str = "id, name, description, instructions, status, metadata, \
     created_at, updated_at, archived_at";

/// SQLx row shape; `status` is decoded from the `TEXT` column.
#[derive(sqlx::FromRow)]
struct ProjectRow {
    id: Uuid,
    name: String,
    description: Option<String>,
    instructions: String,
    status: String,
    metadata: Value,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
    archived_at: Option<DateTime<Utc>>,
}

impl ProjectRow {
    fn into_domain(self) -> Project {
        Project {
            id: self.id,
            name: self.name,
            description: self.description,
            instructions: self.instructions,
            status: ProjectStatus::from_db(&self.status),
            metadata: self.metadata,
            created_at: self.created_at,
            updated_at: self.updated_at,
            archived_at: self.archived_at,
        }
    }
}

/// Project repository backed by a Postgres connection pool.
///
/// On create it writes the row and its `project.created` event in one
/// transaction, then publishes the committed envelope on the [`EventBus`] so
/// live SSE subscribers see it without waiting for a replay.
pub struct PgProjectRepository {
    pool: PgPool,
    bus: EventBus,
}

impl PgProjectRepository {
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

/// Map a SQLx error, translating a missing row into [`RepoError::NotFound`].
fn db_err(error: sqlx::Error) -> RepoError {
    match error {
        sqlx::Error::RowNotFound => RepoError::NotFound,
        other => RepoError::Database(other.to_string()),
    }
}

/// Validate the merged (post-patch) field values the same way a create is
/// validated, so callers get a `422`-style error instead of a driver error.
fn validate_fields(
    name: &str,
    description: &Option<String>,
    instructions: &str,
) -> Result<String, RepoError> {
    let name = name.trim();
    let name_len = name.chars().count();
    if name_len == 0 {
        return Err(RepoError::Validation("name must not be blank".to_owned()));
    }
    if name_len > MAX_NAME {
        return Err(RepoError::Validation(format!(
            "name must be at most {MAX_NAME} characters"
        )));
    }
    if let Some(description) = description
        && description.chars().count() > MAX_DESCRIPTION
    {
        return Err(RepoError::Validation(format!(
            "description must be at most {MAX_DESCRIPTION} characters"
        )));
    }
    if instructions.chars().count() > MAX_INSTRUCTIONS {
        return Err(RepoError::Validation(format!(
            "instructions must be at most {MAX_INSTRUCTIONS} characters"
        )));
    }
    Ok(name.to_owned())
}

/// Validate a new project the same way the DB check constraints do, so callers
/// get a `422`-style error instead of a driver error.
fn validate(new: &NewProject) -> Result<(), RepoError> {
    let name = new.name.trim();
    let name_len = name.chars().count();
    if name_len == 0 {
        return Err(RepoError::Validation("name must not be blank".to_owned()));
    }
    if name_len > MAX_NAME {
        return Err(RepoError::Validation(format!(
            "name must be at most {MAX_NAME} characters"
        )));
    }
    if let Some(description) = &new.description
        && description.chars().count() > MAX_DESCRIPTION
    {
        return Err(RepoError::Validation(format!(
            "description must be at most {MAX_DESCRIPTION} characters"
        )));
    }
    if new.instructions.chars().count() > MAX_INSTRUCTIONS {
        return Err(RepoError::Validation(format!(
            "instructions must be at most {MAX_INSTRUCTIONS} characters"
        )));
    }
    Ok(())
}

#[async_trait]
impl ProjectRepository for PgProjectRepository {
    async fn create(&self, new: NewProject) -> Result<Project, RepoError> {
        validate(&new)?;

        let name = new.name.trim().to_owned();
        let description = new.description;
        let instructions = new.instructions;
        let id = Uuid::now_v7();

        // Insert the project and its `project.created` event atomically.
        let mut tx = self.pool.begin().await.map_err(db_err)?;
        let row = sqlx::query_as::<_, ProjectRow>(&format!(
            "INSERT INTO projects (id, name, description, instructions) \
             VALUES ($1, $2, $3, $4) RETURNING {SELECT_COLUMNS}"
        ))
        .bind(id)
        .bind(&name)
        .bind(&description)
        .bind(&instructions)
        .fetch_one(&mut *tx)
        .await
        .map_err(db_err)?;

        let event = NewEventRow {
            id: Uuid::now_v7(),
            r#type: "project.created".to_owned(),
            aggregate_type: "project".to_owned(),
            aggregate_id: id,
            payload: serde_json::json!({ "id": id, "name": name }),
        };
        let appended = append_event(&mut *tx, &event).await.map_err(db_err)?;

        tx.commit().await.map_err(db_err)?;

        // Persist before broadcast: only publish once the transaction is durable.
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

        Ok(row.into_domain())
    }

    async fn get(&self, id: Uuid) -> Result<Option<Project>, RepoError> {
        let row = sqlx::query_as::<_, ProjectRow>(&format!(
            "SELECT {SELECT_COLUMNS} FROM projects WHERE id = $1"
        ))
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(row.map(ProjectRow::into_domain))
    }

    async fn list(&self, include_archived: bool) -> Result<Vec<Project>, RepoError> {
        let rows = if include_archived {
            sqlx::query_as::<_, ProjectRow>(&format!(
                "SELECT {SELECT_COLUMNS} FROM projects ORDER BY created_at DESC"
            ))
            .fetch_all(&self.pool)
            .await
            .map_err(db_err)?
        } else {
            sqlx::query_as::<_, ProjectRow>(&format!(
                "SELECT {SELECT_COLUMNS} FROM projects \
                 WHERE status = 'active' ORDER BY created_at DESC"
            ))
            .fetch_all(&self.pool)
            .await
            .map_err(db_err)?
        };
        Ok(rows.into_iter().map(ProjectRow::into_domain).collect())
    }

    async fn update(&self, id: Uuid, patch: ProjectPatch) -> Result<Project, RepoError> {
        let mut tx = self.pool.begin().await.map_err(db_err)?;
        let current = sqlx::query_as::<_, ProjectRow>(&format!(
            "SELECT {SELECT_COLUMNS} FROM projects WHERE id = $1 FOR UPDATE"
        ))
        .bind(id)
        .fetch_one(&mut *tx)
        .await
        .map_err(db_err)?;

        let description = match &patch.description {
            Some(description) => description.clone(),
            None => current.description.clone(),
        };
        let name = validate_fields(
            patch.name.as_deref().unwrap_or(&current.name),
            &description,
            patch
                .instructions
                .as_deref()
                .unwrap_or(&current.instructions),
        )?;
        let instructions = patch.instructions.unwrap_or(current.instructions);

        let row = sqlx::query_as::<_, ProjectRow>(&format!(
            "UPDATE projects SET name = $2, description = $3, instructions = $4, \
             updated_at = now() WHERE id = $1 RETURNING {SELECT_COLUMNS}"
        ))
        .bind(id)
        .bind(&name)
        .bind(&description)
        .bind(&instructions)
        .fetch_one(&mut *tx)
        .await
        .map_err(db_err)?;

        let event = NewEventRow {
            id: Uuid::now_v7(),
            r#type: "project.updated".to_owned(),
            aggregate_type: "project".to_owned(),
            aggregate_id: id,
            payload: serde_json::json!({
                "id": id,
                "name": name,
                "description": description,
                "instructions": instructions,
            }),
        };
        let appended = append_event(&mut *tx, &event).await.map_err(db_err)?;
        tx.commit().await.map_err(db_err)?;
        self.publish(event, appended);
        Ok(row.into_domain())
    }

    async fn archive(&self, id: Uuid) -> Result<Project, RepoError> {
        let mut tx = self.pool.begin().await.map_err(db_err)?;
        let row = sqlx::query_as::<_, ProjectRow>(&format!(
            "UPDATE projects SET status = 'archived', \
             archived_at = COALESCE(archived_at, now()), updated_at = now() \
             WHERE id = $1 RETURNING {SELECT_COLUMNS}"
        ))
        .bind(id)
        .fetch_one(&mut *tx)
        .await
        .map_err(db_err)?;

        let event = NewEventRow {
            id: Uuid::now_v7(),
            r#type: "project.archived".to_owned(),
            aggregate_type: "project".to_owned(),
            aggregate_id: id,
            payload: serde_json::json!({
                "id": id,
                "name": row.name,
                "status": "archived",
            }),
        };
        let appended = append_event(&mut *tx, &event).await.map_err(db_err)?;
        tx.commit().await.map_err(db_err)?;
        self.publish(event, appended);
        Ok(row.into_domain())
    }
}
