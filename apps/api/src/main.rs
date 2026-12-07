//! ISHTAR API composition root and HTTP binary.

use std::sync::Arc;

use anyhow::Context;
use ishtar_api::{AppState, init_tracing, router};
use ishtar_artifacts::{ArtifactService, FsBlobStore};
use ishtar_core::config::{Environment, Settings};
use ishtar_core::ports::ModelGateway;
use ishtar_database::{
    PgArtifactRepository, PgAuditRepository, PgMessageRepository, PgProjectRepository, PgReadiness,
    PgSessionRepository, migrate,
};
use ishtar_events::{EventBus, PgEventStore};
use ishtar_models::{OpenCodeGateway, OpenCodeGatewayConfig};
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

    let state = AppState::new(
        settings,
        Arc::new(PgReadiness::new(pool.clone())),
        projects,
        Arc::new(PgSessionRepository::new(pool.clone(), bus.clone())),
        Arc::new(PgMessageRepository::new(pool.clone(), bus.clone())),
        gateway,
        artifacts,
        events,
        bus.clone(),
    )
    // GUI-04: dispatched generative actions write audit_logs rows
    // plus the openui.action event in one transaction.
    .with_audit_repository(Arc::new(PgAuditRepository::new(pool.clone(), bus)));

    let listener = tokio::net::TcpListener::bind(bind_addr)
        .await
        .with_context(|| format!("failed to bind {bind_addr}"))?;
    tracing::info!(bind_addr = %bind_addr, "ishtar-server listening");

    axum::serve(listener, router(state)).await?;
    Ok(())
}
