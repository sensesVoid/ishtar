//! PostgreSQL-backed session repository.
//!
//! `create` is the bare provisioning insert used by `SessionService`;
//! `mark_active` / `mark_failed` record the gateway outcome. Those methods,
//! `rename`, `archive`, and `restore` each write the row change and its
//! domain event in one transaction, then publish the committed envelope on
//! the [`EventBus`] (persist before broadcast).

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use ishtar_core::ports::{RepoError, SessionRepository};
use ishtar_domain::session::{NewSession, Session, SessionStatus};
use ishtar_events::EventBus;
use ishtar_protocol::{AggregateRef, EventEnvelope};
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

use crate::tx::{AppendedEvent, NewEventRow, append_event};

const MAX_TITLE: usize = 200;

const SELECT_COLUMNS: &str = "id, project_id, title, opencode_session_id, model_provider, \
     model_id, status, metadata, last_error, last_message_at, created_at, updated_at, archived_at";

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
    last_error: Option<String>,
    last_message_at: Option<DateTime<Utc>>,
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
            last_error: self.last_error,
            last_message_at: self.last_message_at,
            created_at: self.created_at,
            updated_at: self.updated_at,
            archived_at: self.archived_at,
        }
    }
}

/// Session repository backed by a Postgres connection pool.
pub struct PgSessionRepository {
    pool: PgPool,
    bus: EventBus,
}

impl PgSessionRepository {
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

/// Map a SQLx error, translating the Postgres unique-violation code into a
/// conflict naming `what` (for the duplicate `opencode_session_id` case).
fn map_err(error: sqlx::Error, what: &str) -> RepoError {
    match &error {
        sqlx::Error::RowNotFound => RepoError::NotFound,
        sqlx::Error::Database(db) if db.code().as_deref() == Some("23505") => {
            RepoError::Conflict(format!("{what} already exists"))
        }
        _ => RepoError::Database(error.to_string()),
    }
}

fn db_err(error: sqlx::Error) -> RepoError {
    map_err(error, "session")
}

fn validate_title(title: &str) -> Result<String, RepoError> {
    let trimmed = title.trim();
    let len = trimmed.chars().count();
    if len == 0 {
        return Err(RepoError::Validation("title must not be blank".to_owned()));
    }
    if len > MAX_TITLE {
        return Err(RepoError::Validation(format!(
            "title must be at most {MAX_TITLE} characters"
        )));
    }
    Ok(trimmed.to_owned())
}

fn validate(new: &NewSession) -> Result<(), RepoError> {
    validate_title(&new.title)?;
    Ok(())
}

#[async_trait]
impl SessionRepository for PgSessionRepository {
    async fn create(&self, new: NewSession) -> Result<Session, RepoError> {
        validate(&new)?;

        let title = new.title.trim().to_owned();
        let id = Uuid::now_v7();

        // Bare insert (no event yet): the lifecycle service appends
        // `session.created` / `session.failed` when the gateway outcome is
        // known. Status comes from the caller (`provisioning` normally).
        let row = sqlx::query_as::<_, SessionRow>(&format!(
            "INSERT INTO sessions \
             (id, project_id, title, opencode_session_id, model_provider, model_id, status, metadata) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8) RETURNING {SELECT_COLUMNS}"
        ))
        .bind(id)
        .bind(new.project_id)
        .bind(&title)
        .bind(&new.opencode_session_id)
        .bind(&new.model_provider)
        .bind(&new.model_id)
        .bind(new.status.as_str())
        .bind(&new.metadata)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| map_err(e, "opencode_session_id"))?;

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

