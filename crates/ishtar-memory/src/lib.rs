//! ISHTAR's Mem_Gods memory adapter crate (Phase 3).
//!
//! MEM-01 lands the supervised sidecar protocol: [`Sidecar`] spawns the
//! Python process in `integrations/mem-gods/sidecar.py`, runs the health
//! handshake, and speaks newline-delimited JSON-RPC 2.0 over stdio with
//! typed DTOs ([`protocol`]) and typed errors ([`MemoryError`]). Scope
//! routing and the `MemoryPort` adapter are MEM-02; skills are read from
//! the global DB, whose routing MEM-02 owns.
//!
//! [`MemoryError`]: crate::error::MemoryError
//! [`protocol`]: crate::protocol

pub mod error;
pub mod protocol;
pub mod sidecar;

pub use error::MemoryError;
pub use protocol::{
    CorrectParams, CorrectResponse, DbHealth, EXPECTED_SCHEMA_VERSION, GetFactParams,
    GetFactResponse, GetSkillParams, GetSkillResponse, HealthParams, HealthReport,
    ListSkillsParams, ListSkillsResponse, MemoryItem, OkResponse, PROTOCOL_VERSION, RecallParams,
    RecallResponse, RememberParams, RememberResponse, ReverseParams, SearchParams, SearchResponse,
    SkillDetail, SkillSummary,
};
pub use sidecar::{Sidecar, SidecarConfig, SidecarStatus};
