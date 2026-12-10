//! Shared application state: validated settings, the readiness port, the
//! repository ports, the model gateway port, and the durable event log the
//! handlers depend on.
//!
//! Port traits (`Arc<dyn …>`) appear here for repositories and the gateway —
//! concrete adapters (`PgSessionRepository`, `OpenCodeGateway`, …) are wired
//! in the composition root (`apps/api`). The artifact use case is held as the
//! concrete `ishtar_artifacts::ArtifactService` (itself built over ports),
//! matching the architecture crate map where `ishtar-artifacts` owns the
//! metadata service.

use std::sync::Arc;
use std::time::Duration;

use ishtar_agents::{AgentService, ImprovementService};
use ishtar_artifacts::ArtifactService;
use ishtar_core::config::Settings;
use ishtar_core::metrics::MemoryMetrics;
use ishtar_core::ports::{
    ApprovalRepository, ArtifactCreator, AuditRepository, EventStore, GenerativeUi, MemoryPort,
    MemoryRetrievalRepository, MessageRepository, MetricsSource, ModelGateway, ProjectRepository,
    SessionRepository, ToolRepository,
};

use crate::metrics::MetricsRegistry;
use ishtar_core::services::{
    ActionRateRegistry, ChatService, ConfigVersionService, EventOnlyAuditRepository,
    GenerativeActionService, InFlightRegistry, MemoryAdminService, MemoryContextService,
    ProjectService, SessionService, new_action_rate_registry, new_in_flight_registry,
};
use ishtar_events::EventBus;
use ishtar_mcp::{McpManager, McpToolGateway};
use ishtar_openui::OpenUiContract;
use ishtar_tools::ToolRegistry;

pub use ishtar_core::ports::{
    ArtifactReadiness, MemoryReadiness, OpenCodeReadiness, Readiness, WorkerReadiness,
};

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

/// MEM-06 composite readiness: the primary check (Postgres) gates
/// `GET /api/v1/ready`, while the optional memory component is only
/// *reported* via `memory_status` — degraded/unavailable memory maps to
/// an overall `degraded` response, never to `unavailable`, because chat
/// keeps working without recall. Without a separate memory component the
/// primary's own `memory_status` is used (the `None` default for
/// pre-MEM-06 primaries keeps the old `{"status":"ok"}` shape).
#[derive(Clone)]
pub struct CompositeReadiness {
    primary: Arc<dyn Readiness>,
    memory: Option<Arc<dyn Readiness>>,
    /// EXT-06: optional OpenCode component (reported via
    /// `opencode_status`); falls back to the primary's own status.
    opencode: Option<Arc<dyn Readiness>>,
    /// EXT-06: optional artifact-store component (reported via
    /// `artifact_status`); falls back to the primary's own status.
    artifact: Option<Arc<dyn Readiness>>,
}

impl CompositeReadiness {
    /// Wrap `primary` (hard gate) plus the memory component to report.
    pub fn new(primary: Arc<dyn Readiness>, memory: Option<Arc<dyn Readiness>>) -> Self {
        Self {
            primary,
            memory,
            opencode: None,
            artifact: None,
        }
    }

    /// Wrap `primary` plus a required memory component.
    pub fn with_memory(primary: Arc<dyn Readiness>, memory: Arc<dyn Readiness>) -> Self {
        Self::new(primary, Some(memory))
    }

    /// EXT-06: also report the OpenCode component wired here.
    pub fn with_opencode(mut self, opencode: Arc<dyn Readiness>) -> Self {
        self.opencode = Some(opencode);
        self
    }

    /// EXT-06: also report the artifact-store component wired here.
    pub fn with_artifact(mut self, artifact: Arc<dyn Readiness>) -> Self {
        self.artifact = Some(artifact);
        self
    }
}

/// EXT-06 readiness adapter over the artifact service: probes the
/// blob store (root present + writable probe file).
pub struct ArtifactReadinessAdapter {
    artifacts: Arc<ArtifactService>,
}

impl ArtifactReadinessAdapter {
    pub fn new(artifacts: Arc<ArtifactService>) -> Self {
        Self { artifacts }
    }
}

#[async_trait::async_trait]
impl Readiness for ArtifactReadinessAdapter {
    async fn check(&self) -> Result<(), String> {
        self.artifacts
            .check()
            .await
            .map_err(|error| error.to_string())
    }

