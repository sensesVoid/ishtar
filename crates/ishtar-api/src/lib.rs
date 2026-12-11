//! ISHTAR Axum router, handlers, auth extractor, error mapping, and SSE.

pub mod error;
pub mod metrics;
pub mod routes;
pub mod state;

pub use error::{ApiError, request_id_middleware};
pub use state::{
    AppState, ArtifactReadinessAdapter, CompositeReadiness, MemoryReadiness, OpenCodeReadiness,
    OpenCodeReadinessAdapter, Readiness, StaticReadiness, WorkerReadiness,
};

use axum::Router;
use axum::middleware;
use axum::response::IntoResponse;
use axum::routing::{get, post};
use ishtar_core::config::{Environment, Settings};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::prelude::*;

use crate::routes::{
    agents, approvals, artifacts, config_versions, connections, events, generative, health,
    improvements, mcp, memories, messages, models, plugins, projects, schedules, sessions, system,
    tasks, tools, workflows,
};

/// Build the API router.
///
/// Every `/api/v1` route requires a bearer token except `/api/v1/health` and
/// `/api/v1/ready`; the exemption lives in the auth middleware itself.
pub fn router(state: AppState) -> Router {
    // AGT-03: the ISHTAR MCP gateway at /mcp merges in after the API
    // routes take state (below): its bearer check lives inside
    // ishtar-mcp and per-execution tokens gate each call, so the API
    // auth middleware neither wraps nor double-checks it.
    let mcp_gateway = state.mcp_gateway();
    let mcp_bearer = state.settings.auth_token.clone();
    let api_router = Router::new()
        .route("/api/v1/health", get(health::health))
        .route("/api/v1/ready", get(health::ready))
        // EXT-06: Prometheus metrics + audit-chain verification
        // (bearer-authenticated like every other /api/v1 route).
        .route("/api/v1/metrics", get(system::metrics))
        .route("/api/v1/audit/verify", get(system::audit_verify))
        .route("/api/v1/events", get(events::stream))
        .route("/api/v1/providers", get(models::list_providers))
        .route("/api/v1/models", get(models::list_models))
        .route(
            "/api/v1/projects",
            get(projects::list).post(projects::create),
        )
        .route(
            "/api/v1/projects/{id}",
            get(projects::get)
                .patch(projects::update)
                .delete(projects::archive),
        )
        .route(
            "/api/v1/sessions",
            get(sessions::list).post(sessions::create),
        )
        .route(
            "/api/v1/sessions/{id}",
            get(sessions::get)
                .patch(sessions::update)
                .delete(sessions::delete),
        )
        .route(
            "/api/v1/projects/{id}/sessions",
            get(sessions::list_for_project),
        )
        .route(
            "/api/v1/projects/{id}/artifacts",
            get(artifacts::list_for_project),
        )
        .route(
            "/api/v1/artifacts",
            get(artifacts::list).post(artifacts::upload),
        )
        // AUT-04: search + GC (static segments win over {id}).
        .route("/api/v1/artifacts/search", get(artifacts::search))
        .route("/api/v1/artifacts/gc", post(artifacts::gc_run))
        .route("/api/v1/artifacts/gc/report", get(artifacts::gc_report))
        .route(
            "/api/v1/artifacts/{id}",
            get(artifacts::get)
                .patch(artifacts::update_metadata)
                .delete(artifacts::delete),
        )
        .route("/api/v1/artifacts/{id}/restore", post(artifacts::restore))
        .route("/api/v1/artifacts/{id}/tags", post(artifacts::add_tag))
        .route(
            "/api/v1/artifacts/{id}/tags/{tag}",
            axum::routing::delete(artifacts::remove_tag),
        )
        .route(
            "/api/v1/artifacts/{id}/links",
            get(artifacts::links).post(artifacts::create_link),
        )
        .route(
            "/api/v1/artifacts/{id}/versions",
            get(artifacts::versions).post(artifacts::add_version),
        )
        .route(
            "/api/v1/artifacts/{id}/versions/{version}/download",
            get(artifacts::download_version),
        )
        .route(
            "/api/v1/artifacts/{id}/versions/{version}/preview",
            get(artifacts::preview_version),
        )
        .route(
            "/api/v1/artifacts/{id}/versions/{version}/restore",
            post(artifacts::restore_version),
        )
        .route(
            "/api/v1/artifacts/{id}/versions/{version}/preview-data",
            get(artifacts::preview_data_version),
        )
        .route(
            "/api/v1/artifacts/{id}/preview-data",
            get(artifacts::preview_data),
        )
        .route("/api/v1/artifacts/{id}/download", get(artifacts::download))
        .route("/api/v1/artifacts/{id}/preview", get(artifacts::preview))
        .route(
            "/api/v1/sessions/{id}/messages",
            get(messages::list).post(messages::prompt),
        )
        .route(
            "/api/v1/sessions/{id}/messages/{message_id}",
            get(messages::get).delete(messages::delete_message),
        )
        .route(
            "/api/v1/messages/{id}/parts/{part_id}",
            axum::routing::patch(messages::update_openui_part),
        )
        .route(
            "/api/v1/generative/actions",
            post(generative::execute_action),
        )
        .route("/api/v1/sessions/{id}/interrupt", post(messages::interrupt))
        .route("/api/v1/sessions/{id}/retry", post(messages::retry))
        .route("/api/v1/memories", get(memories::list))
        .route("/api/v1/memories/search", post(memories::search))
        .route("/api/v1/memories/remember", post(memories::remember))
        .route("/api/v1/memories/correct", post(memories::correct))
        .route(
            "/api/v1/memories/retrievals",
            get(memories::list_retrievals),
        )
        .route("/api/v1/memories/{id}", get(memories::get))
        .route("/api/v1/memories/{id}/archive", post(memories::archive))
        .route("/api/v1/memories/{id}/reverse", post(memories::reverse))
        .route("/api/v1/agents", get(agents::list).post(agents::create))
        .route("/api/v1/agents/{id}", get(agents::get).put(agents::update))
        .route("/api/v1/agents/{id}/status", post(agents::set_status))
        .route("/api/v1/agents/{id}/versions", get(agents::versions))
        // EXT-01: controlled improvement proposals + evaluation.
        .route(
            "/api/v1/agents/{id}/improvements",
            get(improvements::list_for_agent).post(improvements::create),
        )
        .route(
            "/api/v1/agents/{id}/improvements/rollback",
            post(improvements::rollback),
        )
        .route("/api/v1/improvements/{id}", get(improvements::get))
        .route(
            "/api/v1/improvements/{id}/evaluate",
            post(improvements::evaluate),
        )
        .route(
            "/api/v1/improvements/{id}/decision",
            post(improvements::decision),
        )
        .route(
            "/api/v1/improvements/{id}/publish",
            post(improvements::publish),
        )
        .route(
            "/api/v1/eval-cases",
            get(improvements::list_eval_cases).post(improvements::create_eval_case),
        )
        // AGT-07: tool registry projection + per-agent assignments.
        .route("/api/v1/tools", get(tools::list_tools))
        .route(
            "/api/v1/agents/{id}/tools",
            get(tools::list_agent_tools).put(tools::replace_agent_tools),
        )
        // AGT-05: permission engine + exact-payload approvals.
        .route("/api/v1/approvals", get(approvals::list))
        .route("/api/v1/approvals/{id}", get(approvals::get))
        .route("/api/v1/approvals/{id}/decision", post(approvals::decision))
        .route("/api/v1/skills", get(memories::list_skills))
        .route("/api/v1/skills/{id}", get(memories::get_skill))
        // AGT-04: persistent tasks + executions.
        .route("/api/v1/tasks", get(tasks::list).post(tasks::create))
        .route("/api/v1/tasks/{id}", get(tasks::get))
        .route("/api/v1/tasks/{id}/cancel", post(tasks::cancel))
        .route("/api/v1/tasks/{id}/retry", post(tasks::retry))
        .route("/api/v1/tasks/{id}/events", get(tasks::events))
        .route("/api/v1/tasks/{id}/executions", get(tasks::executions))
        // AUT-03: workflows + runs. Run creation only persists the
        // run (202); the worker scheduler executes it.
        .route(
            "/api/v1/workflows",
            get(workflows::list).post(workflows::create),
        )
        .route(
            "/api/v1/workflows/{id}",
            get(workflows::get).put(workflows::update),
        )
        .route("/api/v1/workflows/{id}/run", post(workflows::run))
        .route("/api/v1/workflows/{id}/runs", get(workflows::list_runs))
        .route(
            "/api/v1/workflows/{id}/runs/{run_id}",
            get(workflows::get_workflow_run_nested),
        )
        // AUT-05: schedules + runs + execution history. Run-now
        // creates the task/run only; `next_run_at` is unchanged.
        .route(
            "/api/v1/schedules",
            get(schedules::list).post(schedules::create),
        )
        .route(
            "/api/v1/schedules/{id}",
            get(schedules::get)
                .put(schedules::update)
                .delete(schedules::delete),
        )
        .route("/api/v1/schedules/{id}/run", post(schedules::run_now))
        .route("/api/v1/schedules/{id}/runs", get(schedules::list_runs))
        .route(
            "/api/v1/schedules/{id}/runs/{run_id}",
            get(schedules::get_run),
        )
        // EXT-02: generic configuration versions (one read model over
        // workflow/schedule/project/settings/agent snapshots).
        .route(
            "/api/v1/config/settings/settings",
            get(config_versions::get_settings).put(config_versions::put_settings),
        )
        .route(
            "/api/v1/config/{entity_type}/{entity_id}/versions",
            get(config_versions::list_versions),
        )
        .route(
            "/api/v1/config/{entity_type}/{entity_id}/versions/{version}",
            get(config_versions::get_version),
        )
        .route(
            "/api/v1/config/{entity_type}/{entity_id}/versions/{version}/diff",
            get(config_versions::diff_against),
        )
        .route(
            "/api/v1/config/{entity_type}/{entity_id}/diff",
            get(config_versions::diff),
        )
        .route(
            "/api/v1/config/{entity_type}/{entity_id}/rollback",
            post(config_versions::rollback),
        )
        // EXT-03: external MCP server management (secret-scrubbed
        // views; assignment only via the ToolRepository port).
        .route(
            "/api/v1/mcp/servers",
            get(mcp::list_servers).post(mcp::create_server),
        )
        .route("/api/v1/mcp/servers/test", post(mcp::test_config))
        .route("/api/v1/mcp/test", post(mcp::test_config))
        .route(
            "/api/v1/mcp/servers/{id}",
            get(mcp::get_server)
                .put(mcp::update_server)
                .patch(mcp::patch_server)
                .delete(mcp::delete_server),
        )
        .route("/api/v1/mcp/servers/{id}/test", post(mcp::test_server))
        .route(
            "/api/v1/mcp/servers/{id}/connect",
            post(mcp::connect_server),
        )
        .route(
            "/api/v1/mcp/servers/{id}/disconnect",
            post(mcp::disconnect_server),
        )
        .route("/api/v1/mcp/servers/{id}/enable", post(mcp::enable_server))
        .route(
            "/api/v1/mcp/servers/{id}/disable",
            post(mcp::disable_server),
        )
        .route(
            "/api/v1/mcp/servers/{id}/discover",
            post(mcp::discover_server),
        )
        .route(
            "/api/v1/mcp/servers/{id}/capabilities",
            get(mcp::get_capabilities),
        )
        .route("/api/v1/mcp/servers/{id}/assign", post(mcp::assign_tool))
        // EXT-04: plugin lifecycle + capabilities (allowlisted
        // views; assignment only via the ToolRepository port).
        .route("/api/v1/plugins", get(plugins::list_plugins))
        .route("/api/v1/plugins/discover", post(plugins::discover_plugin))
        .route("/api/v1/plugins/install", post(plugins::install_plugin))
        .route("/api/v1/plugins/{id}", get(plugins::get_plugin))
        .route(
            "/api/v1/plugins/{id}/capabilities",
            get(plugins::get_capabilities),
        )
        .route("/api/v1/plugins/{id}/versions", get(plugins::list_versions))
        .route(
            "/api/v1/plugins/{id}/configure",
            post(plugins::configure_plugin),
        )
        .route("/api/v1/plugins/{id}/enable", post(plugins::enable_plugin))
        .route(
            "/api/v1/plugins/{id}/disable",
            post(plugins::disable_plugin),
        )
        .route(
            "/api/v1/plugins/{id}/uninstall",
            post(plugins::uninstall_plugin),
        )
        // EXT-05: encrypted credentials + connections (public views
        // expose `secret_configured` only; key rotation reads the
        // next key from env, never a request body).
        .route(
            "/api/v1/connections",
            get(connections::list_connections).post(connections::create_connection),
        )
        .route(
            "/api/v1/connections/{id}",
            get(connections::get_connection)
                .put(connections::update_connection)
                .patch(connections::update_connection)
                .delete(connections::delete_connection),
        )
        .route(
            "/api/v1/connections/{id}/test",
            post(connections::test_connection),
        )
        .route(
            "/api/v1/credentials",
            get(connections::list_credentials).post(connections::create_credential),
        )
        .route(
            "/api/v1/credentials/rotate-key",
            post(connections::rotate_key),
        )
        .route(
            "/api/v1/credentials/retire-key-version",
            post(connections::retire_key_version),
        )
        .route(
            "/api/v1/credentials/{id}",
            axum::routing::delete(connections::delete_credential),
        )
        .route(
            "/api/v1/credentials/{id}/rotate-secret",
            post(connections::rotate_secret),
        )
        .route("/api/v1/history", get(tasks::history))
        .route("/api/v1/workflow-runs/{id}", get(workflows::get_run))
        .route(
            "/api/v1/workflow-runs/{id}/cancel",
            post(workflows::cancel_run),
        )
        .route(
            "/api/v1/workflow-runs/{id}/retry",
            post(workflows::retry_run),
        )
        .route("/api/v1/executions/{id}", get(tasks::execution))
        .route("/api/v1/executions/{id}/tool-calls", get(tasks::tool_calls))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            auth_middleware,
        ))
        .layer(middleware::from_fn(request_id_middleware))
        // EXT-06: outermost so auth rejections are counted too.
        .layer(middleware::from_fn_with_state(
            state.clone(),
            metrics::metrics_middleware,
        ))
        .with_state(state);
    match mcp_gateway {
        Some(gateway) => api_router.merge(ishtar_mcp::mcp_router(gateway, mcp_bearer)),
        None => api_router,
    }
}

