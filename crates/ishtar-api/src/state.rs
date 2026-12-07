//! Shared application state: validated settings, the readiness port, and the
//! repository ports the handlers depend on.

use std::sync::Arc;

use ishtar_core::config::Settings;
use ishtar_core::ports::ProjectRepository;

pub use ishtar_core::ports::Readiness;

/// Readiness stub used by tests and by composition roots that have no
/// dependency to probe yet.
#[derive(Clone, Copy, Debug, Default)]
pub struct StaticReadiness;

#[async_trait::async_trait]
impl Readiness for StaticReadiness {
    async fn check(&self) -> Result<(), String> {
        Ok(())
    }
}

/// State shared by every handler. Cloning is cheap: settings are cloned once
/// per clone and the ports are behind an `Arc`.
#[derive(Clone)]
pub struct AppState {
    pub settings: Settings,
    readiness: Arc<dyn Readiness>,
    projects: Arc<dyn ProjectRepository>,
}

impl AppState {
    pub fn new(
        settings: Settings,
        readiness: Arc<dyn Readiness>,
        projects: Arc<dyn ProjectRepository>,
    ) -> Self {
        Self {
            settings,
            readiness,
            projects,
        }
    }

    pub fn readiness(&self) -> Arc<dyn Readiness> {
        Arc::clone(&self.readiness)
    }

    pub fn projects(&self) -> Arc<dyn ProjectRepository> {
        Arc::clone(&self.projects)
    }
}
