//! System surface (EXT-06): Prometheus metrics and audit-chain
//! verification. Liveness/readiness stay in `health.rs` at their
//! existing `/api/v1/health` + `/api/v1/ready` paths — there is no
//! separate `/system/*` namespace.

use std::sync::Arc;

use axum::Json;
use axum::extract::State;
use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use ishtar_core::ports::AuditRepository;
use ishtar_core::services::audit_chain::scrub_sensitive_text;

use crate::error::ApiError;
use crate::metrics;
use crate::state::AppState;

/// `GET /api/v1/metrics` — Prometheus text exposition.
///
/// Bearer-authenticated like every other `/api/v1` route. Always
/// serves the in-process HTTP/memory/OpenCode series; database
/// series come from the wired [`MetricsSource`] and are omitted
/// (with a scrubbed warning) when unwired or failing, never faked.
pub async fn metrics(State(state): State<AppState>) -> Response {
    let mut out = state.http_metrics().render_http();
    metrics::render_memory_metrics(&mut out, &state.memory_metrics().snapshot());
    if let Some(snap) = state.gateway().opencode_metrics() {
        metrics::render_opencode_metrics(&mut out, &snap);
    }
    if let Some(source) = state.metrics_source() {
        match source.snapshot().await {
            Ok(db) => metrics::render_db_metrics(&mut out, &db),
            Err(error) => {
                tracing::warn!(
                    error = %scrub_sensitive_text(&error),
                    "database metrics snapshot unavailable; serving in-process series only"
                );
            }
        }
    }
    let mut response = (StatusCode::OK, out).into_response();
    if let Ok(value) = HeaderValue::from_str("text/plain; version=0.0.4; charset=utf-8") {
        response.headers_mut().insert("content-type", value);
    }
    response
}

/// `GET /api/v1/audit/verify` — recompute the audit hash chain and
/// report the first mismatch (hashes + row id only, never payloads).
/// 503 when no audit repository is wired or verification cannot run.
pub async fn audit_verify(State(state): State<AppState>) -> Result<Response, ApiError> {
    let audit: Arc<dyn AuditRepository> = state
        .audit()
        .ok_or_else(|| ApiError::Unavailable("audit repository is not configured".to_owned()))?;
    match audit.verify().await {
        Ok(report) => Ok(Json(report).into_response()),
        Err(error) => {
            tracing::warn!(
                error = %scrub_sensitive_text(&error.to_string()),
                "audit verification failed"
            );
            Err(ApiError::Unavailable(
                "audit verification unavailable".to_owned(),
            ))
        }
    }
}