/// Bearer-token check with a constant-time comparison.
///
/// `EventSource` cannot send an `Authorization` header, so the SSE route also
/// accepts the token as a `?token=` query parameter. The token is never logged.
async fn auth_middleware(
    axum::extract::State(state): axum::extract::State<AppState>,
    request: axum::extract::Request,
    next: middleware::Next,
) -> axum::response::Response {
    let path = request.uri().path();
    if path == "/api/v1/health" || path == "/api/v1/ready" {
        return next.run(request).await;
    }
    // AGT-03: /mcp carries its own bearer check inside ishtar-mcp
    // (plus per-execution _execution_token on every tool call).
    if path == "/mcp" || path.starts_with("/mcp/") {
        return next.run(request).await;
    }

    let expected = format!("Bearer {}", state.settings.auth_token);
    let provided = request
        .headers()
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();

    let header_ok = constant_time_eq(provided.as_bytes(), expected.as_bytes());

    // Query-token fallback, restricted to the SSE route only.
    let query_ok = path == "/api/v1/events"
        && request
            .uri()
            .query()
            .and_then(query_token)
            .is_some_and(|token| {
                constant_time_eq(token.as_bytes(), state.settings.auth_token.as_bytes())
            });

    if header_ok || query_ok {
        next.run(request).await
    } else {
        ApiError::Unauthorized.into_response()
    }
}

