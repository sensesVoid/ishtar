//! Model discovery endpoints (COR-04): providers and models from the
//! OpenCode gateway behind the [`ModelGateway`] port.
//!
//! The API stays adapter-free: it only ever calls the injected gateway
//! port, so tests substitute a fake gateway and the composition root
//! wires the pinned OpenCode adapter.

use axum::Json;
use axum::extract::State;
use axum::response::{IntoResponse, Response};
use ishtar_core::ports::GatewayError;
use serde_json::json;

use crate::error::ApiError;
use crate::state::AppState;

/// `GET /api/v1/providers` — every provider the gateway knows about.
pub async fn list_providers(State(state): State<AppState>) -> Result<Response, ApiError> {
    let items = state
        .gateway()
        .list_providers()
        .await
        .map_err(map_gateway_error)?;
    Ok(Json(json!({ "items": items })).into_response())
}

/// `GET /api/v1/models` — every model plus the provider list, so the
/// model picker can group models by provider from one request.
pub async fn list_models(State(state): State<AppState>) -> Result<Response, ApiError> {
    let gateway = state.gateway();
    let providers = gateway.list_providers().await.map_err(map_gateway_error)?;
    let items = gateway.list_models().await.map_err(map_gateway_error)?;
    Ok(Json(json!({ "items": items, "providers": providers })).into_response())
}

/// Gateway failures map onto the stable COR-07 codes (a generic upstream
/// 5xx stays a 502 `bad_gateway`); messages never carry credentials.
fn map_gateway_error(error: GatewayError) -> ApiError {
    ApiError::from_gateway_error(error)
}
