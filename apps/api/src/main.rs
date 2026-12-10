//! ISHTAR API composition root and HTTP binary.

use std::sync::Arc;

use anyhow::Context;
use ishtar_agents::{AgentService, ImprovementService, MemorySkillResolver};
use ishtar_api::{
    AppState, ArtifactReadinessAdapter, CompositeReadiness, OpenCodeReadinessAdapter, init_tracing,
    router,
};
use ishtar_artifacts::{ArtifactService, FsBlobStore};
use ishtar_core::config::{Environment, Settings};
use ishtar_core::permission::InstancePolicy;
use ishtar_core::ports::{
    AgentRepository, ApprovedMemoryWriter, ArtifactCreator, ConnectionRepository,
    CredentialRepository, McpServerRepository, MemoryPort, MemoryRetrievalRepository,
    MemoryWritePort, ModelGateway, PluginRepository, ProjectRepository, Readiness, SkillRepository,
    ToolRepository,
};
use ishtar_core::services::{ConfigVersionService, MemoryAdminService};
use ishtar_database::{
    PgAgentRepository, PgApprovalRepository, PgApprovalTaskPort, PgArtifactRepository,
    PgAuditRepository, PgConfigVersionRepository, PgConnectionRepository, PgCredentialRepository,
    PgExecutionRepository, PgImprovementRepository, PgMcpServerRepository, PgMemoryAdminRepository,
    PgMemoryRetrievalRepository, PgMemoryScopeRepository, PgMessageRepository, PgMetricsRepository,
    PgPermissionRepository, PgPluginRepository, PgProjectRepository, PgReadiness,
    PgSessionRepository, PgTaskRepository, PgTaskStatusPort, PgToolCallRepository,
    PgToolRepository, migrate,
};
use ishtar_events::{EventBus, PgEventStore};
use ishtar_memory::{
    MemGodsMemoryAdapter, MemGodsMemoryAdmin, MemoryRouter, Sidecar, SidecarConfig,
};
use ishtar_models::{OpenCodeGateway, OpenCodeGatewayConfig};
use ishtar_orchestrator::TaskService;
use ishtar_tools::{
    AuditedMemoryRemember, ReqwestWebFetcher, ToolDeps, build_registry, sync_registry,
    web_search_provider_from_values,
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

    // Migrations run by default in dev/test; prod must opt in explicitly and
    // otherwise refuses to start against a stale schema.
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

    let bind_addr = settings.bind_addr;
    let data_dir = settings.data_dir.clone();

    // The event bus fans out live events; the store persists then publishes, so
    // a subscriber that connects before an append sees it without a replay.
    let bus = EventBus::new();
    let events = Arc::new(PgEventStore::new(pool.clone(), bus.clone()));

    // The pinned OpenCode gateway (COR-01) behind the ModelGateway port;
    // `ishtar-api` only ever sees `Arc<dyn ModelGateway>`.
    let gateway = OpenCodeGateway::new(OpenCodeGatewayConfig::from_env())
        .with_context(|| "failed to create the OpenCode gateway")?;
    let gateway: Arc<dyn ModelGateway> = Arc::new(gateway);

    // The artifact service (COR-06): Postgres metadata via
    // `PgArtifactRepository`, bytes via `FsBlobStore` under `ISHTAR_DATA_DIR`.
    let projects = Arc::new(PgProjectRepository::new(pool.clone(), bus.clone()));
    let artifacts = Arc::new(ArtifactService::new(
        Arc::new(PgArtifactRepository::new(pool.clone(), bus.clone())),
        Arc::new(FsBlobStore::new(settings.data_dir.clone())),
        projects.clone(),
    ));
    // AUT-04: artifact GC on startup and daily (retention purge +
    // orphan reconciliation); the same pass is available on demand at
    // POST /api/v1/artifacts/gc.
    ishtar_artifacts::spawn_gc_loop(artifacts.clone());

    // MEM-03: the supervised Mem_Gods sidecar behind the MemoryPort.
    // A sidecar that never comes up is not fatal (MEM-01): the adapter
    // is still wired and recall degrades to "memory unavailable" per
    // turn, while chat keeps working. Invalid MEM_GODS_* config is
    // logged and memory simply stays unwired.
    let memory_sidecar = match SidecarConfig::from_env() {
        Ok(config) => {
            let sidecar = Sidecar::start(config.clone()).await;
            match sidecar.status().await {
                ishtar_memory::SidecarStatus::Healthy => {
                    tracing::info!(db_root = %config.db_root.display(), "Mem_Gods sidecar healthy");
                }
                other => {
                    tracing::warn!(
                        status = ?other,
                        "Mem_Gods sidecar unavailable; memory will degrade per turn"
                    );
                }
            }
            let scopes = Arc::new(PgMemoryScopeRepository::new(pool.clone()));
            let router = MemoryRouter::new(config.db_root.clone(), scopes);
            let adapter = Arc::new(MemGodsMemoryAdapter::new(sidecar.clone(), router));
            let memory: Arc<dyn MemoryPort> = adapter.clone();
            // MEM-05: the write port is wired only into the audited
            // admin service below (local-user HTTP routes); the
            // read-only MemoryPort above never exposes writes.
            let writes: Arc<dyn MemoryWritePort> =
                Arc::new(MemGodsMemoryAdmin::new((*adapter).clone()));
            Some((sidecar, adapter, memory, writes))
        }
        Err(error) => {
            tracing::warn!(error = %error, "invalid MEM_GODS_* config; memory unwired");
            None
        }
    };
    let memory_retrievals: Arc<dyn MemoryRetrievalRepository> =
        Arc::new(PgMemoryRetrievalRepository::new(pool.clone()));

    // MEM-06: Postgres gates /ready; the memory adapter is reported
    // alongside it (degraded memory -> overall "degraded", never
    // "unavailable", because chat keeps working without recall).
    // EXT-06: OpenCode health and the artifact store are reported
    // alongside (degraded -> overall "degraded", still 200).
    let readiness: Arc<dyn Readiness> = {
        let opencode_adapter: Arc<dyn Readiness> =
            Arc::new(OpenCodeReadinessAdapter::new(gateway.clone()));
        let artifact_adapter: Arc<dyn Readiness> =
            Arc::new(ArtifactReadinessAdapter::new(artifacts.clone()));
        match &memory_sidecar {
            Some((_, adapter, _, _)) => Arc::new(
                CompositeReadiness::with_memory(
                    Arc::new(PgReadiness::new(pool.clone())),
                    adapter.clone(),
                )
                .with_opencode(opencode_adapter)
                .with_artifact(artifact_adapter),
            ),
            None => Arc::new(
                CompositeReadiness::new(Arc::new(PgReadiness::new(pool.clone())), None)
                    .with_opencode(opencode_adapter)
                    .with_artifact(artifact_adapter),
            ),
        }
    };

    // EXT-01 additionally holds the gateway for proposal generation
    // and dry-run evaluation (stateless text generation only).
    let gateway_for_improvements = gateway.clone();
    let state = AppState::new(
        settings,
        readiness,
        projects.clone(),
        Arc::new(PgSessionRepository::new(pool.clone(), bus.clone())),
        Arc::new(PgMessageRepository::new(pool.clone(), bus.clone())),
        gateway,
        artifacts.clone(),
        events.clone(),
        bus.clone(),
    )
    // GUI-04: dispatched generative actions write audit_logs rows
    // plus the openui.action event in one transaction.
    .with_audit_repository(Arc::new(PgAuditRepository::new(pool.clone(), bus.clone())))
    // EXT-06: database aggregates behind GET /api/v1/metrics.
    .with_metrics_source(Arc::new(PgMetricsRepository::new(pool.clone())));

    // AGT-01: versioned agents over Postgres; skill references resolve
    // through the sidecar-backed resolver. Without a memory port the
    // resolver is explicitly unavailable, so skill-free agent writes
    // still succeed and skill-referencing writes fail 503.
    let skill_resolver: Arc<dyn SkillRepository> = match &memory_sidecar {
        Some((_, _, memory, _)) => Arc::new(MemorySkillResolver::new(memory.clone())),
        None => Arc::new(MemorySkillResolver::unavailable()),
    };
    let agent_service = Arc::new(AgentService::new(
        Arc::new(PgAgentRepository::new(pool.clone(), bus.clone())),
        skill_resolver.clone(),
    ));
    let mut state = state.with_agents(agent_service.clone());
    // AGT-04: persistent tasks + execution/tool-call records.
    let task_service = Arc::new(TaskService::new(
        PgTaskRepository::new(pool.clone(), bus.clone()),
        PgExecutionRepository::new(pool.clone()),
        PgToolCallRepository::new(pool.clone()),
    ));
    state = state.with_tasks(task_service);
    if let Some((_, _, memory, writes)) = &memory_sidecar {
        state = state.with_memory_context(memory.clone(), memory_retrievals);
        // MEM-05: audited writes (corrections + events + audit rows)
        // over the sidecar write port, persisted by the Postgres
        // admin repository on the same pool/bus.
        let admin_repo = Arc::new(PgMemoryAdminRepository::new(pool.clone(), bus.clone()));
        state = state.with_memory_admin(Arc::new(MemoryAdminService::new(
            writes.clone(),
            admin_repo,
        )));
    }

    // AGT-02: register the built-in tools from code and project
    // them into Postgres for UI/assignment. Registration grants no
    // permission (AGT-03/05 gate dispatch); shell.exec ships with
    // the instance enable off.
    let artifact_creator: Arc<dyn ArtifactCreator> = artifacts.clone();
    let project_repo: Arc<dyn ProjectRepository> = projects.clone();
    let tool_memory: Option<Arc<dyn MemoryPort>> = memory_sidecar
        .as_ref()
        .map(|(_, _, memory, _)| memory.clone());
    let tool_memory_writer: Option<Arc<dyn ApprovedMemoryWriter>> =
        state.memory_admin().map(|admin| {
            Arc::new(AuditedMemoryRemember::new((*admin).clone())) as Arc<dyn ApprovedMemoryWriter>
        });
    let tool_deps =
        ToolDeps {
            artifacts: Some(artifact_creator),
            projects: Some(project_repo),
            memory: tool_memory,
            memory_writer: tool_memory_writer,
            skills: Some(skill_resolver.clone()),
            // F2: opt-in self-hosted SearXNG when SEARXNG_BASE_URL is
            // set (SEARXNG_TIMEOUT_MS positive integer, default
            // 10000); absent/invalid stays honestly unavailable.
            web_search: web_search_provider_from_values(
                std::env::var("SEARXNG_BASE_URL").ok().as_deref(),
                std::env::var("SEARXNG_TIMEOUT_MS").ok().as_deref(),
            ),
            web_fetcher: Arc::new(ReqwestWebFetcher::new().map_err(|error| {
                anyhow::anyhow!("failed to create the web fetch client: {error}")
            })?),
            task_status: Arc::new(PgTaskStatusPort::new(pool.clone())),
            data_dir: data_dir.clone(),
            shell_enabled: false,
        };
    let tool_registry =
        Arc::new(build_registry(tool_deps).context("failed to register built-in tools")?);
    let tool_repo: Arc<dyn ToolRepository> = Arc::new(PgToolRepository::new(pool.clone()));
    let synced = sync_registry(&*tool_repo, &tool_registry)
        .await
        .context("failed to project the tool registry into Postgres")?;
    tracing::info!(tools = synced.len(), "registered built-in tools");
    state = state
        .with_tools(tool_registry.clone())
        .with_tool_repository(tool_repo.clone());

    // EXT-01: controlled improvement proposals + dry-run evaluation
    // over the shared agent service, skill resolver, tool
    // repository, and model gateway. Generation/evaluation use
    // stateless text generation only — no tools are invoked.
    let improvements = Arc::new(ImprovementService::new(
        Arc::new(PgImprovementRepository::new(pool.clone())),
        agent_service.clone(),
        skill_resolver.clone(),
        tool_repo.clone(),
        gateway_for_improvements.clone(),
    ));
    state = state.with_improvements(improvements);

    // AGT-03: mount the ISHTAR MCP tool gateway at /mcp. The signer
    // key comes from ISHTAR_MCP_TOKEN_KEY, falling back to the instance
    // auth token; per-call assignment is enforced against Postgres
    // agent_tools, and agent status/skill ids come from the agent row.
    let mcp_signer = ishtar_mcp::TokenSigner::from_env_or(
        std::env::var("ISHTAR_MCP_TOKEN_KEY").ok().as_deref(),
        &state.settings.auth_token,
    )
    .unwrap_or_else(|| {
        ishtar_mcp::TokenSigner::new(state.settings.auth_token.clone().into_bytes())
    });

    // AGT-05: permission engine + exact-payload approvals. Instance
    // policy ceilings come from existing instance configuration
    // (env lists; no invented policy file); agents can narrow, never
    // broaden. `shell.exec` ships disabled. No permission changes,
    // plugin/tool installation, external messages, unrestricted
    // autonomy; no `approve_always`.
    let approvals_repo = Arc::new(PgApprovalRepository::new(pool.clone(), bus.clone()));
    let permissions_repo = Arc::new(PgPermissionRepository::new(pool.clone()));
    let approval_tasks = Arc::new(PgApprovalTaskPort::new(
        pool.clone(),
        PgTaskRepository::new(pool.clone(), bus.clone()),
    ));
    let instance_policy = instance_policy_from_env();
    // EXT-03: external MCP server management. Secret values resolve
    // from ISHTAR_MCP_SECRET_* env vars only (no invented vault);
    // stdio working dirs are restricted to ISHTAR_DATA_DIR/mcp plus
    // any ISHTAR_MCP_PREAPPROVED_DIRS roots. Discovered tools join
    // the gateway catalog but dispatch only after the same
    // assignment + permission + approval + budget gate as built-ins.
    let mcp_preapproved_dirs: Vec<std::path::PathBuf> =
        std::env::var("ISHTAR_MCP_PREAPPROVED_DIRS")
            .unwrap_or_default()
            .split([';', ','])
            .map(str::trim)
            .filter(|dir| !dir.is_empty())
            .map(std::path::PathBuf::from)
            .collect();
    let mcp_server_repo: Arc<dyn McpServerRepository> =
        Arc::new(PgMcpServerRepository::new(pool.clone()));
    // EXT-05: encrypted credentials + connections. The master key
    // comes from ISHTAR_MASTER_KEY* env or the OS keyring
    // (service `ishtar`, user `master-key`); when unavailable the
    // services stay unwired and their routes return 503 — fails
    // closed, never a generated/plaintext fallback. Key material
    // is never logged (only the current version number).
    let (credential_service, connection_service) =
        match ishtar_security::KeyRing::from_env_or_keyring(&ishtar_security::OsKeyringStore) {
            Ok(keys) => {
                tracing::info!(
                    current_key_version = keys.current_version(),
                    "encrypted credential store enabled"
                );
                let credentials = Arc::new(
                    ishtar_security::CredentialService::new(
                        Arc::new(PgCredentialRepository::new(pool.clone()))
                            as Arc<dyn CredentialRepository>,
                        keys,
                    )
                    .with_events(events.clone())
                    .with_audit(Arc::new(PgAuditRepository::new(pool.clone(), bus.clone()))),
                );
                let connections = Arc::new(
                    ishtar_security::ConnectionService::new(
                        Arc::new(PgConnectionRepository::new(pool.clone()))
                            as Arc<dyn ConnectionRepository>,
                        credentials.clone(),
                    )
                    .with_events(events.clone())
                    .with_audit(Arc::new(PgAuditRepository::new(pool.clone(), bus.clone()))),
                );
                (Some(credentials), Some(connections))
            }
            Err(error) => {
                tracing::warn!(
                    code = error.code(),
                    "master key unavailable; connections/credentials routes disabled (fail closed)"
                );
                (None, None)
            }
        };
    if let (Some(credentials), Some(connections)) = (&credential_service, &connection_service) {
        state = state.with_connections(credentials.clone(), connections.clone());
    }
    let mut mcp_manager =
        ishtar_mcp::McpManager::new(mcp_server_repo, tool_repo.clone(), data_dir.clone())
            .with_events(events.clone())
            .with_audit(Arc::new(PgAuditRepository::new(pool.clone(), bus.clone())))
            .with_preapproved_dirs(mcp_preapproved_dirs);
    // EXT-05 → EXT-03: MCP `secret_ref` names resolve against the
    // encrypted credentials table first (decrypted only inside
    // this resolver), falling back to ISHTAR_MCP_SECRET_* env.
    if let Some(credentials) = &credential_service {
        let credentials = credentials.clone();
        mcp_manager = mcp_manager.with_async_secret_resolver(move |reference: String| {
            let credentials = credentials.clone();
            Box::pin(async move {
                credentials
                    .get_decrypted_by_name(&reference)
                    .await
                    .ok()
                    .flatten()
                    .map(|secret| secret.expose().to_owned())
            })
        });
    }
    let mcp_manager = Arc::new(mcp_manager);
    if let Err(error) = mcp_manager.init().await {
        tracing::warn!(error = %error, "failed to load discovered MCP tools; discovery can rebuild them");
    }
    ishtar_mcp::health::spawn_health_loop(mcp_manager.clone());
    // EXT-04: plugin lifecycle + sandboxed WASM tools. Bundle
    // sources are restricted to ISHTAR_DATA_DIR plus any
    // ISHTAR_PLUGIN_INSTALL_ROOTS; components run with an empty
    // linker (no WASI/filesystem/network) under fuel/epoch/memory
    // limits, and dispatch only after the gateway's identical
    // assignment + permission + approval + budget gate.
    let plugin_install_roots: Vec<std::path::PathBuf> =
        std::env::var("ISHTAR_PLUGIN_INSTALL_ROOTS")
            .unwrap_or_default()
            .split([';', ','])
            .map(str::trim)
            .filter(|dir| !dir.is_empty())
            .map(std::path::PathBuf::from)
            .collect();
    let plugin_repo: Arc<dyn PluginRepository> = Arc::new(PgPluginRepository::new(pool.clone()));
    let plugin_manager = Arc::new(
        ishtar_plugins::PluginManager::new(plugin_repo, tool_repo.clone(), data_dir.clone())
            .with_events(events.clone())
            .with_audit(Arc::new(PgAuditRepository::new(pool.clone(), bus.clone())))
            .with_install_roots(plugin_install_roots),
    );
    if let Err(error) = plugin_manager.init().await {
        tracing::warn!(error = %error, "failed to load enabled plugins; re-enable to repair");
    }
    let mcp_gateway = Arc::new(
        ishtar_mcp::McpToolGateway::new(
            tool_registry.clone(),
            Arc::new(PgToolRepository::new(pool.clone())),
            mcp_signer,
        )
        .with_agents(Arc::new(PgAgentRepository::new(pool.clone(), bus.clone())))
        .with_approvals(approvals_repo.clone(), approval_tasks.clone())
        .with_permissions(permissions_repo.clone())
        .with_instance_policy(instance_policy.clone())
        .with_mcp(mcp_manager.clone())
        .with_plugins(plugin_manager.clone()),
    );
    state = state.with_mcp_manager(mcp_manager);
    state = state.with_plugins(plugin_manager);
    state = state.with_approvals(approvals_repo.clone());
    // AUT-03: workflow definitions + runs over Postgres. Executor
    // deps are wired so definition-time tool policy (registered /
    // enabled / assigned / low-risk) is enforced on create/update;
    // execution itself happens in the worker's workflow scheduler,
    // never synchronously in the API.
    let workflows_repo = Arc::new(
        ishtar_scheduler::PgWorkflowRepository::new(pool.clone(), bus.clone()).with_executor_deps(
            tool_registry.clone(),
            tool_repo.clone(),
            approvals_repo.clone(),
            permissions_repo.clone(),
            instance_policy.clone(),
        ),
    );
    state = state.with_workflows(workflows_repo.clone());
    // AUT-05: schedules + manual runs over Postgres (the worker's
    // scheduler loop fires due occurrences; run-now only creates the
    // task/run and never moves `next_run_at`).
    let schedules_repo = Arc::new(ishtar_scheduler::PgScheduleRepository::new(
        pool.clone(),
        bus.clone(),
    ));
    state = state.with_schedules(schedules_repo.clone());
    // EXT-02: generic configuration versions. Rollback for
    // workflow/schedule runs inside those repositories' transactions
    // (definition/cron validation lives there); project/settings
    // rollback and the settings store run in the config repository;
    // agent history is read from `agent_versions` (never duplicated).
    let agent_repo_for_config: Arc<dyn AgentRepository> =
        Arc::new(PgAgentRepository::new(pool.clone(), bus.clone()));
    let config_versions = ConfigVersionService::new(Arc::new(
        PgConfigVersionRepository::new(pool.clone(), bus.clone())
            .with_agents(agent_repo_for_config),
    ))
    .with_workflow_restore(workflows_repo)
    .with_schedule_restore(schedules_repo);
    state = state.with_config_versions(Arc::new(config_versions));
    state = state.with_mcp_gateway(mcp_gateway.clone());
    tracing::info!(
        "{}",
        ishtar_mcp::OpenCodeMcpRegistration::from_env().instructions()
    );

    // F1 api-restart recovery, before serving and before the expiry
    // sweep / bus consumer below start: `WAITING_APPROVAL` tasks
    // whose waiter died with the previous API process get their
    // pending approvals force-expired (claimed, so no sweep resume
    // or dead-waiter `reply_permission`) and are failed
    // `approval_expired` for retry instead of staying decidable
    // against a dead waiter. Single-process assumption, like the
    // worker's `worker_restarted` recovery.
    let recovered_waiting =
        ishtar_api::routes::approvals::recover_waiting_approvals_on_restart(&state, 50).await;
    if recovered_waiting > 0 {
        tracing::warn!(
            recovered = recovered_waiting,
            "restart recovery expired waiting approvals and failed tasks"
        );
    }

    // AGT-05 expired finalization, exactly once per approval:
    // `pending → expired` (one `approval.expired` + `expired`
    // audit under the row lock) is finalized through the atomic
    // `request_metadata.expired_finalized` claim shared by (a) this
    // periodic reconciliation sweep — `expire_due` plus
    // expired-but-unclaimed rows, covering expiries preempted by
    // `repo.get`/`list`/`decide` — and (b) the `approval.expired`
    // bus consumer below. Only the claim winner resumes the task
    // (`WAITING_APPROVAL → RUNNING`), answers a native permission
    // `reject`, and wakes the MCP waiter; no `WAITING_APPROVAL` is
    // left forever. Cancelled tasks are covered by the task-cancel
    // hook + MCP cancellation observation.
    {
        let sweep_state = state.clone();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(std::time::Duration::from_secs(30));
            loop {
                ticker.tick().await;
                ishtar_api::routes::approvals::sweep_expired_approvals(&sweep_state, 50).await;
            }
        });
    }
    {
        let consumer_state = state.clone();
        tokio::spawn(async move {
            let mut receiver = consumer_state.bus().subscribe();
            loop {
                match receiver.recv().await {
                    Ok(envelope) if envelope.r#type == "approval.expired" => {
                        // Aggregate id is the approval id (repo
                        // appends `approval.expired` under it).
                        let approval_id = envelope.aggregate.id;
                        let Some(repo) = consumer_state.approvals() else {
                            continue;
                        };
                        if let Ok(Some(approval)) = repo.get(approval_id).await {
                            ishtar_api::routes::approvals::finalize_expired_approval(
                                &consumer_state,
                                &approval,
                            )
                            .await;
                        }
                    }
                    Ok(_) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                        tracing::warn!(
                            skipped,
                            "approval expiry consumer lagged; reconciliation sweep will finalize"
                        );
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        });
    }

    let listener = tokio::net::TcpListener::bind(bind_addr)
        .await
        .with_context(|| format!("failed to bind {bind_addr}"))?;
    tracing::info!(bind_addr = %bind_addr, "ishtar-server listening");

    axum::serve(listener, router(state))
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await?;

    // Graceful sidecar shutdown (MEM-01): `shutdown` RPC, then kill.
    if let Some((sidecar, _, _, _)) = &memory_sidecar {
        sidecar.shutdown().await;
    }
    Ok(())
}