/// Extract the `token` query parameter, if any.
fn query_token(query: &str) -> Option<String> {
    query.split('&').find_map(|pair| {
        let (key, value) = pair.split_once('=')?;
        (key == "token").then(|| value.to_owned())
    })
}

/// Length-independent comparison for the bearer token.
fn constant_time_eq(provided: &[u8], expected: &[u8]) -> bool {
    if provided.len() != expected.len() {
        return false;
    }
    let mut diff = 0u8;
    for (a, b) in provided.iter().zip(expected) {
        diff |= a ^ b;
    }
    diff == 0
}

/// EXT-06 log scrubbing: every formatted chunk passes through
/// [`scrub_sensitive_text`](ishtar_core::services::audit_chain::scrub_sensitive_text)
/// before reaching stdout, so sentinel secrets (bearer tokens,
/// `api_key=…`, passwords, execution tokens, …) can never reach logs
/// even when a call site logs an error string that echoes one.
pub struct RedactingMakeWriter;

pub struct RedactingWriter<W: std::io::Write> {
    inner: W,
}

impl<W: std::io::Write> std::io::Write for RedactingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let text = String::from_utf8_lossy(buf);
        let scrubbed = ishtar_core::services::audit_chain::scrub_sensitive_text(&text);
        self.inner.write_all(scrubbed.as_bytes())?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

