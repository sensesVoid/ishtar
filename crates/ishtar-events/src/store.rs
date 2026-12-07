//! PostgreSQL-backed durable event store.
//!
//! Every append is a single `INSERT ... RETURNING` so the assigned `seq` and
//! `occurred_at` come straight from the database. After the row is durable the
//! envelope is published on the [`EventBus`](crate::EventBus), giving the
//! "persist before broadcast" guarantee from ADR-006.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use ishtar_core::ports::{EventError, EventStore, NewEvent};
use ishtar_protocol::{AggregateRef, EventEnvelope};
use sqlx::PgPool;
use uuid::Uuid;

use crate::bus::EventBus;

const SELECT_COLUMNS: &str = "seq, id, type, aggregate_type, aggregate_id, payload, created_at";

/// SQLx row shape for the `events` table.
#[derive(sqlx::FromRow)]
struct EventRow {
    seq: i64,
    id: Uuid,
    #[sqlx(rename = "type")]
    r#type: String,
    aggregate_type: String,
    aggregate_id: Uuid,
    payload: serde_json::Value,
    created_at: DateTime<Utc>,
}

impl EventRow {
    fn into_envelope(self) -> EventEnvelope {
        EventEnvelope {
            id: self.id,
            seq: self.seq,
            r#type: self.r#type,
            occurred_at: self.created_at,
            aggregate: AggregateRef {
                r#type: self.aggregate_type,
                id: self.aggregate_id,
            },
            data: self.payload,
        }
    }
}

/// Durable event store backed by a Postgres connection pool.
pub struct PgEventStore {
    pool: PgPool,
    bus: EventBus,
}

impl PgEventStore {
    pub fn new(pool: PgPool, bus: EventBus) -> Self {
        Self { pool, bus }
    }
}

#[async_trait]
impl EventStore for PgEventStore {
    async fn append(&self, draft: NewEvent) -> Result<EventEnvelope, EventError> {
        let row = sqlx::query_as::<_, EventRow>(&format!(
            "INSERT INTO events (id, type, aggregate_type, aggregate_id, payload) \
             VALUES ($1, $2, $3, $4, $5) RETURNING {SELECT_COLUMNS}"
        ))
        .bind(Uuid::now_v7())
        .bind(&draft.r#type)
        .bind(&draft.aggregate.r#type)
        .bind(draft.aggregate.id)
        .bind(&draft.data)
        .fetch_one(&self.pool)
        .await
        .map_err(db_err)?;

        let envelope = row.into_envelope();
        // Persisted first, then broadcast.
        self.bus.publish(&envelope);
        Ok(envelope)
    }

    async fn after(&self, seq: i64, limit: usize) -> Result<Vec<EventEnvelope>, EventError> {
        let rows = sqlx::query_as::<_, EventRow>(&format!(
            "SELECT {SELECT_COLUMNS} FROM events WHERE seq > $1 ORDER BY seq ASC LIMIT $2"
        ))
        .bind(seq)
        .bind(limit as i64)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(rows.into_iter().map(EventRow::into_envelope).collect())
    }
}

fn db_err(error: sqlx::Error) -> EventError {
    EventError::Database(error.to_string())
}