/// Instance policy ceilings from existing instance configuration
/// (environment lists; **no invented policy file**): `ISHTAR_DENIED_
/// TOOLS`, `ISHTAR_APPROVAL_REQUIRED`, `ISHTAR_DENIED`, `ISHTAR_
/// ALLOW`, `ISHTAR_EXTERNAL_MESSAGE_GRANTS`, `ISHTAR_SHELL_ENABLED`.
/// Comma/space separated. `shell.exec` ships disabled; agents can
/// narrow, never broaden.
pub fn instance_policy_from_env() -> InstancePolicy {
    fn list(name: &str) -> Vec<String> {
        std::env::var(name)
            .ok()
            .map(|raw| {
                raw.split([',', ' '])
                    .map(str::trim)
                    .filter(|item| !item.is_empty())
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default()
    }
    let bool_env = |name: &str| {
        std::env::var(name)
            .ok()
            .is_some_and(|v| v.trim().eq_ignore_ascii_case("true") || v.trim() == "1")
    };
    InstancePolicy {
        shell_enabled: bool_env("ISHTAR_SHELL_ENABLED"),
        denied_tools: list("ISHTAR_DENIED_TOOLS"),
        approval_required: list("ISHTAR_APPROVAL_REQUIRED"),
        denied: list("ISHTAR_DENIED"),
        allow: list("ISHTAR_ALLOW"),
        external_message_grants: list("ISHTAR_EXTERNAL_MESSAGE_GRANTS"),
    }
}
