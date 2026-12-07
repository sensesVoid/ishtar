//! Durable event envelope shared by the API, the event log, and the web client.
//!
//! The envelope is the single wire shape for every domain event. `seq` is the
//! monotonic log position, `id` is a stable identifier, and `data` is the
//! event-type-specific payload.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// One persisted domain event.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EventEnvelope {
    pub id: Uuid,
    pub seq: i64,
    #[serde(rename = "type")]
    pub r#type: String,
    pub occurred_at: DateTime<Utc>,
    pub aggregate: AggregateRef,
    pub data: serde_json::Value,
}

/// The aggregate an event belongs to.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AggregateRef {
    #[serde(rename = "type")]
    pub r#type: String,
    pub id: Uuid,
}
