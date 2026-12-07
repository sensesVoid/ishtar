//! Skill repository port (AGT-01, ADR-003/004/010).
//!
//! Mem_Gods owns skill definitions; ISHTAR references them by
//! database-local id. The one access path is the supervised sidecar
//! behind [`MemoryPort`](super::MemoryPort) (`list_skills` /
//! `get_skill` on the global database) — never a direct SQLite
//! connection, never OpenCode's native skill catalog. Bodies are loaded
//! only by `lookup` for an assigned skill; list/resolve work with
//! summaries only.

use async_trait::async_trait;

use super::memory::{MemoryError, SkillDetail, SkillSummary};

/// Errors returned by skill reads. An unavailable sidecar is its own
/// variant so agent writes can fail with a stable `503
/// memory_unavailable` instead of a raw adapter error.
#[derive(Debug, thiserror::Error)]
pub enum SkillRepoError {
    /// The sidecar is not running/reachable (or memory is not wired at
    /// all): skill-dependent writes must degrade explicitly.
    #[error("memory unavailable: {0}")]
    Unavailable(String),
    #[error("memory error: {0}")]
    Memory(MemoryError),
}

impl SkillRepoError {
    /// Stable machine code for API envelopes (`memory_unavailable` for
    /// the down sidecar, the wrapped code otherwise).
    pub fn code(&self) -> &'static str {
        match self {
            SkillRepoError::Unavailable(_) => "memory_unavailable",
            SkillRepoError::Memory(error) => error.code(),
        }
    }

    /// True when the failure means "memory is not available right now"
    /// (down sidecar, timeout, unwired) rather than a malformed reply.
    pub fn is_unavailable(&self) -> bool {
        match self {
            SkillRepoError::Unavailable(_) => true,
            SkillRepoError::Memory(error) => matches!(
                error,
                MemoryError::Unavailable(_) | MemoryError::Timeout { .. }
            ),
        }
    }
}

impl From<MemoryError> for SkillRepoError {
    fn from(error: MemoryError) -> Self {
        match error {
            MemoryError::Unavailable(message) => SkillRepoError::Unavailable(message),
            MemoryError::Timeout { .. } => SkillRepoError::Unavailable(error.to_string()),
            other => SkillRepoError::Memory(other),
        }
    }
}

/// The outcome of resolving requested skill ids against the catalog:
/// every requested id lands in exactly one partition, in request order
/// within `missing`/`retired`. No id is ever silently dropped.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ResolvedSkills {
    /// Active skills that were found, in request order.
    pub found: Vec<SkillSummary>,
    /// Requested ids with no skill row at all.
    pub missing: Vec<i64>,
    /// Requested ids whose skill exists but is retired.
    pub retired: Vec<i64>,
}

/// Outcome of fetching one skill by id.
#[derive(Clone, Debug, PartialEq)]
pub enum SkillLookup {
    /// The skill exists and is active; carries the full detail (body).
    Active(SkillDetail),
    /// The skill exists but is retired; the body is deliberately not
    /// exposed.
    Retired,
    /// No skill with that id exists.
    Missing,
}

/// Read port over the Mem_Gods global skill catalog, via the sidecar.
#[async_trait]
pub trait SkillRepository: Send + Sync {
    /// List the catalog. `include_retired = false` filters retired
    /// skills out; `true` returns every skill with its `retired` flag.
    async fn list(&self, include_retired: bool) -> Result<Vec<SkillSummary>, SkillRepoError>;

    /// Partition `ids` into found/missing/retired. An empty request
    /// resolves to empty partitions without touching the sidecar, so
    /// skill-free agent writes keep working while memory is down.
    async fn resolve(&self, ids: &[i64]) -> Result<ResolvedSkills, SkillRepoError>;

    /// Fetch one skill (with body) by id.
    async fn lookup(&self, id: i64) -> Result<SkillLookup, SkillRepoError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unavailable_memory_errors_map_to_the_unavailable_variant() {
        let error: SkillRepoError = MemoryError::Unavailable("down".to_owned()).into();
        assert!(matches!(error, SkillRepoError::Unavailable(_)));
        assert!(error.is_unavailable());
        assert_eq!(error.code(), "memory_unavailable");

        let error: SkillRepoError = MemoryError::Timeout { timeout_ms: 5 }.into();
        assert!(error.is_unavailable());

        let error: SkillRepoError = MemoryError::Protocol("bad bytes".to_owned()).into();
        assert!(!error.is_unavailable());
        assert_eq!(error.code(), "memory_protocol_error");
    }
}
