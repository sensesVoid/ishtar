//! ISHTAR's pinned OpenCode HTTP adapter (Phase 1, COR-01).
//!
//! Implements the [`ModelGateway`] port from `ishtar-core` against an
//! OpenCode 2.4.x server: health, providers, models, sessions, prompts,
//! interrupts, message projections, session instructions, and a normalized
//! SSE event stream. See `docs/superpowers/plans/ishtar-v1/03-phase-1-core-assistant.md`
//! (COR-01) and the recorded contract fixtures under
//! `integrations/opencode/fixtures/`.
//!
//! [`ModelGateway`]: ishtar_core::ModelGateway

pub mod client;
pub mod dto;
pub mod error;
pub mod events;
pub mod metrics;

pub use client::{OpenCodeGateway, OpenCodeGatewayConfig};
pub use events::EVENT_TYPES;
pub use metrics::OpenCodeMetrics;
