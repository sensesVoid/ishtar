//! Transaction helpers shared by the repositories.
//!
//! Phase 0 guarantees "state change + its event" atomicity with a single
//! transaction per repository method. [`append_event`] is the helper that
//! inserts an event on the caller's connection, so the event and the state
//! change commit or roll back together. A general outbox arrives in Phase 4.

use serde_json::Value;
use uuid::Uuid;

use ishtar_core::ports::RepoError;

/// Map a SQLx error to a repository error without leaking driver detail.
pub(crate) fn db_err(error: sqlx::Error) -> RepoError {
    RepoError::Database(error.to_string())
}

/// A single row to append to the durable `events` log.
pub(crate) struct NewEventRow {
    pub id: Uuid,
    pub r#type: String,
    pub aggregate_type: String,
    pub aggregate_id: Uuid,
    pub payload: Value,
}

/// Append one event using the supplied executor (a transaction or the pool).
///
/// Callers pass `&mut *tx` so the insert is part of their transaction.
pub(crate) async fn append_event<'e, E>(executor: E, event: &NewEventRow) -> Result<(), sqlx::Error>
where
    E: sqlx::PgExecutor<'e>,
{
    sqlx::query(
        "INSERT INTO events (id, type, aggregate_type, aggregate_id, payload) \
         VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(event.id)
    .bind(&event.r#type)
    .bind(&event.aggregate_type)
    .bind(event.aggregate_id)
    .bind(&event.payload)
    .execute(executor)
    .await?;
    Ok(())
}
