//! ISHTAR worker composition root (AGT-03): the first real execution
//! wiring — Postgres, the OpenCode gateway, the Mem_Gods memory port,
//! the tool registry, and [`ishtar_orchestrator::run_task`] over
//! injected ports.
//!
//! Task claiming is intentionally **not** wired yet: the `tasks` table
//! and task repository land in AGT-04 (Phase 4), and event/tool-call/
//! approval persistence sinks are AGT-04/AGT-05 seams. Until then the
//! worker assembles the full runner (so a missing dependency fails at
//! startup, not mid-execution), logs the pending prerequisite, and
//! parks until shutdown. `run_task` itself is exercised end-to-end by
//! the orchestrator test suite against a fake gateway.

use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use ishtar_agents::MemorySkillResolver;
use ishtar_api::init_tracing;
use ishtar_artifacts::{ArtifactService, FsBlobStore};
use ishtar_core::config::{Environment, Settings};
use ishtar_core::ports::{
    ApprovedMemoryWriter, ArtifactCreator, EventStore, MemoryPort, MemoryRetrievalRepository,
    MemoryWritePort, ModelGateway, ProjectRepository, SkillRepository,
};
use ishtar_core::services::MemoryAdminService;
use ishtar_database::{
    PgAgentRepository, PgArtifactRepository, PgMemoryAdminRepository, PgMemoryRetrievalRepository,
    PgMemoryScopeRepository, PgProjectRepository, PgToolRepository, migrate,
};
use ishtar_events::{EventBus, PgEventStore};
use ishtar_memory::{
    MemGodsMemoryAdapter, MemGodsMemoryAdmin, MemoryRouter, Sidecar, SidecarConfig,
};
use ishtar_models::{OpenCodeGateway, OpenCodeGatewayConfig};
use ishtar_orchestrator::{EventStoreEventSink, NoopSinks, RunnerDeps};
use ishtar_tools::{
    AuditedMemoryRemember, ReqwestWebFetcher, ToolDeps, UnavailableTaskStatusPort,
    UnavailableWebSearchProvider, build_registry, sync_registry,
};
use sqlx::postgres::PgPoolOptions;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    dotenvy::dotenv().ok();

    let settings = Settings::from_env()?;
    init_tracing(&settings);

    let pool = PgPoolOptions::new()
        .max_connections(5)
        .connect(&settings.database_url)
        .await
        .with_context(|| "failed to connect to the database")?;

    let run_migrations = match std::env::var("ISHTAR_RUN_MIGRATIONS") {
        Ok(value) => value.trim().eq_ignore_ascii_case("true"),
        Err(_) => settings.env != Environment::Prod,
    };
    if run_migrations {
        migrate::run(&pool)
            .await
            .with_context(|| "failed to run database migrations")?;
    } else if settings.env == Environment::Prod {
        migrate::ensure_current(&pool)
            .await
            .with_context(|| "database schema is behind; set ISHTAR_RUN_MIGRATIONS=true")?;
    }

    let bus = EventBus::new();
    let events = Arc::new(PgEventStore::new(pool.clone(), bus.clone()));

    let gateway = OpenCodeGateway::new(OpenCodeGatewayConfig::from_env())
        .with_context(|| "failed to create the OpenCode gateway")?;
    let gateway: Arc<dyn ModelGateway> = Arc::new(gateway);

    let projects = Arc::new(PgProjectRepository::new(pool.clone(), bus.clone()));
    let artifacts = Arc::new(ArtifactService::new(
        Arc::new(PgArtifactRepository::new(pool.clone(), bus.clone())),
        Arc::new(FsBlobStore::new(settings.data_dir.clone())),
        projects.clone(),
    ));

    // The supervised Mem_Gods sidecar (same degraded posture as the
    // API: an unavailable sidecar never blocks startup; required-scope
    // executions fail explicitly, others proceed without memory).
    let memory_sidecar = match SidecarConfig::from_env() {
        Ok(config) => {
            let sidecar = Sidecar::start(config.clone()).await;
            match sidecar.status().await {
                ishtar_memory::SidecarStatus::Healthy => {
                    tracing::info!(db_root = %config.db_root.display(), "Mem_Gods sidecar healthy");
                }
                other => {
                    tracing::warn!(status = ?other, "Mem_Gods sidecar unavailable; memory will degrade");
                }
            }
            let scopes = Arc::new(PgMemoryScopeRepository::new(pool.clone()));
            let router = MemoryRouter::new(config.db_root.clone(), scopes);
            let adapter = Arc::new(MemGodsMemoryAdapter::new(sidecar.clone(), router));
            let memory: Arc<dyn MemoryPort> = adapter.clone();
            let writes: Arc<dyn MemoryWritePort> =
                Arc::new(MemGodsMemoryAdmin::new((*adapter).clone()));
            Some((sidecar, adapter, memory, writes))
        }
        Err(error) => {
            tracing::warn!(error = %error, "invalid MEM_GODS_* config; memory unwired");
            None
        }
    };

    let skill_resolver: Arc<dyn SkillRepository> = match &memory_sidecar {
        Some((_, _, memory, _)) => Arc::new(MemorySkillResolver::new(memory.clone())),
        None => Arc::new(MemorySkillResolver::unavailable()),
    };

    // Built-in tools, projected into Postgres exactly as the API does.
    let artifact_creator: Arc<dyn ArtifactCreator> = artifacts.clone();
    let project_repo: Arc<dyn ProjectRepository> = projects.clone();
    let tool_memory: Option<Arc<dyn MemoryPort>> = memory_sidecar
        .as_ref()
        .map(|(_, _, memory, _)| memory.clone());
    let tool_memory_writer: Option<Arc<dyn ApprovedMemoryWriter>> =
        memory_sidecar.as_ref().map(|(_, _, _, writes)| {
            let admin = MemoryAdminService::new(
                writes.clone(),
                Arc::new(PgMemoryAdminRepository::new(pool.clone(), bus.clone())),
            );
            Arc::new(AuditedMemoryRemember::new(admin)) as Arc<dyn ApprovedMemoryWriter>
        });
    let tool_deps =
        ToolDeps {
            artifacts: Some(artifact_creator),
            projects: Some(project_repo),
            memory: tool_memory,
            memory_writer: tool_memory_writer,
            skills: Some(skill_resolver.clone()),
            web_search: Arc::new(UnavailableWebSearchProvider),
            web_fetcher: Arc::new(ReqwestWebFetcher::new().map_err(|error| {
                anyhow::anyhow!("failed to create the web fetch client: {error}")
            })?),
            task_status: Arc::new(UnavailableTaskStatusPort),
            data_dir: settings.data_dir.clone(),
            shell_enabled: false,
        };
    let tool_registry =
        Arc::new(build_registry(tool_deps).context("failed to register built-in tools")?);
    let tool_repo = PgToolRepository::new(pool.clone());
    let synced = sync_registry(&tool_repo, &tool_registry)
        .await
        .context("failed to project the tool registry into Postgres")?;
    tracing::info!(tools = synced.len(), "registered built-in tools");

    // The AGT-03 runner, fully assembled. Task transitions, tool-call
    // persistence, and approval records stay no-op until AGT-04
    // (tasks/executions/tool_calls tables) and AGT-05 (approvals)
    // land; events already persist durably through EventStore.
    let memory_retrievals: Option<Arc<dyn MemoryRetrievalRepository>> =
        Some(Arc::new(PgMemoryRetrievalRepository::new(pool.clone())));
    let _agent_repository = Arc::new(PgAgentRepository::new(pool.clone(), bus.clone()));
    let signer = ishtar_mcp::TokenSigner::from_env_or(
        std::env::var("ISHTAR_MCP_TOKEN_KEY").ok().as_deref(),
        &settings.auth_token,
    );
    if signer.is_none() {
        tracing::warn!("no MCP token key configured; executions will carry no tool token");
    }
    let events_dyn: Arc<dyn EventStore> = events.clone();
    let _runner = RunnerDeps {
        gateway: gateway.clone(),
        skills: skill_resolver.clone(),
        memory: memory_sidecar
            .as_ref()
            .map(|(_, _, memory, _)| memory.clone()),
        retrievals: memory_retrievals,
        transitions: Arc::new(NoopSinks),
        events: Arc::new(EventStoreEventSink::new(events_dyn)),
        tool_calls: Arc::new(NoopSinks),
        approvals: Arc::new(NoopSinks),
        signer,
    };
    // `run_task` is the entry point the claiming loop will call:
    // ishtar_orchestrator::run_task(&_runner, request).await

    tracing::info!(
        "ishtar-worker ready; task claiming awaits AGT-04 (tasks table/repository pending)"
    );
    let mut tick = tokio::time::interval(Duration::from_secs(60));
    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => break,
            _ = tick.tick() => {
                tracing::debug!("ishtar-worker idle; awaiting AGT-04 task repository");
            }
        }
    }

    if let Some((sidecar, _, _, _)) = &memory_sidecar {
        sidecar.shutdown().await;
    }
    Ok(())
}
