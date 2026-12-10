//! Pinned OpenCode HTTP adapter implementing [`ModelGateway`].
//!
//! One background task streams `GET /api/event` (SSE), normalizes frames
//! into [`GatewayEvent`]s, and publishes them on a broadcast channel.
//! Reconnect uses exponential backoff (250 ms → 30 s); gaps are healed by
//! ISHTAR's own event log and the `messages` projection, not by replay.
//!
//! Auth note: the plan assumed a bearer token, but OpenCode 2.4.3's server
//! password is HTTP Basic (`opencode:<password>`) — verified live. So
//! `OPENCODE_AUTH_TOKEN` is sent as Basic credentials: verbatim
//! `user:password` when it contains a colon, otherwise the password for
//! user `opencode`.
//!
//! Prompts: OpenCode requires the prompt `id` to start with `msg_`, so the
//! port's UUID idempotency key is sent as `msg_<simple-uuid>`.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use ishtar_core::{
    CreateGatewaySession, GatewayError, GatewayEvent, GatewayHealth, GatewayMessage, GatewayPrompt,
    GatewaySession, GenerateTextRequest, InstructionEntry, ModelGateway, ModelSummary,
    PromptReceipt, ProviderSummary,
};
use reqwest::Method;
use serde_json::{Value, json};
use tokio::sync::broadcast;

use crate::dto;
use crate::error::{map_status_error, map_status_error_with_retry_after, map_transport_error};
use crate::events::{EVENT_TYPES, normalize, parse_frame};
use crate::metrics::OpenCodeMetrics;

const DEFAULT_BASE_URL: &str = "http://127.0.0.1:4096";
const DEFAULT_TIMEOUT_MS: u64 = 30_000;
const EVENT_CHANNEL_CAPACITY: usize = 1024;
const BACKOFF_MIN: Duration = Duration::from_millis(250);
const BACKOFF_MAX: Duration = Duration::from_secs(30);
const EVENT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Configuration for [`OpenCodeGateway`].
#[derive(Clone, Debug)]
pub struct OpenCodeGatewayConfig {
    /// OpenCode server origin, e.g. `http://127.0.0.1:4096`.
    pub base_url: String,
    /// Optional server password (see the module auth note). Never logged.
    pub auth_token: Option<String>,
    /// Per-request timeout for ordinary calls (not the event stream).
    pub timeout: Duration,
}

impl Default for OpenCodeGatewayConfig {
    fn default() -> Self {
        Self {
            base_url: DEFAULT_BASE_URL.to_owned(),
            auth_token: None,
            timeout: Duration::from_millis(DEFAULT_TIMEOUT_MS),
        }
    }
}

impl OpenCodeGatewayConfig {
    /// Read `OPENCODE_BASE_URL`, `OPENCODE_AUTH_TOKEN`, and
    /// `OPENCODE_TIMEOUT_MS` from the process environment, falling back to
    /// the defaults above for missing or unparseable values.
    pub fn from_env() -> Self {
        let vars = std::env::vars_os()
            .filter_map(|(key, value)| Some((key.into_string().ok()?, value.into_string().ok()?)));
        Self::from_iter(vars)
    }

    /// Build from explicit key/value pairs (same parsing as [`Self::from_env`]).
    // Not a `FromIterator` impl because parsing is infallible-but-defaulting
    // config assembly, mirroring `ishtar_core::config::Settings::from_iter`.
    #[allow(clippy::should_implement_trait)]
    pub fn from_iter<I: IntoIterator<Item = (String, String)>>(iter: I) -> Self {
        let vars: HashMap<String, String> = iter.into_iter().collect();
        let base_url = vars
            .get("OPENCODE_BASE_URL")
            .map(|v| v.trim().trim_end_matches('/').to_owned())
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| DEFAULT_BASE_URL.to_owned());
        let auth_token = vars
            .get("OPENCODE_AUTH_TOKEN")
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty());
        let timeout = vars
            .get("OPENCODE_TIMEOUT_MS")
            .and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|ms| *ms > 0)
            .map_or_else(
                || Duration::from_millis(DEFAULT_TIMEOUT_MS),
                Duration::from_millis,
            );
        Self {
            base_url,
            auth_token,
            timeout,
        }
    }
}

