//! PostgreSQL-backed audit repository (GUI-04) and EXT-06 hash chain.
//!
//! `record` writes the `audit_logs` row and its `openui.action` event
//! in one transaction, then publishes the committed envelope on the
//! [`EventBus`](ishtar_events::EventBus) — persist before broadcast
//! (ADR-006), the same pattern the other repositories follow.
//!
//! Every `audit_logs` insert in this crate goes through
//! [`append_audit_log`]: under a transaction-scoped advisory lock it
//! reads the chain tip, scrubs the payload, stamps `created_at`
//! *inside* the lock, computes
//! `hash = sha256(prev_hash || canonical_json(row))`, and inserts
//! `prev_hash`/`hash` atomically, so concurrent writers serialize
//! onto one valid chain. Rows predating the chain keep NULL hashes
//! (legacy prefix).

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use ishtar_core::ports::{
    AuditLogRow, AuditRepository, AuditVerifyReport, NewAuditRecord, NewEvent, RepoError,
};
use ishtar_core::services::audit_chain::{compute_hash, scrub_audit_payload, verify_chain};
use ishtar_events::EventBus;
use ishtar_protocol::{AggregateRef, EventEnvelope};
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

use crate::tx::{AppendedEvent, NewEventRow, append_event};

/// Advisory-lock key serializing audit-chain appends ("ADIT").
const AUDIT_CHAIN_LOCK_KEY: i64 = 0x4144_4954;

/// Audit repository backed by a Postgres connection pool.
pub struct PgAuditRepository {
    pool: PgPool,
    bus: EventBus,
}

impl PgAuditRepository {
    pub fn new(pool: PgPool, bus: EventBus) -> Self {
        Self { pool, bus }
    }

    /// Recompute the hash chain over all `audit_logs` rows
    /// (`(created_at, id)` order) and report the first mismatch.
    pub async fn verify_audit_chain(&self) -> Result<AuditVerifyReport, RepoError> {
        #[derive(sqlx::FromRow)]
        struct Row {
            id: Uuid,
            actor_type: String,
            actor_id: Option<String>,
            action: String,
            target_type: String,
            target_id: Option<String>,
            payload: Value,
            created_at: DateTime<Utc>,
            prev_hash: Option<String>,
            hash: Option<String>,
        }
        let rows: Vec<Row> = sqlx::query_as(
            "SELECT id, actor_type, actor_id, action, target_type, target_id, payload, \
             created_at, prev_hash, hash FROM audit_logs \
             ORDER BY created_at ASC, id ASC",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        let rows: Vec<AuditLogRow> = rows
            .into_iter()
            .map(|r| AuditLogRow {
                id: r.id,
                actor_type: r.actor_type,
                actor_id: r.actor_id,
                action: r.action,
                target_type: r.target_type,
                target_id: r.target_id,
                payload: r.payload,
                created_at: r.created_at,
                prev_hash: r.prev_hash,
                hash: r.hash,
            })
            .collect();
        Ok(verify_chain(&rows))
    }
}

fn db_err(error: sqlx::Error) -> RepoError {
    RepoError::Database(error.to_string())
}

/// Insert one chained `audit_logs` row inside `tx`.
///
/// Takes `pg_advisory_xact_lock` first (serializing appends), finds
/// the chain tip (the hashed row no other row references as
/// `prev_hash`; latest first if tampering forked the chain), scrubs
/// the payload, and inserts with `created_at` stamped after the lock
/// so `(created_at, id)` order matches insertion order.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn append_audit_log(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    actor_type: &str,
    actor_id: Option<&str>,
    action: &str,
    target_type: &str,
    target_id: Option<&str>,
    payload: &Value,
) -> Result<Uuid, RepoError> {
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(AUDIT_CHAIN_LOCK_KEY)
        .execute(&mut **tx)
        .await
        .map_err(db_err)?;

    let prev_hash: Option<String> = sqlx::query_scalar(
        "SELECT cur.hash FROM audit_logs cur \
         WHERE cur.hash IS NOT NULL \
           AND NOT EXISTS (SELECT 1 FROM audit_logs nxt WHERE nxt.prev_hash = cur.hash) \
         ORDER BY cur.created_at DESC, cur.id DESC LIMIT 1",
    )
    .fetch_optional(&mut **tx)
    .await
    .map_err(db_err)?;

    let id = Uuid::now_v7();
    // Postgres timestamptz has microsecond resolution; normalize so
    // the hashed RFC 3339 (micros) equals the stored value exactly.
    let now = Utc::now();
    let created_at = DateTime::from_timestamp_micros(now.timestamp_micros()).unwrap_or(now);
    let scrubbed = scrub_audit_payload(payload);

    let row = AuditLogRow {
        id,
        actor_type: actor_type.to_owned(),
        actor_id: actor_id.map(ToOwned::to_owned),
        action: action.to_owned(),
        target_type: target_type.to_owned(),
        target_id: target_id.map(ToOwned::to_owned),
        payload: scrubbed.clone(),
        created_at,
        prev_hash: prev_hash.clone(),
        hash: None,
    };
    let hash = compute_hash(prev_hash.as_deref().unwrap_or(""), &row);

    sqlx::query(
        "INSERT INTO audit_logs \
         (id, actor_type, actor_id, action, target_type, target_id, payload, created_at, prev_hash, hash) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)",
    )
    .bind(id)
    .bind(actor_type)
    .bind(actor_id)
    .bind(action)
    .bind(target_type)
    .bind(target_id)
    .bind(&scrubbed)
    .bind(created_at)
    .bind(prev_hash)
    .bind(hash)
    .execute(&mut **tx)
    .await
    .map_err(db_err)?;
    Ok(id)
}

#[async_trait]
impl AuditRepository for PgAuditRepository {
    async fn record(
        &self,
        record: NewAuditRecord,
        event: NewEvent,
    ) -> Result<EventEnvelope, RepoError> {
        let mut tx = self.pool.begin().await.map_err(db_err)?;

        append_audit_log(
            &mut tx,
            &record.actor_type,
            record.actor_id.as_deref(),
            &record.action,
            &record.target_type,
            record.target_id.as_deref(),
            &record.payload,
        )
        .await?;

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

    async fn verify(&self) -> Result<AuditVerifyReport, RepoError> {
        self.verify_audit_chain().await
    }
}
