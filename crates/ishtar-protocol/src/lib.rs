//! ISHTAR wire protocol: DTOs, event envelopes, SSE payloads, and OpenAPI
//! types shared between the API and the web client.

pub mod event;

pub use event::{AggregateRef, EventEnvelope};