/// The pinned OpenCode gateway. Construct with [`OpenCodeGateway::new`].
#[derive(Debug)]
pub struct OpenCodeGateway {
    base_url: String,
    auth_token: Option<String>,
    client: reqwest::Client,
    event_client: reqwest::Client,
    sender: broadcast::Sender<GatewayEvent>,
    /// EXT-06: request counters fed by `GET /api/v1/metrics`.
    metrics: Arc<OpenCodeMetrics>,
}

impl OpenCodeGateway {
    /// Create a gateway and spawn the background event-stream task.
    pub fn new(config: OpenCodeGatewayConfig) -> Result<Self, GatewayError> {
        Self::with_event_stream(config, true)
    }

    /// Create a gateway, optionally spawning the event-stream task.
    /// Tests that never subscribe pass `false` to stay quiet.
    pub fn with_event_stream(
        config: OpenCodeGatewayConfig,
        spawn_events: bool,
    ) -> Result<Self, GatewayError> {
        let client = reqwest::Client::builder()
            .timeout(config.timeout)
            .build()
            .map_err(|e| GatewayError::Unavailable(format!("cannot build HTTP client: {e}")))?;
        // The event client has no total timeout (a stream outlives it);
        // only the connect is bounded.
        let event_client = reqwest::Client::builder()
            .connect_timeout(EVENT_CONNECT_TIMEOUT)
            .build()
            .map_err(|e| GatewayError::Unavailable(format!("cannot build HTTP client: {e}")))?;
        let (sender, _) = broadcast::channel(EVENT_CHANNEL_CAPACITY);
        let gateway = Self {
            base_url: config.base_url.trim_end_matches('/').to_owned(),
            auth_token: config.auth_token,
            client,
            event_client,
            sender,
            metrics: Arc::new(OpenCodeMetrics::new()),
        };
        if spawn_events {
            // The live server (2.4.3) rejects a comma-joined `types=`
            // parameter with 400; it accepts repeated `types=` params.
            // See `EVENT_TYPES` in `events.rs` for the probe findings.
            let query = EVENT_TYPES
                .iter()
                .map(|r#type| format!("types={type}"))
                .collect::<Vec<_>>()
                .join("&");
            let url = format!("{}/api/event?{query}", gateway.base_url);
            tokio::spawn(run_event_loop(
                gateway.event_client.clone(),
                url,
                gateway.auth_token.clone(),
                gateway.sender.clone(),
            ));
        }
        Ok(gateway)
    }

    /// The configured OpenCode base URL.
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// Shared request counters (EXT-06): clone the `Arc` to read
    /// snapshots from outside the gateway.
    pub fn metrics(&self) -> Arc<OpenCodeMetrics> {
        Arc::clone(&self.metrics)
    }

    /// Reply to an OpenCode permission request. This is an inherent helper,
    /// not part of the `ModelGateway` port: ISHTAR's policy engine (Phase 4)
    /// decides, then calls this with `once`, `always`, or `reject`.
    pub async fn reply_permission(
        &self,
        session_id: &str,
        request_id: &str,
        decision: &str,
    ) -> Result<(), GatewayError> {
        if !matches!(decision, "once" | "always" | "reject") {
            return Err(GatewayError::Conflict(
                "invalid permission decision".to_owned(),
            ));
        }
        let path = format!(
            "/api/session/{}/permission/{}/reply",
            encode_segment(session_id),
            encode_segment(request_id),
        );
        self.send_empty(Method::POST, &path, Some(&json!({ "decision": decision })))
            .await
    }

    fn url(&self, path: &str) -> String {
        format!("{}{}", self.base_url, path)
    }

    fn apply_auth(&self, builder: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        apply_auth(builder, self.auth_token.as_deref())
    }

    /// Send a request and return the parsed JSON body on success.
    /// EXT-06: records latency/outcome in the gateway metrics exactly
    /// once per call (success/failure = transport, status, or parse).
    async fn send_json(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
    ) -> Result<Value, GatewayError> {
        let started = Instant::now();
        let result = self.send_json_inner(method, path, body).await;
        self.metrics
            .record_request(started.elapsed(), result.is_err());
        result
    }

    async fn send_json_inner(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
    ) -> Result<Value, GatewayError> {
        let started = Instant::now();
        let mut builder = self.apply_auth(self.client.request(method.clone(), self.url(path)));
        if let Some(body) = body {
            builder = builder.json(body);
        }
        let response = builder.send().await.map_err(|error| {
            tracing::debug!(method = %method, path, error = %error, "gateway request failed");
            map_transport_error(error)
        })?;
        let status = response.status();
        // Capture Retry-After before the body is consumed (COR-07).
        let retry_after = response
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|value| value.to_str().ok())
            .map(ToOwned::to_owned);
        let text = response.text().await.map_err(map_transport_error)?;
        tracing::debug!(
            method = %method,
            path,
            status = status.as_u16(),
            duration_ms = started.elapsed().as_millis(),
            "gateway request"
        );
        if !status.is_success() {
            return Err(map_status_error_with_retry_after(
                status,
                &text,
                retry_after.as_deref(),
            ));
        }
        if text.trim().is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_str(&text).map_err(|error| {
            GatewayError::Upstream(status.as_u16(), format!("invalid JSON response: {error}"))
        })
    }

