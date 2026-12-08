//! ISHTAR worker composition root (AGT-04 + AUT-02): Postgres,
//! OpenCode gateway, Mem_Gods memory, tool registry, persistent task
//! claiming (`CREATED` + `READY` retry; `FOR UPDATE SKIP LOCKED`; one
//! execution per claim; `ISHTAR_WORKER_CONCURRENCY`, default 2),
//! execution + tool-call persistence, event log, cancellation
//! watching, retry, worker-restart recovery, the 5 s scheduler loop
//! claiming due scheduled jobs and failed-run retries, 10 s worker
//! heartbeats, and graceful shutdown on SIGINT/SIGTERM (Unix SIGTERM;
//! SIGINT on Windows): stop claiming, drain up to 30 s, then
//! interrupt and fail any remainder with `worker_shutdown`.

mod runtime;

use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use anyhow::Context;
use ishtar_agents::MemorySkillResolver;
use ishtar_api::init_tracing;
use ishtar_artifacts::{ArtifactService, FsBlobStore};
use ishtar_core::config::{Environment, Settings};
use ishtar_core::ports::{
    ApprovedMemoryWriter, ArtifactCreator, MemoryPort, MemoryWritePort, ModelGateway,
    ProjectRepository, SkillRepository,
};
use ishtar_core::services::MemoryAdminService;
use ishtar_database::{
    PgArtifactRepository, PgMemoryAdminRepository, PgMemoryRetrievalRepository,
    PgMemoryScopeRepository, PgProjectRepository, PgTaskStatusPort, PgToolRepository, migrate,
};
use ishtar_events::{EventBus, PgEventStore};
use ishtar_memory::{
    MemGodsMemoryAdapter, MemGodsMemoryAdmin, MemoryRouter, Sidecar, SidecarConfig,
};
use ishtar_models::{OpenCodeGateway, OpenCodeGatewayConfig};
use ishtar_tools::{
    AuditedMemoryRemember, ReqwestWebFetcher, ToolDeps, UnavailableWebSearchProvider,
    build_registry, sync_registry,
};
use sqlx::postgres::PgPoolOptions;

#[cfg(test)]
mod runtime_tests;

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
            task_status: Arc::new(PgTaskStatusPort::new(pool.clone())),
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

    // AGT-04: persistent claiming + execution pipeline.
    let memory_retrievals: Option<Arc<dyn ishtar_core::ports::MemoryRetrievalRepository>> =
        Some(Arc::new(PgMemoryRetrievalRepository::new(pool.clone())));
    let signer = ishtar_mcp::TokenSigner::from_env_or(
        std::env::var("ISHTAR_MCP_TOKEN_KEY").ok().as_deref(),
        &settings.auth_token,
    );
    if signer.is_none() {
        tracing::warn!("no MCP token key configured; executions will carry no tool token");
    }

    let shared = runtime::WorkerShared {
        pool: pool.clone(),
        bus: bus.clone(),
        events,
        gateway: gateway.clone(),
        skills: skill_resolver.clone(),
        memory: memory_sidecar
            .as_ref()
            .map(|(_, _, memory, _)| memory.clone()),
        retrievals: memory_retrievals,
        signer,
        projects: projects.clone(),
        registry: runtime::ExecutionRegistry::new(),
        tools: tool_registry.clone(),
        tool_repo: Arc::new(PgToolRepository::new(pool.clone()))
            as Arc<dyn ishtar_core::ports::ToolRepository>,
    };

    let shutdown = Arc::new(AtomicBool::new(false));
    let shutdown_task = shutdown.clone();
    let worker_task = tokio::spawn(runtime::run_worker(shared, shutdown_task));

    tracing::info!(
        concurrency = runtime::worker_concurrency(),
        "ishtar-worker ready; claiming tasks"
    );

    // Graceful shutdown (AUT-02): signal the loops to stop claiming,
    // then let `run_worker` drain in-flight executions (up to 30 s),
    // force-interrupt any remainder, and mark its heartbeat
    // `stopping` before returning — never abort the worker task.
    wait_for_shutdown_signal().await?;
    shutdown.store(true, std::sync::atomic::Ordering::SeqCst);
    let _ = worker_task.await;

    if let Some((sidecar, _, _, _)) = &memory_sidecar {
        sidecar.shutdown().await;
    }
    Ok(())
}

/// Wait for SIGINT (Ctrl-C) on every platform, plus SIGTERM on Unix.
async fn wait_for_shutdown_signal() -> anyhow::Result<()> {
    #[cfg(unix)]
    {
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = terminate.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
    Ok(())
}