    async fn get_by_opencode_session_id(
        &self,
        opencode_session_id: &str,
    ) -> Result<Option<Session>, RepoError> {
        let row = sqlx::query_as::<_, SessionRow>(&format!(
            "SELECT {SELECT_COLUMNS} FROM sessions WHERE opencode_session_id = $1"
        ))
        .bind(opencode_session_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(row.map(SessionRow::into_domain))
    }

    async fn list(
        &self,
        project_id: Option<Uuid>,
        status: Option<SessionStatus>,
    ) -> Result<Vec<Session>, RepoError> {
        // `status = None` hides archived rows; the other three statuses
        // (provisioning/active/failed) stay visible because the user may
        // need to act on them.
        let rows = match (project_id, status) {
            (Some(project), Some(status)) => sqlx::query_as::<_, SessionRow>(&format!(
                "SELECT {SELECT_COLUMNS} FROM sessions \
                 WHERE project_id = $1 AND status = $2 \
                 ORDER BY updated_at DESC, id DESC"
            ))
            .bind(project)
            .bind(status.as_str())
            .fetch_all(&self.pool)
            .await
            .map_err(db_err)?,
            (Some(project), None) => sqlx::query_as::<_, SessionRow>(&format!(
                "SELECT {SELECT_COLUMNS} FROM sessions \
                 WHERE project_id = $1 AND status <> 'archived' \
                 ORDER BY updated_at DESC, id DESC"
            ))
            .bind(project)
            .fetch_all(&self.pool)
            .await
            .map_err(db_err)?,
            (None, Some(status)) => sqlx::query_as::<_, SessionRow>(&format!(
                "SELECT {SELECT_COLUMNS} FROM sessions \
                 WHERE status = $1 ORDER BY updated_at DESC, id DESC"
            ))
            .bind(status.as_str())
            .fetch_all(&self.pool)
            .await
            .map_err(db_err)?,
            (None, None) => sqlx::query_as::<_, SessionRow>(&format!(
                "SELECT {SELECT_COLUMNS} FROM sessions \
                 WHERE status <> 'archived' ORDER BY updated_at DESC, id DESC"
            ))
            .fetch_all(&self.pool)
            .await
            .map_err(db_err)?,
        };
        Ok(rows.into_iter().map(SessionRow::into_domain).collect())
    }

    async fn mark_active(
        &self,
        id: Uuid,
        opencode_session_id: &str,
        model_provider: Option<String>,
        model_id: Option<String>,
    ) -> Result<Session, RepoError> {
        let mut tx = self.pool.begin().await.map_err(db_err)?;
        let row = sqlx::query_as::<_, SessionRow>(&format!(
            "UPDATE sessions SET \
             opencode_session_id = $2, \
             model_provider = COALESCE($3, model_provider), \
             model_id = COALESCE($4, model_id), \
             status = 'active', last_error = NULL, updated_at = now() \
             WHERE id = $1 RETURNING {SELECT_COLUMNS}"
        ))
        .bind(id)
        .bind(opencode_session_id)
        .bind(&model_provider)
        .bind(&model_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| map_err(e, "opencode_session_id"))?;

        let event = NewEventRow {
            id: Uuid::now_v7(),
            r#type: "session.created".to_owned(),
            aggregate_type: "session".to_owned(),
            aggregate_id: id,
            payload: serde_json::json!({
                "id": id,
                "title": row.title,
                "project_id": row.project_id,
                "opencode_session_id": opencode_session_id,
                "model_provider": row.model_provider,
                "model_id": row.model_id,
            }),
        };
        let appended = append_event(&mut *tx, &event).await.map_err(db_err)?;
        tx.commit().await.map_err(db_err)?;
        self.publish(event, appended);
        Ok(row.into_domain())
    }

    async fn mark_failed(&self, id: Uuid, last_error: &str) -> Result<Session, RepoError> {
        let mut tx = self.pool.begin().await.map_err(db_err)?;
        let row = sqlx::query_as::<_, SessionRow>(&format!(
            "UPDATE sessions SET status = 'failed', last_error = $2, updated_at = now() \
             WHERE id = $1 RETURNING {SELECT_COLUMNS}"
        ))
        .bind(id)
        .bind(last_error)
        .fetch_one(&mut *tx)
        .await
        .map_err(db_err)?;

        let event = NewEventRow {
            id: Uuid::now_v7(),
            r#type: "session.failed".to_owned(),
            aggregate_type: "session".to_owned(),
            aggregate_id: id,
            payload: serde_json::json!({
                "id": id,
                "title": row.title,
                "status": "failed",
                "last_error": last_error,
            }),
        };
        let appended = append_event(&mut *tx, &event).await.map_err(db_err)?;
        tx.commit().await.map_err(db_err)?;
        self.publish(event, appended);
        Ok(row.into_domain())
    }

    async fn rename(&self, id: Uuid, title: &str) -> Result<Session, RepoError> {
        let title = validate_title(title)?;

        let mut tx = self.pool.begin().await.map_err(db_err)?;
        let row = sqlx::query_as::<_, SessionRow>(&format!(
            "UPDATE sessions SET title = $2, updated_at = now() \
             WHERE id = $1 RETURNING {SELECT_COLUMNS}"
        ))
        .bind(id)
        .bind(&title)
        .fetch_one(&mut *tx)
        .await
        .map_err(db_err)?;

        let event = NewEventRow {
            id: Uuid::now_v7(),
            r#type: "session.updated".to_owned(),
            aggregate_type: "session".to_owned(),
            aggregate_id: id,
            payload: serde_json::json!({ "id": id, "title": title }),
        };
        let appended = append_event(&mut *tx, &event).await.map_err(db_err)?;
        tx.commit().await.map_err(db_err)?;
        self.publish(event, appended);
        Ok(row.into_domain())
    }

    async fn archive(&self, id: Uuid) -> Result<Session, RepoError> {
        let mut tx = self.pool.begin().await.map_err(db_err)?;
        let row = sqlx::query_as::<_, SessionRow>(&format!(
            "UPDATE sessions SET \
             status = 'archived', archived_at = COALESCE(archived_at, now()), updated_at = now() \
             WHERE id = $1 RETURNING {SELECT_COLUMNS}"
        ))
        .bind(id)
        .fetch_one(&mut *tx)
        .await
        .map_err(db_err)?;

        let event = NewEventRow {
            id: Uuid::now_v7(),
            r#type: "session.archived".to_owned(),
            aggregate_type: "session".to_owned(),
            aggregate_id: id,
            payload: serde_json::json!({ "id": id, "title": row.title }),
        };
        let appended = append_event(&mut *tx, &event).await.map_err(db_err)?;
        tx.commit().await.map_err(db_err)?;
        self.publish(event, appended);
        Ok(row.into_domain())
    }

    async fn restore(&self, id: Uuid) -> Result<Session, RepoError> {
        let mut tx = self.pool.begin().await.map_err(db_err)?;
        let row = sqlx::query_as::<_, SessionRow>(&format!(
            "UPDATE sessions SET status = 'active', archived_at = NULL, updated_at = now() \
             WHERE id = $1 RETURNING {SELECT_COLUMNS}"
        ))
        .bind(id)
        .fetch_one(&mut *tx)
        .await
        .map_err(db_err)?;

        let event = NewEventRow {
            id: Uuid::now_v7(),
            r#type: "session.updated".to_owned(),
            aggregate_type: "session".to_owned(),
            aggregate_id: id,
            payload: serde_json::json!({
                "id": id,
                "title": row.title,
                "status": "active",
            }),
        };
        let appended = append_event(&mut *tx, &event).await.map_err(db_err)?;
        tx.commit().await.map_err(db_err)?;
        self.publish(event, appended);
        Ok(row.into_domain())
    }

    async fn set_project(&self, id: Uuid, project_id: Option<Uuid>) -> Result<Session, RepoError> {
        let mut tx = self.pool.begin().await.map_err(db_err)?;
        let row = sqlx::query_as::<_, SessionRow>(&format!(
            "UPDATE sessions SET project_id = $2, updated_at = now() \
             WHERE id = $1 RETURNING {SELECT_COLUMNS}"
        ))
        .bind(id)
        .bind(project_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(db_err)?;

        let event = NewEventRow {
            id: Uuid::now_v7(),
            r#type: "session.updated".to_owned(),
            aggregate_type: "session".to_owned(),
            aggregate_id: id,
            payload: serde_json::json!({ "id": id, "project_id": project_id }),
        };
        let appended = append_event(&mut *tx, &event).await.map_err(db_err)?;
        tx.commit().await.map_err(db_err)?;
        self.publish(event, appended);
        Ok(row.into_domain())
    }

    async fn merge_metadata(
        &self,
        id: Uuid,
        key: &str,
        value: Value,
    ) -> Result<Session, RepoError> {
        // Internal bookkeeping: merge one key into `metadata` with no event.
        let row = sqlx::query_as::<_, SessionRow>(&format!(
            "UPDATE sessions SET metadata = jsonb_set(COALESCE(metadata, '{{}}'::jsonb), \
             ARRAY[$2], $3::jsonb, true) \
             WHERE id = $1 RETURNING {SELECT_COLUMNS}"
        ))
        .bind(id)
        .bind(key)
        .bind(&value)
        .fetch_one(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(row.into_domain())
    }
}
