//! PostgreSQL-backed session repository.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use ishtar_core::ports::{RepoError, SessionRepository};
use ishtar_domain::session::{NewSession, Session, SessionStatus};
use ishtar_events::EventBus;
use ishtar_protocol::{AggregateRef, EventEnvelope};
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

use crate::tx::{NewEventRow, append_event, db_err};

const MAX_TITLE: usize = 200;

const SELECT_COLUMNS: &str = "id, project_id, title, opencode_session_id, model_provider, \
     model_id, status, metadata, created_at, updated_at, archived_at";

/// SQLx row shape; `status` is decoded from the `TEXT` column.
#[derive(sqlx::FromRow)]
struct SessionRow {
    id: Uuid,
    project_id: Option<Uuid>,
    title: String,
    opencode_session_id: Option<String>,
    model_provider: Option<String>,
    model_id: Option<String>,
    status: String,
    metadata: Value,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
    archived_at: Option<DateTime<Utc>>,
}

impl SessionRow {
    fn into_domain(self) -> Session {
        Session {
            id: self.id,
            project_id: self.project_id,
            title: self.title,
            opencode_session_id: self.opencode_session_id,
            model_provider: self.model_provider,
            model_id: self.model_id,
            status: SessionStatus::from_db(&self.status),
            metadata: self.metadata,
            created_at: self.created_at,
            updated_at: self.updated_at,
            archived_at: self.archived_at,
        }
    }
}

/// Session repository backed by a Postgres connection pool.
///
/// On create it writes the row and its `session.created` event in one
/// transaction, then publishes the committed envelope on the [`EventBus`].
pub struct PgSessionRepository {
    pool: PgPool,
    bus: EventBus,
}

impl PgSessionRepository {
    pub fn new(pool: PgPool, bus: EventBus) -> Self {
        Self { pool, bus }
    }
}

fn validate(new: &NewSession) -> Result<(), RepoError> {
    let title_len = new.title.trim().chars().count();
    if title_len == 0 {
        return Err(RepoError::Validation("title must not be blank".to_owned()));
    }
    if title_len > MAX_TITLE {
        return Err(RepoError::Validation(format!(
            "title must be at most {MAX_TITLE} characters"
        )));
    }
    Ok(())
}

#[async_trait]
impl SessionRepository for PgSessionRepository {
    async fn create(&self, new: NewSession) -> Result<Session, RepoError> {
        validate(&new)?;

        let title = new.title.trim().to_owned();
        let project_id = new.project_id;
        let opencode_session_id = new.opencode_session_id;
        let model_provider = new.model_provider;
        let model_id = new.model_id;
        let metadata = new.metadata;
        let id = Uuid::now_v7();

        // Insert the session and its `session.created` event atomically.
        let mut tx = self.pool.begin().await.map_err(db_err)?;
        let row = sqlx::query_as::<_, SessionRow>(&format!(
            "INSERT INTO sessions \
             (id, project_id, title, opencode_session_id, model_provider, model_id, metadata) \
             VALUES ($1, $2, $3, $4, $5, $6, $7) RETURNING {SELECT_COLUMNS}"
        ))
        .bind(id)
        .bind(project_id)
        .bind(&title)
        .bind(&opencode_session_id)
        .bind(&model_provider)
        .bind(&model_id)
        .bind(&metadata)
        .fetch_one(&mut *tx)
        .await
        .map_err(db_err)?;

        let event = NewEventRow {
            id: Uuid::now_v7(),
            r#type: "session.created".to_owned(),
            aggregate_type: "session".to_owned(),
            aggregate_id: id,
            payload: serde_json::json!({ "id": id, "title": title, "project_id": project_id }),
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

    async fn get(&self, id: Uuid) -> Result<Option<Session>, RepoError> {
        let row = sqlx::query_as::<_, SessionRow>(&format!(
            "SELECT {SELECT_COLUMNS} FROM sessions WHERE id = $1"
        ))
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(row.map(SessionRow::into_domain))
    }

    async fn list(
        &self,
        project_id: Option<Uuid>,
        include_archived: bool,
    ) -> Result<Vec<Session>, RepoError> {
        let rows = match (project_id, include_archived) {
            (Some(project), true) => sqlx::query_as::<_, SessionRow>(&format!(
                "SELECT {SELECT_COLUMNS} FROM sessions WHERE project_id = $1 \
                     ORDER BY updated_at DESC"
            ))
            .bind(project)
            .fetch_all(&self.pool)
            .await
            .map_err(db_err)?,
            (Some(project), false) => sqlx::query_as::<_, SessionRow>(&format!(
                "SELECT {SELECT_COLUMNS} FROM sessions \
                     WHERE project_id = $1 AND status = 'active' ORDER BY updated_at DESC"
            ))
            .bind(project)
            .fetch_all(&self.pool)
            .await
            .map_err(db_err)?,
            (None, true) => sqlx::query_as::<_, SessionRow>(&format!(
                "SELECT {SELECT_COLUMNS} FROM sessions ORDER BY updated_at DESC"
            ))
            .fetch_all(&self.pool)
            .await
            .map_err(db_err)?,
            (None, false) => sqlx::query_as::<_, SessionRow>(&format!(
                "SELECT {SELECT_COLUMNS} FROM sessions \
                     WHERE status = 'active' ORDER BY updated_at DESC"
            ))
            .fetch_all(&self.pool)
            .await
            .map_err(db_err)?,
        };
        Ok(rows.into_iter().map(SessionRow::into_domain).collect())
    }
}
