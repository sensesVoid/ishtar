//! Readiness port: a dependency health check used by `GET /api/v1/ready`.
//!
//! `Arc<dyn Readiness>` must stay object-safe, so the methods are
//! `#[async_trait]` rather than `impl Future`.
//!
//! [`Readiness::check`] is the hard gate (Postgres answers or the API is
//! unavailable). Memory is reported separately via
//! [`Readiness::memory_status`]: memory degradation (MEM-06) never makes
//! the API unavailable — chat keeps working without recall — so the
//! `/ready` route maps a degraded/unavailable memory component to an
//! overall `degraded` status while the primary check passes. The default
//! `memory_status` returns `None` ("no memory component wired"), which
//! keeps every pre-MEM-06 implementor source- and behaviour-compatible.

/// Health of the memory component as reported by `GET /api/v1/ready`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MemoryReadiness {
    /// Every probed memory scope answered.
    Healthy,
    /// Some memory scopes failed (or the sidecar is restarting) but
    /// recall can still return results from the remaining scopes.
    Degraded(String),
    /// Memory cannot answer at all right now (sidecar down/exhausted, or
    /// every probed scope failing). Chat proceeds without memory.
    Unavailable(String),
}

impl MemoryReadiness {
    /// Stable wire label used in the `/ready` response.
    pub fn label(&self) -> &'static str {
        match self {
            MemoryReadiness::Healthy => "healthy",
            MemoryReadiness::Degraded(_) => "degraded",
            MemoryReadiness::Unavailable(_) => "unavailable",
        }
    }

    /// Human-readable detail for `Degraded`/`Unavailable`; empty when healthy.
    pub fn detail(&self) -> &str {
        match self {
            MemoryReadiness::Healthy => "",
            MemoryReadiness::Degraded(message) | MemoryReadiness::Unavailable(message) => message,
        }
    }
}

/// Health of the worker fleet as reported by `GET /api/v1/ready`
/// (AUT-02): `Ok` when any worker heartbeat is fresh (seen within
/// 30 s and not stopping), otherwise `Degraded`. Reported alongside
/// the existing primary/memory status without gating it — the
/// existing `status` mapping is unchanged.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorkerReadiness {
    /// At least one worker heartbeat is fresh.
    Ok,
    /// No fresh heartbeat (worker down, stopping, or never started).
    Degraded,
}

impl WorkerReadiness {
    /// Stable wire label used in the `/ready` response.
    pub fn label(&self) -> &'static str {
        match self {
            WorkerReadiness::Ok => "ok",
            WorkerReadiness::Degraded => "degraded",
        }
    }
}

/// Health of the artifact blob store as reported by `GET /api/v1/ready`
/// (EXT-06): `Ok` when the store root is present and writable,
/// otherwise `Degraded`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArtifactReadiness {
    /// The artifact store answered its probe.
    Ok,
    /// The artifact store is unavailable/unwritable.
    Degraded,
}

impl ArtifactReadiness {
    /// Stable wire label used in the `/ready` response.
    pub fn label(&self) -> &'static str {
        match self {
            ArtifactReadiness::Ok => "ok",
            ArtifactReadiness::Degraded => "degraded",
        }
    }
}

/// Health of the pinned OpenCode server as reported by
/// `GET /api/v1/ready` (EXT-06): `Ok` when its health endpoint
/// answers, otherwise `Degraded`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpenCodeReadiness {
    /// The OpenCode server answered.
    Ok,
    /// The OpenCode server did not answer (unreachable/timeout/error).
    Degraded,
}

impl OpenCodeReadiness {
    /// Stable wire label used in the `/ready` response.
    pub fn label(&self) -> &'static str {
        match self {
            OpenCodeReadiness::Ok => "ok",
            OpenCodeReadiness::Degraded => "degraded",
        }
    }
}

/// Dependency health check. Implementations must return promptly; the caller
/// enforces the timeout.
#[async_trait::async_trait]
pub trait Readiness: Send + Sync {
    async fn check(&self) -> Result<(), String>;

    /// Memory-component health for reporting, when this readiness source
    /// knows about one. `None` (the default) means no memory component is
    /// wired behind this check; the `/ready` route then omits the memory
    /// fields exactly as before MEM-06.
    async fn memory_status(&self) -> Option<MemoryReadiness> {
        None
    }

    /// Worker-fleet health for reporting, when this readiness source
    /// knows about one. `None` (the default) means no worker component
    /// is wired behind this check; the `/ready` route then omits the
    /// worker field exactly as before AUT-02.
    async fn worker_status(&self) -> Option<WorkerReadiness> {
        None
    }

    /// Artifact-store health for reporting (EXT-06), when this
    /// readiness source knows about one. `None` (the default) means no
    /// artifact component is wired behind this check; the `/ready`
    /// route then omits the `artifact_store` field.
    async fn artifact_status(&self) -> Option<ArtifactReadiness> {
        None
    }

    /// OpenCode-server health for reporting (EXT-06), when this
    /// readiness source knows about one. `None` (the default) means no
    /// OpenCode component is wired behind this check; the `/ready`
    /// route then omits the `opencode` field.
    async fn opencode_status(&self) -> Option<OpenCodeReadiness> {
        None
    }
}