impl<'a> tracing_subscriber::fmt::writer::MakeWriter<'a> for RedactingMakeWriter {
    type Writer = RedactingWriter<std::io::Stdout>;

    fn make_writer(&'a self) -> Self::Writer {
        RedactingWriter {
            inner: std::io::stdout(),
        }
    }
}

/// Install the tracing subscriber: JSON in `prod`, pretty elsewhere.
/// `RUST_LOG` overrides the default filter. Output is secret-scrubbed
/// (see [`RedactingMakeWriter`]).
pub fn init_tracing(settings: &Settings) {
    let filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info,ishtar=debug"));

    let result = if settings.env == Environment::Prod {
        tracing_subscriber::registry()
            .with(filter)
            .with(
                tracing_subscriber::fmt::layer()
                    .json()
                    .with_writer(RedactingMakeWriter),
            )
            .try_init()
    } else {
        tracing_subscriber::registry()
            .with(filter)
            .with(
                tracing_subscriber::fmt::layer()
                    .pretty()
                    .with_writer(RedactingMakeWriter),
            )
            .try_init()
    };

    if let Err(error) = result {
        eprintln!("tracing subscriber already installed: {error}");
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;

    use super::RedactingWriter;

    #[test]
    fn redacting_writer_scrubs_sentinel_secrets() {
        let mut writer = RedactingWriter { inner: Vec::new() };
        writer
            .write_all(
                b"failed Authorization: Bearer SENTINEL-BEARER api_key=SENTINEL-KEY \
                  _execution_token=SENTINEL-TOK password=SENTINEL-PW ok",
            )
            .unwrap();
        let out = String::from_utf8(writer.inner).unwrap();
        for sentinel in [
            "SENTINEL-BEARER",
            "SENTINEL-KEY",
            "SENTINEL-TOK",
            "SENTINEL-PW",
        ] {
            assert!(
                !out.contains(sentinel),
                "{sentinel} leaked into log output: {out}"
            );
        }
        assert!(out.contains("[redacted]"), "{out}");
        assert!(out.contains("ok"), "{out}");
    }
}
