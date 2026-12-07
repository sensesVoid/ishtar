//! Transaction helpers shared by the repositories.
//!
//! Phase 0 guarantees "state change + its event" atomicity with a single
//! transaction per repository method. [`append_event`] is the helper that
//! inserts an event on the caller's connection, so the event and the state
//! change commit or roll back together. A general outbox arrives in Phase 4.

use chrono::{DateTime, Utc};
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

/// The database-assigned position and timestamp of an appended event.
///
/// Repositories need these to build the [`EventEnvelope`] they publish on the
/// [`EventBus`](ishtar_events::EventBus) *after* the transaction commits.
pub(crate) struct AppendedEvent {
    pub seq: i64,
    pub occurred_at: DateTime<Utc>,
}

/// Append one event using the supplied executor (a transaction or the pool).
///
/// Callers pass `&mut *tx` so the insert is part of their transaction. The
/// returned [`AppendedEvent`] carries the database-assigned `seq` and
/// `created_at` so the caller can broadcast the committed event.
pub(crate) async fn append_event<'e, E>(
    executor: E,
    event: &NewEventRow,
) -> Result<AppendedEvent, sqlx::Error>
where
    E: sqlx::PgExecutor<'e>,
{
    let row = sqlx::query_as::<_, (i64, DateTime<Utc>)>(
        "INSERT INTO events (id, type, aggregate_type, aggregate_id, payload) \
         VALUES ($1, $2, $3, $4, $5) RETURNING seq, created_at",
    )
    .bind(event.id)
    .bind(&event.r#type)
    .bind(&event.aggregate_type)
    .bind(event.aggregate_id)
    .bind(&event.payload)
    .fetch_one(executor)
    .await?;
    Ok(AppendedEvent {
        seq: row.0,
        occurred_at: row.1,
    })
}