    /// Send a request whose success body (if any) is discarded.
    async fn send_empty(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
    ) -> Result<(), GatewayError> {
        self.send_json(method, path, body).await?;
        Ok(())
    }
}

#[async_trait]
impl ModelGateway for OpenCodeGateway {
    async fn health(&self) -> Result<GatewayHealth, GatewayError> {
        let value = self.send_json(Method::GET, "/api/info", None).await?;
        Ok(dto::parse_health(&value))
    }

    async fn list_providers(&self) -> Result<Vec<ProviderSummary>, GatewayError> {
        let value = self.send_json(Method::GET, "/api/provider", None).await?;
        Ok(dto::parse_providers(&value))
    }

    async fn list_models(&self) -> Result<Vec<ModelSummary>, GatewayError> {
        let value = self.send_json(Method::GET, "/api/model", None).await?;
        Ok(dto::parse_models(&value))
    }

    async fn create_session(
        &self,
        request: CreateGatewaySession,
    ) -> Result<GatewaySession, GatewayError> {
        let mut body = serde_json::Map::new();
        if let Some(title) = request.title
            && !title.is_empty()
        {
            body.insert("title".to_owned(), Value::String(title));
        }
        if let Some(model) = &request.model {
            body.insert("model".to_owned(), dto::model_ref_body(model));
        }
        if let Some(agent) = request.agent
            && !agent.is_empty()
        {
            body.insert("agent".to_owned(), Value::String(agent));
        }
        let metadata = &request.metadata;
        let metadata_empty =
            metadata.is_null() || metadata.as_object().is_some_and(|m| m.is_empty());
        if !metadata_empty {
            body.insert("metadata".to_owned(), metadata.clone());
        }
        let value = self
            .send_json(Method::POST, "/api/session", Some(&Value::Object(body)))
            .await?;
        Ok(dto::parse_session(&value))
    }

    async fn archive_session(&self, session_id: &str) -> Result<(), GatewayError> {
        // Best-effort per COR-02: the plan specifies
        // `PATCH /api/session/{id}` with `{archived: true}`; callers treat a
        // failure here as non-fatal (the local archive is authoritative).
        let path = format!("/api/session/{}", encode_segment(session_id));
        self.send_empty(Method::PATCH, &path, Some(&json!({ "archived": true })))
            .await
    }

