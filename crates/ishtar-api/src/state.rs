//! Shared application state: validated settings, the readiness port, the
//! repository ports, the model gateway port, and the durable event log the
//! handlers depend on.
//!
//! Only port traits (`Arc<dyn …>`) appear here — concrete adapters
//! (`PgSessionRepository`, `OpenCodeGateway`, …) are wired in the composition
//! root (`apps/api`), keeping `ishtar-api` free of adapter dependencies.

use std::sync::Arc;
use std::time::Duration;

use ishtar_core::config::Settings;
use ishtar_core::ports::{
    EventStore, MessageRepository, ModelGateway, ProjectRepository, SessionRepository,
};
use ishtar_core::services::{ChatService, ProjectService, SessionService};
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
    sessions: Arc<dyn SessionRepository>,
    messages: Arc<dyn MessageRepository>,
    gateway: Arc<dyn ModelGateway>,
    events: Arc<dyn EventStore>,
    bus: EventBus,
    sse_heartbeat: Duration,
}

impl AppState {
    // Composition roots wire every port explicitly; the argument list is
    // the wiring checklist.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        settings: Settings,
        readiness: Arc<dyn Readiness>,
        projects: Arc<dyn ProjectRepository>,
        sessions: Arc<dyn SessionRepository>,
        messages: Arc<dyn MessageRepository>,
        gateway: Arc<dyn ModelGateway>,
        events: Arc<dyn EventStore>,
        bus: EventBus,
    ) -> Self {
        Self {
            settings,
            readiness,
            projects,
            sessions,
            messages,
            gateway,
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

    /// The session lifecycle use case, assembled from the ports in state.
    /// Cheap to build per request: it only clones three `Arc`s.
    pub fn session_service(&self) -> SessionService {
        SessionService::new(
            Arc::clone(&self.sessions),
            Arc::clone(&self.projects),
            Arc::clone(&self.gateway),
        )
    }

    /// The project settings use case, assembled from the ports in state.
    pub fn project_service(&self) -> ProjectService {
        ProjectService::new(Arc::clone(&self.projects))
    }

    /// The chat streaming use case, assembled from the ports in state.
    pub fn chat_service(&self) -> ChatService {
        ChatService::new(
            Arc::clone(&self.sessions),
            Arc::clone(&self.messages),
            Arc::clone(&self.gateway),
        )
    }

    pub fn readiness(&self) -> Arc<dyn Readiness> {
        Arc::clone(&self.readiness)
    }

    pub fn projects(&self) -> Arc<dyn ProjectRepository> {
        Arc::clone(&self.projects)
    }

    pub fn sessions(&self) -> Arc<dyn SessionRepository> {
        Arc::clone(&self.sessions)
    }

    pub fn messages(&self) -> Arc<dyn MessageRepository> {
        Arc::clone(&self.messages)
    }

    pub fn gateway(&self) -> Arc<dyn ModelGateway> {
        Arc::clone(&self.gateway)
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