    async fn artifact_status(&self) -> Option<ArtifactReadiness> {
        Some(match self.artifacts.check().await {
            Ok(()) => ArtifactReadiness::Ok,
            Err(_) => ArtifactReadiness::Degraded,
        })
    }
}

/// EXT-06 readiness adapter over the OpenCode gateway: calls the
/// gateway health endpoint (the `/ready` handler bounds it to 2 s).
pub struct OpenCodeReadinessAdapter {
    gateway: Arc<dyn ModelGateway>,
}

impl OpenCodeReadinessAdapter {
    pub fn new(gateway: Arc<dyn ModelGateway>) -> Self {
        Self { gateway }
    }
}

#[async_trait::async_trait]
impl Readiness for OpenCodeReadinessAdapter {
    async fn check(&self) -> Result<(), String> {
        self.gateway
            .health()
            .await
            .map(|_| ())
            .map_err(|error| error.to_string())
    }

    async fn opencode_status(&self) -> Option<OpenCodeReadiness> {
        Some(match self.gateway.health().await {
            Ok(_) => OpenCodeReadiness::Ok,
            Err(_) => OpenCodeReadiness::Degraded,
        })
    }
}

#[async_trait::async_trait]
impl Readiness for CompositeReadiness {
    async fn check(&self) -> Result<(), String> {
        self.primary.check().await
    }

    async fn memory_status(&self) -> Option<MemoryReadiness> {
        match &self.memory {
            Some(memory) => memory.memory_status().await,
            None => self.primary.memory_status().await,
        }
    }

    async fn worker_status(&self) -> Option<WorkerReadiness> {
        // Worker freshness is a property of the primary (Postgres)
        // check, never of the memory component.
        self.primary.worker_status().await
    }

    async fn artifact_status(&self) -> Option<ArtifactReadiness> {
        match &self.artifact {
            Some(artifact) => artifact.artifact_status().await,
            None => self.primary.artifact_status().await,
        }
    }

