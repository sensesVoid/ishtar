//! PostgreSQL-backed memory admin repository (MEM-05).
//!
//! `record_write` persists one sidecar-confirmed memory write as a
//! single transaction — `memory_corrections` row (with full
//! before/after snapshots for the local user), `audit_logs` row
//! (redacted payload: ids/action/reason, never statement text),
//! `memory.corrected` event, and the `idempotency_keys` replay
//! record — then publishes the committed event on the
//! [`EventBus`](ishtar_events::EventBus) (persist before broadcast,
//! ADR-006), mirroring `PgAuditRepository`.
//!
//! A second writer racing the same idempotency key loses on the
//! `idempotency_keys` primary key: the whole transaction rolls back
//! and surfaces as [`RepoError::Conflict`] so the service can replay
//! the winner's stored response.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use ishtar_core::ports::{
    MemoryAdminRepository, MemoryCorrection, RecordMemoryWrite, RepoError, ScopeRef,
    StoredIdempotencyRecord,
};
use ishtar_events::EventBus;
use ishtar_protocol::{AggregateRef, EventEnvelope};
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

use crate::tx::{AppendedEvent, NewEventRow, append_event};

/// `memory_corrections` repository backed by a Postgres connection pool.
pub struct PgMemoryAdminRepository {
    pool: PgPool,
    bus: EventBus,
}

impl PgMemoryAdminRepository {
    pub fn new(pool: PgPool, bus: EventBus) -> Self {
        Self { pool, bus }
    }
}

fn db_err(error: sqlx::Error) -> RepoError {
    if let sqlx::Error::Database(db_error) = &error
        && db_error.is_unique_violation()
    {
        return RepoError::Conflict(
            "idempotency key was already recorded by a concurrent write".to_owned(),
        );
    }
    RepoError::Database(error.to_string())
}

#[derive(sqlx::FromRow)]
struct CorrectionRow {
    id: Uuid,
    scope: String,
    mem_table: String,
    mem_id: i64,
    action: String,
    reason: String,
    before: Option<Value>,
    after: Option<Value>,
    actor: String,
    created_at: DateTime<Utc>,
}

const CORRECTION_COLUMNS: &str =
    "id, scope, mem_table, mem_id, action, reason, before, after, actor, created_at";

#[async_trait]
impl MemoryAdminRepository for PgMemoryAdminRepository {
    async fn scope_is_writable(&self, scope: ScopeRef) -> Result<bool, RepoError> {
        match scope {
            ScopeRef::Global => Ok(true),
            ScopeRef::Project(project_id) => {
                let status: Option<String> =
                    sqlx::query_scalar("SELECT status FROM projects WHERE id = $1")
                        .bind(project_id)
                        .fetch_optional(&self.pool)
                        .await
                        .map_err(db_err)?;
                Ok(status.as_deref() == Some("active"))
            }
        }
    }

    async fn idempotency_lookup(
        &self,
        key: &str,
    ) -> Result<Option<StoredIdempotencyRecord>, RepoError> {
        let row = sqlx::query_as::<_, (String, String, String, Value)>(
            "SELECT key, route, request_hash, response FROM idempotency_keys WHERE key = $1",
        )
        .bind(key)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(row.map(
            |(key, route, request_hash, response)| StoredIdempotencyRecord {
                key,
                route,
                request_hash,
                response,
            },
        ))
    }

    async fn record_write(&self, write: RecordMemoryWrite) -> Result<MemoryCorrection, RepoError> {
        let mut tx = self.pool.begin().await.map_err(db_err)?;

        let row = sqlx::query_as::<_, CorrectionRow>(&format!(
            "INSERT INTO memory_corrections \
             (id, scope, mem_table, mem_id, action, reason, before, after, actor) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9) \
             RETURNING {CORRECTION_COLUMNS}"
        ))
        .bind(write.correction.id)
        .bind(&write.correction.scope)
        .bind(&write.correction.mem_table)
        .bind(write.correction.mem_id)
        .bind(&write.correction.action)
        .bind(&write.correction.reason)
        .bind(&write.correction.before)
        .bind(&write.correction.after)
        .bind(&write.correction.actor)
        .fetch_one(&mut *tx)
        .await
        .map_err(db_err)?;

        sqlx::query(
            "INSERT INTO audit_logs (id, actor_type, actor_id, action, target_type, target_id, payload) \
             VALUES ($1, $2, $3, $4, $5, $6, $7)",
        )
        .bind(Uuid::now_v7())
        .bind(&write.audit.actor_type)
        .bind(&write.audit.actor_id)
        .bind(&write.audit.action)
        .bind(&write.audit.target_type)
        .bind(&write.audit.target_id)
        .bind(&write.audit.payload)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;

        let event_row = NewEventRow {
            id: Uuid::now_v7(),
            r#type: write.event.r#type.clone(),
            aggregate_type: write.event.aggregate.r#type.clone(),
            aggregate_id: write.event.aggregate.id,
            payload: write.event.data.clone(),
        };
        let appended: AppendedEvent = append_event(&mut *tx, &event_row).await.map_err(db_err)?;

        sqlx::query(
            "INSERT INTO idempotency_keys (key, route, request_hash, response) \
             VALUES ($1, $2, $3, $4)",
        )
        .bind(&write.idempotency.key)
        .bind(&write.idempotency.route)
        .bind(&write.idempotency.request_hash)
        .bind(&write.idempotency.response)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;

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

        Ok(MemoryCorrection {
            id: row.id,
            scope: row.scope,
            mem_table: row.mem_table,
            mem_id: row.mem_id,
            action: row.action,
            reason: row.reason,
            before: row.before,
            after: row.after,
            actor: row.actor,
            created_at: row.created_at,
        })
    }
}
