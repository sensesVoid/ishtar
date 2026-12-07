//! Shared application state: validated settings, the readiness port, the
//! repository ports, and the durable event log the handlers depend on.

use std::sync::Arc;
use std::time::Duration;

use ishtar_core::config::Settings;
use ishtar_core::ports::{EventStore, ProjectRepository};
use ishtar_events::EventBus;

pub use ishtar_core::ports::Readiness;

/// Default SSE heartbeat comment interval.
pub const DEFAULT_SSE_HEARTBEAT: Duration = Duration::from_secs(15);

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
    events: Arc<dyn EventStore>,
    bus: EventBus,
    sse_heartbeat: Duration,
}

impl AppState {
    pub fn new(
        settings: Settings,
        readiness: Arc<dyn Readiness>,
        projects: Arc<dyn ProjectRepository>,
        events: Arc<dyn EventStore>,
        bus: EventBus,
    ) -> Self {
        Self {
            settings,
            readiness,
            projects,
            events,
            bus,
            sse_heartbeat: DEFAULT_SSE_HEARTBEAT,
        }
    }

    /// Override the SSE heartbeat interval. Used by tests to avoid a 15 s wait.
    pub fn with_sse_heartbeat(mut self, interval: Duration) -> Self {
        self.sse_heartbeat = interval;
        self
    }

    pub fn readiness(&self) -> Arc<dyn Readiness> {
        Arc::clone(&self.readiness)
    }

    pub fn projects(&self) -> Arc<dyn ProjectRepository> {
        Arc::clone(&self.projects)
    }

    pub fn events(&self) -> Arc<dyn EventStore> {
        Arc::clone(&self.events)
    }

    pub fn bus(&self) -> EventBus {
        self.bus.clone()
    }

    pub fn sse_heartbeat(&self) -> Duration {
        self.sse_heartbeat
    }
}
