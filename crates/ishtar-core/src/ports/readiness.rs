//! Readiness port: a dependency health check used by `GET /api/v1/ready`.
//!
//! `Arc<dyn Readiness>` must stay object-safe, so the method is
//! `#[async_trait]` rather than `impl Future`.

/// Dependency health check. Implementations must return promptly; the caller
/// enforces the timeout.
#[async_trait::async_trait]
pub trait Readiness: Send + Sync {
    async fn check(&self) -> Result<(), String>;
}