    async fn prompt(
        &self,
        session_id: &str,
        request: GatewayPrompt,
    ) -> Result<PromptReceipt, GatewayError> {
        // OpenCode requires the prompt id to start with `msg_`.
        let message_id = format!("msg_{}", request.idempotency_key.simple());
        let mut body = serde_json::Map::new();
        body.insert("id".to_owned(), Value::String(message_id.clone()));
        body.insert("text".to_owned(), Value::String(request.text));
        if let Some(model) = &request.model {
            body.insert("model".to_owned(), dto::model_ref_body(model));
        }
        if let Some(agent) = request.agent
            && !agent.is_empty()
        {
            body.insert("agent".to_owned(), Value::String(agent));
        }
        // `skills`/`files` are carried by the port for later phases and are
        // not sent on the wire in Phase 1.
        let path = format!("/api/session/{}/prompt", encode_segment(session_id));
        let value = self
            .send_json(Method::POST, &path, Some(&Value::Object(body)))
            .await?;
        let inner = dto::data_of(&value).clone();
        let returned_id = inner
            .get("id")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
            .unwrap_or(message_id);
        let returned_session = inner
            .get("sessionID")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| session_id.to_owned());
        Ok(PromptReceipt {
            message_id: returned_id,
            session_id: returned_session,
            raw: inner,
        })
    }

    async fn reply_permission(
        &self,
        session_id: &str,
        request_id: &str,
        decision: &str,
    ) -> Result<(), GatewayError> {
        // Disambiguate from this adapter's inherent `reply_permission`
        // (which accepts `once|always|reject`); the port-level API
        // shares the verified OpenCode route + payload shape.
        OpenCodeGateway::reply_permission(self, session_id, request_id, decision).await
    }

    async fn interrupt(&self, session_id: &str) -> Result<(), GatewayError> {
        let path = format!("/api/session/{}/interrupt", encode_segment(session_id));
        self.send_empty(Method::POST, &path, Some(&json!({}))).await
    }

    async fn generate_text(&self, request: GenerateTextRequest) -> Result<String, GatewayError> {
        // EXT-01: the Context7-verified stateless route
        // `POST /api/experimental/generate/text`
        // (`{prompt, model?}` → `{data:{text}}`). No tools invoked,
        // no session created, no permission approval involved. A
        // pinned server without the route answers 404, which maps to
        // an honest provider error upstream.
        let mut body = serde_json::Map::new();
        body.insert("prompt".to_owned(), Value::String(request.prompt));
        if let Some(model) = &request.model {
            body.insert("model".to_owned(), dto::model_ref_body(model));
        }
        let value = self
            .send_json(
                Method::POST,
                "/api/experimental/generate/text",
                Some(&Value::Object(body)),
            )
            .await?;
        let inner = dto::data_of(&value);
        match inner.as_str() {
            Some(text) => Ok(text.to_owned()),
            None => inner
                .get("text")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned)
                .ok_or_else(|| {
                    GatewayError::Upstream(200, "generate/text response carried no text".to_owned())
                }),
        }
    }

    async fn messages(&self, session_id: &str) -> Result<Vec<GatewayMessage>, GatewayError> {
        let path = format!("/api/session/{}/message", encode_segment(session_id));
        let value = self.send_json(Method::GET, &path, None).await?;
        Ok(dto::parse_messages(&value))
    }

    async fn set_instructions(
        &self,
        session_id: &str,
        entries: Vec<InstructionEntry>,
    ) -> Result<(), GatewayError> {
        for entry in &entries {
            let path = format!(
                "/api/experimental/session/{}/instructions/entries/{}",
                encode_segment(session_id),
                encode_segment(&entry.key),
            );
            self.send_empty(Method::PUT, &path, Some(&json!({ "value": entry.value })))
                .await?;
        }
        Ok(())
    }

    fn subscribe(&self) -> broadcast::Receiver<GatewayEvent> {
        self.sender.subscribe()
    }

    fn opencode_metrics(&self) -> Option<ishtar_core::metrics::RequestMetricsSnapshot> {
        Some(self.metrics.snapshot())
    }
}

/// Apply `OPENCODE_AUTH_TOKEN` as HTTP Basic credentials (see module docs).
fn apply_auth(builder: reqwest::RequestBuilder, token: Option<&str>) -> reqwest::RequestBuilder {
    match token.map(str::trim).filter(|t| !t.is_empty()) {
        None => builder,
        Some(raw) => {
            let (user, password) = raw.split_once(':').unwrap_or(("opencode", raw));
            builder.basic_auth(user, Some(password))
        }
    }
}

