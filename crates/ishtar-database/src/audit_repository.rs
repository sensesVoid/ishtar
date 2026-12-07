//! PostgreSQL-backed audit repository (GUI-04).
//!
//! `record` writes the `audit_logs` row and its `openui.action` event
//! in one transaction, then publishes the committed envelope on the
//! [`EventBus`](ishtar_events::EventBus) — persist before broadcast
//! (ADR-006), the same pattern the other repositories follow.

use async_trait::async_trait;
use ishtar_core::ports::{AuditRepository, NewAuditRecord, NewEvent, RepoError};
use ishtar_events::EventBus;
use ishtar_protocol::{AggregateRef, EventEnvelope};
use sqlx::PgPool;
use uuid::Uuid;

use crate::tx::{AppendedEvent, NewEventRow, append_event};

/// Audit repository backed by a Postgres connection pool.
pub struct PgAuditRepository {
    pool: PgPool,
    bus: EventBus,
}

impl PgAuditRepository {
    pub fn new(pool: PgPool, bus: EventBus) -> Self {
        Self { pool, bus }
    }
}

fn db_err(error: sqlx::Error) -> RepoError {
    RepoError::Database(error.to_string())
}

#[async_trait]
impl AuditRepository for PgAuditRepository {
    async fn record(
        &self,
        record: NewAuditRecord,
        event: NewEvent,
    ) -> Result<EventEnvelope, RepoError> {
        let mut tx = self.pool.begin().await.map_err(db_err)?;

        sqlx::query(
            "INSERT INTO audit_logs (id, actor_type, actor_id, action, target_type, target_id, payload) \
             VALUES ($1, $2, $3, $4, $5, $6, $7)",
        )
        .bind(Uuid::now_v7())
        .bind(&record.actor_type)
        .bind(&record.actor_id)
        .bind(&record.action)
        .bind(&record.target_type)
        .bind(&record.target_id)
        .bind(&record.payload)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;

        let event_row = NewEventRow {
            id: Uuid::now_v7(),
            r#type: event.r#type.clone(),
            aggregate_type: event.aggregate.r#type.clone(),
            aggregate_id: event.aggregate.id,
            payload: event.data.clone(),
        };
        let appended: AppendedEvent = append_event(&mut *tx, &event_row).await.map_err(db_err)?;
        tx.commit().await.map_err(db_err)?;

        // Persisted first, then broadcast.
        let envelope = EventEnvelope {
            id: event_row.id,
            seq: appended.seq,
            r#type: event_row.r#type,
            occurred_at: appended.occurred_at,
            aggregate: AggregateRef {
                r#type: event_row.aggregate_type,
                id: event_row.aggregate_id,
            },
            data: event_row.payload,
        };
        self.bus.publish(&envelope);
        Ok(envelope)
    }
}
