//! Shared application state: validated settings plus the readiness port.

use std::sync::Arc;

use ishtar_core::config::Settings;

/// Dependency health check used by `GET /api/v1/ready`.
///
/// `Arc<dyn Readiness>` must stay object-safe, so the method is
/// `#[async_trait]` rather than `impl Future`.
#[async_trait::async_trait]
pub trait Readiness: Send + Sync {
    async fn check(&self) -> Result<(), String>;
}

/// Readiness stub used until the Postgres adapter lands in FND-03.
#[derive(Clone, Copy, Debug, Default)]
pub struct StaticReadiness;

#[async_trait::async_trait]
impl Readiness for StaticReadiness {
    async fn check(&self) -> Result<(), String> {
        Ok(())
    }
}

/// State shared by every handler. Cloning is cheap: settings are cloned once
/// per clone and the readiness port is behind an `Arc`.
#[derive(Clone)]
pub struct AppState {
    pub settings: Settings,
    readiness: Arc<dyn Readiness>,
}

impl AppState {
    pub fn new(settings: Settings, readiness: Arc<dyn Readiness>) -> Self {
        Self {
            settings,
            readiness,
        }
    }

    pub fn readiness(&self) -> Arc<dyn Readiness> {
        Arc::clone(&self.readiness)
    }
}
