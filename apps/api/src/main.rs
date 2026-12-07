//! ISHTAR API composition root and HTTP binary.

use std::sync::Arc;

use anyhow::Context;
use ishtar_api::{AppState, StaticReadiness, init_tracing, router};
use ishtar_core::config::Settings;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    dotenvy::dotenv().ok();

    let settings = Settings::from_env()?;
    init_tracing(&settings);

    let bind_addr = settings.bind_addr;
    let state = AppState::new(settings, Arc::new(StaticReadiness));

    let listener = tokio::net::TcpListener::bind(bind_addr)
        .await
        .with_context(|| format!("failed to bind {bind_addr}"))?;
    tracing::info!(bind_addr = %bind_addr, "ishtar-server listening");

    axum::serve(listener, router(state)).await?;
    Ok(())
}
