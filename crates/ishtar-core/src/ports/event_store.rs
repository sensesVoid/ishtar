//! Event store port: append to and replay the durable event log.
//!
//! Implementations must assign the monotonic `seq` and a stable `id`, and must
//! make the event durable before it is broadcast to live subscribers.

use async_trait::async_trait;
use ishtar_protocol::{AggregateRef, EventEnvelope};

/// Draft passed to [`EventStore::append`]. The store assigns `id`, `seq`, and
/// `occurred_at`.
#[derive(Debug, Clone)]
pub struct NewEvent {
    pub r#type: String,
    pub aggregate: AggregateRef,
    pub data: serde_json::Value,
}

impl NewEvent {
    pub fn new(
        r#type: impl Into<String>,
        aggregate: AggregateRef,
        data: serde_json::Value,
    ) -> Self {
        Self {
            r#type: r#type.into(),
            aggregate,
            data,
        }
    }
}

/// Error returned by the event store. Kept free of adapter types so the core
/// crate never depends on SQLx.
#[derive(Debug, thiserror::Error)]
pub enum EventError {
    #[error("database error: {0}")]
    Database(String),
}

/// Durable append-only event log.
#[async_trait]
pub trait EventStore: Send + Sync {
    /// Append one event and return the persisted envelope, including its `seq`.
    async fn append(&self, draft: NewEvent) -> Result<EventEnvelope, EventError>;

    /// Return up to `limit` events with `seq` strictly greater than `after`,
    /// in ascending `seq` order.
    async fn after(&self, seq: i64, limit: usize) -> Result<Vec<EventEnvelope>, EventError>;
}
