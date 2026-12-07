//! ISHTAR's Mem_Gods memory adapter crate (Phase 3).
//!
//! MEM-01 lands the supervised sidecar protocol: [`Sidecar`] spawns the
//! Python process in `integrations/mem-gods/sidecar.py`, runs the health
//! handshake, and speaks newline-delimited JSON-RPC 2.0 over stdio with
//! typed DTOs ([`protocol`]) and typed errors ([`MemoryError`]).
//!
//! MEM-02 adds the scope router ([`MemoryRouter`]: one SQLite file per
//! [`ScopeRef`](ishtar_core::ScopeRef), global + per-project, mirrored
//! into Postgres `memory_scopes`) and the read adapter
//! ([`MemGodsMemoryAdapter`]) implementing the core
//! [`MemoryPort`](ishtar_core::MemoryPort) with merged, budgeted
//! global+project recall. Skills are always read from the global DB.
//!
//! MEM-05 adds the write adapter ([`MemGodsMemoryAdmin`], behind the
//! separate core `MemoryWritePort`) and the suspected-secret screen
//! ([`redact`], re-exported from the core write policy).
//!
//! [`MemoryError`]: crate::error::MemoryError
//! [`protocol`]: crate::protocol

pub mod adapter;
pub mod admin;
pub mod error;
pub mod protocol;
pub mod redact;
pub mod router;
pub mod sidecar;

pub use adapter::MemGodsMemoryAdapter;
pub use admin::MemGodsMemoryAdmin;
pub use error::MemoryError;
pub use protocol::{
    CorrectParams, CorrectResponse, DbHealth, EXPECTED_SCHEMA_VERSION, EnsureDbParams,
    EnsureDbResponse, GetFactParams, GetFactResponse, GetSkillParams, GetSkillResponse,
    HealthParams, HealthReport, ListSkillsParams, ListSkillsResponse, MemoryItem, OkResponse,
    PROTOCOL_VERSION, RecallParams, RecallResponse, RememberParams, RememberResponse,
    ReverseParams, SearchParams, SearchResponse, SkillDetail, SkillSummary,
};
pub use router::MemoryRouter;
pub use sidecar::{Sidecar, SidecarConfig, SidecarStatus};
