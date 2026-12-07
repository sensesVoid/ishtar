//! PostgreSQL-backed memory retrieval repository (MEM-03).
//!
//! `memory_retrievals` is ISHTAR's provenance record for one recall packet:
//! Mem_Gods owns the memories themselves, this table records what was
//! retrieved for a chat turn (or, from Phase 4, a task), when, and at what
//! token cost. Chat turns write one row per user turn with `task_id` NULL
//! (the Phase 4 migration adds that foreign key); the user message links
//! back via `messages.metadata.memory_retrieval_id`.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use ishtar_core::ports::{
    MemoryItem, MemoryRetrieval, MemoryRetrievalRepository, NewMemoryRetrieval, RepoError,
};
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

const SELECT_COLUMNS: &str =
    "id, session_id, task_id, project_id, scope, query, items, tokens, degraded, created_at";

#[derive(sqlx::FromRow)]
struct RetrievalRow {
    id: Uuid,
    session_id: Option<Uuid>,
    task_id: Option<Uuid>,
    project_id: Option<Uuid>,
    scope: String,
    query: String,
    items: Value,
    tokens: i32,
    degraded: bool,
    created_at: DateTime<Utc>,
}

impl RetrievalRow {
    fn into_domain(self) -> MemoryRetrieval {
        // Items are written as a JSON array of MemoryItem; anything else
        // (legacy/shape drift) degrades to an empty list rather than
        // failing reads of the provenance log.
        let items: Vec<MemoryItem> = serde_json::from_value(self.items).unwrap_or_default();
        MemoryRetrieval {
            id: self.id,
            session_id: self.session_id,
            task_id: self.task_id,
            project_id: self.project_id,
            scope: self.scope,
            query: self.query,
            items,
            tokens: i64::from(self.tokens),
            degraded: self.degraded,
            created_at: self.created_at,
        }
    }
}

/// `memory_retrievals` repository backed by a Postgres connection pool.
pub struct PgMemoryRetrievalRepository {
    pool: PgPool,
}

impl PgMemoryRetrievalRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

fn db_err(error: sqlx::Error) -> RepoError {
    match error {
        sqlx::Error::RowNotFound => RepoError::NotFound,
        other => RepoError::Database(other.to_string()),
    }
}

#[async_trait]
impl MemoryRetrievalRepository for PgMemoryRetrievalRepository {
    async fn create(&self, new: NewMemoryRetrieval) -> Result<MemoryRetrieval, RepoError> {
        let items = serde_json::to_value(&new.items)
            .map_err(|err| RepoError::Validation(format!("retrieval items: {err}")))?;
        let tokens = i32::try_from(new.tokens).unwrap_or(i32::MAX);
        let row = sqlx::query_as::<_, RetrievalRow>(&format!(
            "INSERT INTO memory_retrievals \
             (id, session_id, task_id, project_id, scope, query, items, tokens, degraded) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9) RETURNING {SELECT_COLUMNS}"
        ))
        .bind(Uuid::now_v7())
        .bind(new.session_id)
        .bind(new.task_id)
        .bind(new.project_id)
        .bind(&new.scope)
        .bind(&new.query)
        .bind(&items)
        .bind(tokens)
        .bind(new.degraded)
        .fetch_one(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(row.into_domain())
    }

    async fn get(&self, id: Uuid) -> Result<Option<MemoryRetrieval>, RepoError> {
        let row = sqlx::query_as::<_, RetrievalRow>(&format!(
            "SELECT {SELECT_COLUMNS} FROM memory_retrievals WHERE id = $1"
        ))
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(row.map(RetrievalRow::into_domain))
    }

    async fn list(
        &self,
        session_id: Option<Uuid>,
        task_id: Option<Uuid>,
        limit: u64,
    ) -> Result<Vec<MemoryRetrieval>, RepoError> {
        let limit = i64::try_from(limit.min(500)).unwrap_or(500).max(1);
        let rows = sqlx::query_as::<_, RetrievalRow>(&format!(
            "SELECT {SELECT_COLUMNS} FROM memory_retrievals \
             WHERE ($1::uuid IS NULL OR session_id = $1) \
               AND ($2::uuid IS NULL OR task_id = $2) \
             ORDER BY created_at DESC, id DESC LIMIT $3"
        ))
        .bind(session_id)
        .bind(task_id)
        .bind(limit)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(rows.into_iter().map(RetrievalRow::into_domain).collect())
    }
}