/// Percent-encode one URL path segment.
fn encode_segment(segment: &str) -> String {
    let mut out = String::with_capacity(segment.len());
    for byte in segment.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char);
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// Reconnect loop for the SSE stream: 250 ms doubling to a 30 s cap.
async fn run_event_loop(
    client: reqwest::Client,
    url: String,
    auth_token: Option<String>,
    sender: broadcast::Sender<GatewayEvent>,
) {
    let mut backoff = BACKOFF_MIN;
    loop {
        match stream_once(&client, &url, auth_token.as_deref(), &sender, &mut backoff).await {
            Ok(()) => {
                tracing::debug!("gateway event stream ended; reconnecting");
            }
            Err(error) => {
                tracing::warn!(error = %error, "gateway event stream failed; reconnecting");
            }
        }
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(BACKOFF_MAX);
    }
}

/// One connection attempt; consumes the stream until EOF or error.
async fn stream_once(
    client: &reqwest::Client,
    url: &str,
    auth_token: Option<&str>,
    sender: &broadcast::Sender<GatewayEvent>,
    backoff: &mut Duration,
) -> Result<(), GatewayError> {
    let builder = apply_auth(client.get(url), auth_token)
        .header(reqwest::header::ACCEPT, "text/event-stream");
    let mut response = builder.send().await.map_err(map_transport_error)?;
    let status = response.status();
    if !status.is_success() {
        let text = response.text().await.unwrap_or_default();
        return Err(map_status_error(status, &text));
    }
    // Connected: the next failure starts from the shortest backoff again.
    *backoff = BACKOFF_MIN;
    let mut buffer = String::new();
    loop {
        let Some(chunk) = response.chunk().await.map_err(map_transport_error)? else {
            // EOF: a final frame may lack its trailing blank line.
            dispatch_frame(&buffer, sender);
            return Ok(());
        };
        buffer.push_str(&String::from_utf8_lossy(&chunk).replace("\r\n", "\n"));
        while let Some(end) = buffer.find("\n\n") {
            let frame: String = buffer.drain(..=end + 1).collect();
            dispatch_frame(&frame, sender);
        }
    }
}

/// Parse and publish one SSE frame, if it carries a normalizable event.
fn dispatch_frame(frame: &str, sender: &broadcast::Sender<GatewayEvent>) {
    if let Some(raw) = parse_frame(frame)
        && let Some(event) = normalize(&raw)
    {
        // No subscribers is fine; the event is simply dropped.
        let _ = sender.send(event);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_path_segments() {
        assert_eq!(encode_segment("ishtar.project.name"), "ishtar.project.name");
        assert_eq!(encode_segment("ses_abc-1"), "ses_abc-1");
        assert_eq!(encode_segment("a b/c?d"), "a%20b%2Fc%3Fd");
        assert_eq!(encode_segment("pér"), "p%C3%A9r");
    }

    #[test]
    fn config_from_iter_applies_defaults_and_overrides() {
        let config = OpenCodeGatewayConfig::from_iter(Vec::<(String, String)>::new());
        assert_eq!(config.base_url, DEFAULT_BASE_URL);
        assert_eq!(config.auth_token, None);
        assert_eq!(config.timeout, Duration::from_secs(30));

        let config = OpenCodeGatewayConfig::from_iter([
            (
                "OPENCODE_BASE_URL".to_owned(),
                "http://127.0.0.1:4097/".to_owned(),
            ),
            ("OPENCODE_AUTH_TOKEN".to_owned(), "secret".to_owned()),
            ("OPENCODE_TIMEOUT_MS".to_owned(), "5000".to_owned()),
        ]);
        assert_eq!(config.base_url, "http://127.0.0.1:4097");
        assert_eq!(config.auth_token.as_deref(), Some("secret"));
        assert_eq!(config.timeout, Duration::from_secs(5));

        let config = OpenCodeGatewayConfig::from_iter([(
            "OPENCODE_TIMEOUT_MS".to_owned(),
            "not-a-number".to_owned(),
        )]);
        assert_eq!(config.timeout, Duration::from_secs(30));
    }
}