    async fn opencode_status(&self) -> Option<OpenCodeReadiness> {
        match &self.opencode {
            Some(opencode) => opencode.opencode_status().await,
            None => self.primary.opencode_status().await,
        }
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
    artifacts: Arc<ArtifactService>,
    events: Arc<dyn EventStore>,
    bus: EventBus,
    sse_heartbeat: Duration,
    /// COR-07 busy-guard registry shared by every per-request
    /// `ChatService` (the service itself is cheap and rebuilt per
    /// handler, so the one-in-flight state must live here).
    chat_in_flight: InFlightRegistry,
    /// GUI-04: the generative-UI contract used to validate action
    /// calls. Defaults to the embedded contract; tests may override.
    generative_ui: Arc<dyn GenerativeUi>,
    /// GUI-04: audit repository for dispatched actions. `None` falls
    /// back to the event-only recorder (the `openui.action` event is
    /// still appended, no `audit_logs` row is written).
    audit: Option<Arc<dyn AuditRepository>>,
    /// GUI-04 per-session action rate-limit registry, shared by every
    /// per-request `GenerativeActionService` (same rationale as
    /// `chat_in_flight`).
    action_rate: ActionRateRegistry,
    /// MEM-03: Mem_Gods memory port for chat injection and the memory
    /// read routes. `None` (composition roots without a sidecar) makes
    /// chat send plain prompts and memory routes return 503.
    memory: Option<Arc<dyn MemoryPort>>,
    /// MEM-03: retrieval provenance persistence, wired together with
    /// `memory` by [`AppState::with_memory_context`].
    memory_retrievals: Option<Arc<dyn MemoryRetrievalRepository>>,
    /// MEM-05: the audited memory write service, wired by
    /// [`AppState::with_memory_admin`]. `None` (composition roots
    /// without a sidecar) makes the write routes return 503; reads
    /// are unaffected.
    memory_admin: Option<Arc<MemoryAdminService>>,
    /// AGT-01: the agent use case (Postgres repository + sidecar-backed
    /// skill resolver), wired by the composition root. `None` makes the
    /// agent routes return 503; skill-free agent writes still work when
    /// the resolver has no memory behind it.
    agents: Option<Arc<AgentService>>,
    /// AGT-02: the in-code tool registry (built-ins wired from code
    /// at startup and projected into Postgres). Held for the AGT-03
    /// execution gate; no HTTP route dispatches tools yet.
    /// `None` in composition roots/tests that do not wire tools.
    tools: Option<Arc<ToolRegistry>>,
    /// AGT-07: the Postgres tool-registry projection + `agent_tools`
    /// assignment port behind `GET /tools` and the per-agent tool
    /// assignment routes (the AGT-02 port doc reserves these rows for
    /// UI/assignment). `None` makes those routes return 503.
    tool_repo: Option<Arc<dyn ToolRepository>>,
    /// AGT-03: the ISHTAR MCP tool gateway served at `/mcp` (its own
    /// bearer check inside `ishtar-mcp`; the API auth middleware
    /// exempts the path). `None` leaves `/mcp` unmounted.
    mcp_gateway: Option<Arc<McpToolGateway>>,
    /// AGT-04: persistent task lifecycle + execution records. `None`
    /// makes `/tasks` + `/executions` return 503; production wires
    /// `PgTaskRepository` + `PgExecutionRepository` +
    /// `PgToolCallRepository`.
    tasks: Option<Arc<ishtar_orchestrator::TaskService>>,
    /// AGT-05: exact-payload approvals + explicit permissions.
    /// `None` makes `/approvals` return 503.
    approvals: Option<Arc<dyn ApprovalRepository>>,
    /// AUT-03: workflow definitions + runs (Postgres repository;
    /// execution happens in the worker's workflow scheduler).
    /// `None` makes `/workflows` return 503.
    workflows: Option<Arc<ishtar_scheduler::PgWorkflowRepository>>,
    /// AUT-05: scheduled jobs + manual runs (Postgres repository).
    /// `None` makes `/schedules` return 503.
    schedules: Option<Arc<ishtar_scheduler::PgScheduleRepository>>,
    /// EXT-01: controlled improvement proposals + dry-run evaluation
    /// (Postgres repository + agent/skill/tool ports + model
    /// gateway). `None` makes the improvement routes return 503.
    improvements: Option<Arc<ImprovementService>>,
    /// EXT-02: generic configuration versions (list/get/diff/
    /// rollback/put-settings over workflow/schedule/project/
    /// settings, plus the agent read model). `None` makes the
    /// config-version routes return 503.
    config_versions: Option<Arc<ConfigVersionService>>,
    /// EXT-03: external MCP server manager (Postgres-backed
    /// lifecycle + discovery + proxied calls through the gateway).
    /// `None` makes the `/mcp/servers` routes return 503.
    mcp_manager: Option<Arc<McpManager>>,
    /// EXT-04: plugin lifecycle manager (Postgres-backed
    /// lifecycle + sandboxed WASM tool dispatch through the
    /// gateway). `None` makes the `/plugins` routes return 503.
    plugins: Option<Arc<ishtar_plugins::PluginManager>>,
    /// EXT-05: encrypted credential service (ChaCha20-Poly1305
    /// under the master keyring). `None` (no master key configured)
    /// makes the credential routes return 503 — fails closed,
    /// never a plaintext fallback.
    credentials: Option<Arc<ishtar_security::CredentialService>>,
    /// EXT-05: connections over encrypted credentials (scrubbed
    /// config, health probes). Wired together with `credentials`
    /// by [`AppState::with_connections`].
    connections: Option<Arc<ishtar_security::ConnectionService>>,
    /// EXT-06: HTTP metrics registry fed by the metrics middleware
    /// and rendered by `GET /api/v1/metrics`. Always present.
    http_metrics: Arc<MetricsRegistry>,
    /// EXT-06: memory-recall counters shared by every per-request
    /// `MemoryContextService` built in [`AppState::chat_service`].
    memory_metrics: Arc<MemoryMetrics>,
    /// EXT-06: database aggregates for the metrics endpoint
    /// (`PgMetricsRepository` in production). `None` omits the DB
    /// series instead of faking them.
    metrics_source: Option<Arc<dyn MetricsSource>>,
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
        artifacts: Arc<ArtifactService>,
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
            artifacts,
            events,
            bus,
            sse_heartbeat: DEFAULT_SSE_HEARTBEAT,
            chat_in_flight: new_in_flight_registry(),
            generative_ui: Arc::new(OpenUiContract::embedded().clone()),
            audit: None,
            action_rate: new_action_rate_registry(),
            memory: None,
            memory_retrievals: None,
            memory_admin: None,
            agents: None,
            tools: None,
            tool_repo: None,
            mcp_gateway: None,
            tasks: None,
            approvals: None,
            workflows: None,
            schedules: None,
            improvements: None,
            config_versions: None,
            mcp_manager: None,
            plugins: None,
            credentials: None,
            connections: None,
            http_metrics: Arc::new(MetricsRegistry::new()),
            memory_metrics: Arc::new(MemoryMetrics::new()),
            metrics_source: None,
        }
    }

    /// EXT-06: wire the database metrics snapshot source.
    pub fn with_metrics_source(mut self, source: Arc<dyn MetricsSource>) -> Self {
        self.metrics_source = Some(source);
        self
    }

    /// EXT-06: the HTTP metrics registry (middleware + handler).
    pub fn http_metrics(&self) -> Arc<MetricsRegistry> {
        Arc::clone(&self.http_metrics)
    }

    /// EXT-06: shared memory-recall counters.
    pub fn memory_metrics(&self) -> Arc<MemoryMetrics> {
        Arc::clone(&self.memory_metrics)
    }

    /// EXT-06: the database metrics source, when wired.
    pub fn metrics_source(&self) -> Option<Arc<dyn MetricsSource>> {
        self.metrics_source.clone()
    }

    /// The audit repository, when wired (`GET /api/v1/audit/verify`).
    pub fn audit(&self) -> Option<Arc<dyn AuditRepository>> {
        self.audit.clone()
    }

    /// Override the generative-UI contract (GUI-04). The default is
    /// the embedded contract from `contracts/openui/`.
    pub fn with_generative_ui(mut self, ui: Arc<dyn GenerativeUi>) -> Self {
        self.generative_ui = ui;
        self
    }

    /// Wire Mem_Gods memory (MEM-03): the read port plus the retrieval
    /// provenance repository the chat service stamps on each user turn.
    /// An unavailable sidecar behind the port is fine — recall degrades
    /// to `metadata.memory = "unavailable"` instead of failing chat.
    pub fn with_memory_context(
        mut self,
        memory: Arc<dyn MemoryPort>,
        retrievals: Arc<dyn MemoryRetrievalRepository>,
    ) -> Self {
        self.memory = Some(memory);
        self.memory_retrievals = Some(retrievals);
        self
    }

    /// Wire the audited memory write service (MEM-05). The service
    /// is built by the composition root from the sidecar write port
    /// and the Postgres admin repository; the write routes return
    /// 503 until it is wired. Auth (the local-user bearer token) is
    /// enforced by middleware before any handler runs.
    pub fn with_memory_admin(mut self, service: Arc<MemoryAdminService>) -> Self {
        self.memory_admin = Some(service);
        self
    }

    /// Wire the agent service (AGT-01). The composition root builds it
    /// from `PgAgentRepository` plus a skill resolver over the memory
    /// port (or an unavailable resolver when memory is unwired, so
    /// skill-free writes still succeed).
    pub fn with_agents(mut self, service: Arc<AgentService>) -> Self {
        self.agents = Some(service);
        self
    }

    /// Wire the tool registry (AGT-02). The composition root builds
    /// it from the built-in tools and syncs the Postgres projection;
    /// dispatch still requires assignment + policy (AGT-03/05).
    pub fn with_tools(mut self, registry: Arc<ToolRegistry>) -> Self {
        self.tools = Some(registry);
        self
    }

    /// Wire the tool registry projection + assignment repository
    /// (AGT-07). The composition root passes the same
    /// `PgToolRepository` it syncs the in-code registry into.
    pub fn with_tool_repository(mut self, repo: Arc<dyn ToolRepository>) -> Self {
        self.tool_repo = Some(repo);
        self
    }

    /// Wire the AGT-04 task lifecycle service.
    pub fn with_tasks(mut self, service: Arc<ishtar_orchestrator::TaskService>) -> Self {
        self.tasks = Some(service);
        self
    }

    /// Wire the AGT-05 approval repository.
    pub fn with_approvals(mut self, approvals: Arc<dyn ApprovalRepository>) -> Self {
        self.approvals = Some(approvals);
        self
    }

    /// Wire the AUT-05 schedule repository.
    pub fn with_schedules(
        mut self,
        schedules: Arc<ishtar_scheduler::PgScheduleRepository>,
    ) -> Self {
        self.schedules = Some(schedules);
        self
    }

    /// Wire the EXT-01 improvement service. The composition root
    /// builds it from `PgImprovementRepository`, the shared agent
    /// service + skill resolver, the tool repository, and the model
    /// gateway.
    pub fn with_improvements(mut self, service: Arc<ImprovementService>) -> Self {
        self.improvements = Some(service);
        self
    }

    /// Wire the EXT-02 generic configuration-version service. The
    /// composition root builds it from `PgConfigVersionRepository`
    /// plus the workflow/schedule restore ports.
    pub fn with_config_versions(mut self, service: Arc<ConfigVersionService>) -> Self {
        self.config_versions = Some(service);
        self
    }

    /// Wire the EXT-03 external MCP server manager. The
    /// composition root builds it from `PgMcpServerRepository` +
    /// `PgToolRepository` and also hands it to the MCP gateway.
    pub fn with_mcp_manager(mut self, manager: Arc<McpManager>) -> Self {
        self.mcp_manager = Some(manager);
        self
    }

    /// Wire the EXT-04 plugin manager. The composition root
    /// builds it from `PgPluginRepository` + `PgToolRepository`
    /// and also hands it to the MCP gateway.
    pub fn with_plugins(mut self, manager: Arc<ishtar_plugins::PluginManager>) -> Self {
        self.plugins = Some(manager);
        self
    }

    /// Wire the EXT-05 encrypted credential + connection
    /// services. The composition root builds them only when a
    /// master key is available (env or OS keyring); without one
    /// both stay `None` and the routes return 503.
    pub fn with_connections(
        mut self,
        credentials: Arc<ishtar_security::CredentialService>,
        connections: Arc<ishtar_security::ConnectionService>,
    ) -> Self {
        self.credentials = Some(credentials);
        self.connections = Some(connections);
        self
    }

    /// Wire the AUT-03 workflow repository.
    pub fn with_workflows(
        mut self,
        workflows: Arc<ishtar_scheduler::PgWorkflowRepository>,
    ) -> Self {
        self.workflows = Some(workflows);
        self
    }

    /// Wire the AGT-03 MCP tool gateway: mounts `/mcp` on the router
    /// (bearer-checked inside `ishtar-mcp`) and enforces per-execution
    /// tokens + agent assignment on every call.
    pub fn with_mcp_gateway(mut self, gateway: Arc<McpToolGateway>) -> Self {
        self.mcp_gateway = Some(gateway);
        self
    }

    /// Wire the Postgres audit repository (GUI-04): dispatched
    /// actions write an `audit_logs` row plus the `openui.action`
    /// event in one transaction. Without it, actions still emit the
    /// event through the event store but write no audit row.
    pub fn with_audit_repository(mut self, audit: Arc<dyn AuditRepository>) -> Self {
        self.audit = Some(audit);
        self
    }

    /// Override the SSE heartbeat interval. Used by tests to avoid a 15 s wait.
    pub fn with_sse_heartbeat(mut self, interval: Duration) -> Self {
        self.sse_heartbeat = interval;
        self
    }

    /// The session lifecycle use case, assembled from the ports in state.
    /// Cheap to build per request: it only clones three `Arc`s.
    /// The generative-action dispatcher (GUI-04), assembled from the
    /// ports in state. Cheap to build per request; the rate registry
    /// is shared so the per-session limit holds across requests.
    pub fn generative_action_service(&self) -> GenerativeActionService {
        let artifacts: Arc<dyn ArtifactCreator> = self.artifacts.clone();
        let audit: Arc<dyn AuditRepository> = match &self.audit {
            Some(audit) => Arc::clone(audit),
            None => Arc::new(EventOnlyAuditRepository::new(Arc::clone(&self.events))),
        };
        GenerativeActionService::with_rate_registry(
            Arc::clone(&self.messages),
            Arc::clone(&self.sessions),
            Arc::clone(&self.projects),
            artifacts,
            Arc::clone(&self.generative_ui),
            audit,
            Arc::clone(&self.action_rate),
        )
    }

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

    /// The generative-UI contract (GUI-06): the same embedded instance
    /// used for action validation now also composes `openui` prompts
    /// and validates responses before persistence.
    pub fn generative_ui(&self) -> Arc<dyn GenerativeUi> {
        Arc::clone(&self.generative_ui)
    }

    /// The chat streaming use case, assembled from the ports in state.
    pub fn chat_service(&self) -> ChatService {
        let mut service = ChatService::with_in_flight_registry(
            Arc::clone(&self.sessions),
            Arc::clone(&self.messages),
            Arc::clone(&self.gateway),
            Arc::clone(&self.chat_in_flight),
        )
        .with_generative_ui(Arc::clone(&self.generative_ui));
        // MEM-03: wire recall + provenance when the composition root
        // provided memory; without it chat behaves exactly as pre-MEM-03.
        if let Some(memory) = &self.memory {
            service = service.with_memory_context(
                MemoryContextService::new(
                    Arc::clone(memory),
                    self.memory_retrievals.clone(),
                    Some(Arc::clone(&self.events)),
                )
                // EXT-06: shared recall counters for /metrics.
                .with_metrics(Arc::clone(&self.memory_metrics)),
            );
        }
        service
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

    /// The Mem_Gods memory port, when wired (MEM-03).
    pub fn memory(&self) -> Option<Arc<dyn MemoryPort>> {
        self.memory.clone()
    }

    /// The retrieval provenance repository, when wired (MEM-03).
    pub fn memory_retrievals(&self) -> Option<Arc<dyn MemoryRetrievalRepository>> {
        self.memory_retrievals.clone()
    }

    /// The audited memory write service, when wired (MEM-05).
    pub fn memory_admin(&self) -> Option<Arc<MemoryAdminService>> {
        self.memory_admin.clone()
    }

    /// The agent use case (AGT-01), when wired.
    pub fn agents(&self) -> Option<Arc<AgentService>> {
        self.agents.clone()
    }

    /// The tool registry, when wired (AGT-02).
    pub fn tools(&self) -> Option<Arc<ToolRegistry>> {
        self.tools.clone()
    }

    /// The tool projection/assignment repository, when wired (AGT-07).
    pub fn tool_repo(&self) -> Option<Arc<dyn ToolRepository>> {
        self.tool_repo.clone()
    }

    /// The AGT-04 task service, when wired.
    pub fn tasks(&self) -> Option<Arc<ishtar_orchestrator::TaskService>> {
        self.tasks.clone()
    }

    /// The AGT-05 approval repository, when wired.
    pub fn approvals(&self) -> Option<Arc<dyn ApprovalRepository>> {
        self.approvals.clone()
    }

    /// The MCP tool gateway, when wired (AGT-03).
    pub fn mcp_gateway(&self) -> Option<Arc<McpToolGateway>> {
        self.mcp_gateway.clone()
    }

    /// The AUT-03 workflow repository, when wired.
    pub fn workflows(&self) -> Option<Arc<ishtar_scheduler::PgWorkflowRepository>> {
        self.workflows.clone()
    }

    /// The AUT-05 schedule repository, when wired.
    pub fn schedules(&self) -> Option<Arc<ishtar_scheduler::PgScheduleRepository>> {
        self.schedules.clone()
    }

    /// The EXT-01 improvement service, when wired.
    pub fn improvements(&self) -> Option<Arc<ImprovementService>> {
        self.improvements.clone()
    }

    /// The EXT-02 config-version service, when wired.
    pub fn config_versions(&self) -> Option<Arc<ConfigVersionService>> {
        self.config_versions.clone()
    }

    /// The EXT-03 external MCP server manager, when wired.
    pub fn mcp_manager(&self) -> Option<Arc<McpManager>> {
        self.mcp_manager.clone()
    }

    /// The EXT-04 plugin manager, when wired.
    pub fn plugins(&self) -> Option<Arc<ishtar_plugins::PluginManager>> {
        self.plugins.clone()
    }

    /// The EXT-05 credential service, when wired.
    pub fn credentials(&self) -> Option<Arc<ishtar_security::CredentialService>> {
        self.credentials.clone()
    }

    /// The EXT-05 connection service, when wired.
    pub fn connections(&self) -> Option<Arc<ishtar_security::ConnectionService>> {
        self.connections.clone()
    }

    /// The artifact upload/version/read use case (COR-06).
    pub fn artifacts(&self) -> Arc<ArtifactService> {
        Arc::clone(&self.artifacts)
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
