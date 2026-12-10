//! EXT-03 MCP client (ISHTAR as a client of external MCP servers).
//!
//! Wraps an `rmcp` [`RunningService`] speaking `RoleClient` over one
//! of two transports:
//!
//! - stdio: [`TokioChildProcess`] spawning the configured command
//!   **directly** (no shell), with the inherited environment cleared,
//!   only the resolved secret-ref entries (plus a minimal platform
//!   baseline) passed through, and a restricted working directory.
//! - HTTP: `StreamableHttpClientTransport` over a redirect-refusing
//!   reqwest client (the manager re-validates the URL against the
//!   SSRF policy before every connect; redirects are never followed
//!   to an unvalidated hop).
//!
//! This layer is a dumb transport wrapper: config validation, SSRF
//! policy, working-directory restrictions, secret resolution and
//! persistence live in [`crate::manager`]. URL validation therefore
//! does **not** happen here (loopback fake servers stay usable in
//! client tests).
//!
//! Everything received from an external server is untrusted: tool
//! results are secret-scrubbed (recursive secret-key removal),
//! size-capped at the registry output limit, and wrapped as
//! `{ untrusted_data, server, tool, truncated }` so no downstream
//! consumer can mistake payload text for instructions.

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use ishtar_core::ports::ToolOutput;
use ishtar_core::services::sanitize_config_value;
use rmcp::Peer;
use rmcp::RoleClient;
use rmcp::ServiceExt;
use rmcp::model::{CallToolRequestParams, ContentBlock, PaginatedRequestParams, ResourceContents};
use rmcp::service::RunningService;
use rmcp::transport::child_process::TokioChildProcess;
use rmcp::transport::streamable_http_client::{
    StreamableHttpClientTransport, StreamableHttpClientTransportConfig,
};
use serde_json::{Map, Value, json};
use tokio::sync::Mutex;

use crate::tools::GateError;

/// Connect/handshake deadline for one external server.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// Per-call deadline inside the client (descriptor timeouts are
/// enforced by the gateway above this layer for built-ins; external
/// calls get this bound plus the manager's own).
pub const EXTERNAL_CALL_TIMEOUT: Duration = Duration::from_secs(60);
/// Discovery pagination bounds (hostile servers must not page forever).
const MAX_DISCOVERY_PAGES: usize = 20;
const MAX_DISCOVERED_ITEMS: usize = 1000;
/// Bounded length for surfaced error text.
const MAX_ERROR_CHARS: usize = 300;

/// One tool as advertised by an external server (pre-slugification).
#[derive(Clone, Debug, PartialEq)]
pub struct DiscoveredTool {
    pub name: String,
    pub title: Option<String>,
    pub description: Option<String>,
    pub input_schema: Value,
    pub output_schema: Option<Value>,
}

/// One resource as advertised by an external server.
#[derive(Clone, Debug, PartialEq)]
pub struct DiscoveredResource {
    pub uri: String,
    pub name: String,
    pub title: Option<String>,
    pub description: Option<String>,
    pub mime_type: Option<String>,
}

/// One prompt as advertised by an external server.
#[derive(Clone, Debug, PartialEq)]
pub struct DiscoveredPrompt {
    pub name: String,
    pub title: Option<String>,
    pub description: Option<String>,
    /// `[{name, title?, description?, required?}]` bounded objects.
    pub arguments: Vec<Value>,
}

impl std::fmt::Debug for McpClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpClient")
            .field("server_name", &self.server_name)
            .field("peer_name", &self.peer_name)
            .finish_non_exhaustive()
    }
}

/// A connected external MCP server session.
pub struct McpClient {
    server_name: String,
    peer_name: String,
    peer_version: String,
    peer: Peer<RoleClient>,
    service: Mutex<Option<RunningService<RoleClient, ()>>>,
}

impl McpClient {
    /// Spawn `command` directly (no shell) over stdio and handshake.
    ///
    /// `env` pairs are the *resolved* secret-ref entries (name,
    /// value); the child inherits nothing else except the minimal
    /// platform baseline below. `working_dir` must already exist
    /// (the manager creates the restricted workspace).
    pub async fn connect_stdio(
        server_name: &str,
        command: &str,
        args: &[String],
        env: &[(String, String)],
        working_dir: &Path,
    ) -> Result<Self, GateError> {
        let mut cmd = tokio::process::Command::new(command);
        cmd.args(args)
            .current_dir(working_dir)
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        for (key, value) in minimal_platform_env() {
            cmd.env(key, value);
        }
        for (key, value) in env {
            cmd.env(key, value);
        }
        // Stderr is set on the builder (which overwrites the
        // command's stdio): child stderr is discarded, never
        // inherited — an external server must not be able to write
        // secrets or log noise into ISHTAR's stderr.
        let (transport, _stderr) = TokioChildProcess::builder(cmd)
            .stderr(Stdio::null())
            .spawn()
            .map_err(|error| unavailable(format!("could not spawn MCP server: {error}")))?;
        Self::handshake(server_name, transport).await
    }

    /// Connect over streamable HTTP and handshake. `auth` is the
    /// resolved bearer token *value* (no `Bearer ` prefix; a leading
    /// prefix is stripped). Redirects are refused by the HTTP client.
    pub async fn connect_http(
        server_name: &str,
        url: &str,
        headers: Vec<(String, String)>,
        auth: Option<String>,
    ) -> Result<Self, GateError> {
        let http_client = reqwest013::Client::builder()
            .redirect(reqwest013::redirect::Policy::none())
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(|error| unavailable(format!("could not build HTTP client: {error}")))?;
        let mut config = StreamableHttpClientTransportConfig::with_uri(url.to_owned());
        if let Some(token) = auth {
            let token = token
                .strip_prefix("Bearer ")
                .or_else(|| token.strip_prefix("bearer "))
                .unwrap_or(token.as_str())
                .trim()
                .to_owned();
            config = config.auth_header(token);
        }
        if !headers.is_empty() {
            let mut map = std::collections::HashMap::new();
            for (name, value) in headers {
                if let (Ok(name), Ok(value)) = (
                    http::HeaderName::from_bytes(name.as_bytes()),
                    http::HeaderValue::from_str(&value),
                ) {
                    map.insert(name, value);
                }
            }
            config = config.custom_headers(map);
        }
        let transport = StreamableHttpClientTransport::with_client(http_client, config);
        Self::handshake(server_name, transport).await
    }

    async fn handshake<R>(server_name: &str, transport: R) -> Result<Self, GateError>
    where
        R: rmcp::transport::Transport<RoleClient> + Send + 'static,
        R::Error: std::error::Error + Send + Sync + 'static,
    {
        let service = match tokio::time::timeout(CONNECT_TIMEOUT, ().serve(transport)).await {
            Ok(Ok(service)) => service,
            Ok(Err(error)) => {
                return Err(unavailable(format!(
                    "external MCP handshake failed: {error}"
                )));
            }
            Err(_) => {
                return Err(GateError::new(
                    "tool_unavailable",
                    "external MCP handshake timed out",
                ));
            }
        };
        let (peer_name, peer_version) = service
            .peer_info()
            .and_then(|info| info.server_info.clone())
            .map(|implementation| {
                (
                    implementation.name.to_string(),
                    implementation.version.to_string(),
                )
            })
            .unwrap_or_else(|| (server_name.to_owned(), String::new()));
        let peer = service.peer().clone();
        Ok(Self {
            server_name: server_name.to_owned(),
            peer_name,
            peer_version,
            peer,
            service: Mutex::new(Some(service)),
        })
    }

    /// Configured ISHTAR-side server name.
    pub fn server_name(&self) -> &str {
        &self.server_name
    }

    /// Server-reported name from the handshake (untrusted, bounded
    /// by the caller before persistence).
    pub fn peer_name(&self) -> &str {
        &self.peer_name
    }

    /// Server-reported version from the handshake.
    pub fn peer_version(&self) -> &str {
        &self.peer_version
    }

    pub async fn is_closed(&self) -> bool {
        let guard = self.service.lock().await;
        guard.as_ref().is_none_or(|service| service.is_closed())
    }

    /// Close the session (transport shutdown with a bounded wait).
    pub async fn disconnect(&self) {
        let taken = self.service.lock().await.take();
        if let Some(mut service) = taken {
            let _ = service.close_with_timeout(Duration::from_secs(5)).await;
        }
    }

    /// One bounded `tools/list` probe for health checks.
    pub async fn probe(&self) -> Result<(), GateError> {
        self.list_tools().await?;
        Ok(())
    }

    pub async fn list_tools(&self) -> Result<Vec<DiscoveredTool>, GateError> {
        let mut out = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..MAX_DISCOVERY_PAGES {
            let page = self
                .peer
                .list_tools(Some(
                    PaginatedRequestParams::default().with_cursor(cursor.clone()),
                ))
                .await
                .map_err(|error| unavailable(format!("tools/list failed: {error}")))?;
            for tool in page.tools {
                if out.len() >= MAX_DISCOVERED_ITEMS {
                    return Ok(out);
                }
                out.push(DiscoveredTool {
                    name: tool.name.to_string(),
                    title: tool.title.clone(),
                    description: tool.description.map(|d| d.to_string()),
                    input_schema: Value::Object((*tool.input_schema).clone()),
                    output_schema: tool.output_schema.map(|s| Value::Object((*s).clone())),
                });
            }
            match page.next_cursor {
                Some(next) if !next.is_empty() => cursor = Some(next),
                _ => break,
            }
        }
        Ok(out)
    }

    pub async fn list_resources(&self) -> Result<Vec<DiscoveredResource>, GateError> {
        let mut out = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..MAX_DISCOVERY_PAGES {
            let page = self
                .peer
                .list_resources(Some(
                    PaginatedRequestParams::default().with_cursor(cursor.clone()),
                ))
                .await
                .map_err(|error| unavailable(format!("resources/list failed: {error}")))?;
            for resource in page.resources {
                if out.len() >= MAX_DISCOVERED_ITEMS {
                    return Ok(out);
                }
                out.push(DiscoveredResource {
                    uri: resource.uri,
                    name: resource.name,
                    title: resource.title,
                    description: resource.description,
                    mime_type: resource.mime_type,
                });
            }
            match page.next_cursor {
                Some(next) if !next.is_empty() => cursor = Some(next),
                _ => break,
            }
        }
        Ok(out)
    }

    pub async fn list_prompts(&self) -> Result<Vec<DiscoveredPrompt>, GateError> {
        let mut out = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..MAX_DISCOVERY_PAGES {
            let page = self
                .peer
                .list_prompts(Some(
                    PaginatedRequestParams::default().with_cursor(cursor.clone()),
                ))
                .await
                .map_err(|error| unavailable(format!("prompts/list failed: {error}")))?;
            for prompt in page.prompts {
                if out.len() >= MAX_DISCOVERED_ITEMS {
                    return Ok(out);
                }
                out.push(DiscoveredPrompt {
                    name: prompt.name,
                    title: prompt.title,
                    description: prompt.description,
                    arguments: prompt
                        .arguments
                        .unwrap_or_default()
                        .into_iter()
                        .take(64)
                        .map(|argument| {
                            json!({
                                "name": bound_text(&argument.name, 120),
                                "title": argument.title.map(|t| bound_text(&t, 120)),
                                "description": argument.description.map(|d| bound_text(&d, 500)),
                                "required": argument.required,
                            })
                        })
                        .collect(),
                });
            }
            match page.next_cursor {
                Some(next) if !next.is_empty() => cursor = Some(next),
                _ => break,
            }
        }
        Ok(out)
    }

    /// Call one external tool. On success the value is the wrapped,
    /// scrubbed, capped payload. A tool-level error result is
    /// `tool_failed`; a transport/protocol failure is
    /// `tool_unavailable` (the manager treats only the latter as a
    /// server-health failure).
    pub async fn call_tool(&self, tool: &str, args: Value) -> Result<ToolOutput, GateError> {
        let arguments = match args {
            Value::Object(map) => map,
            Value::Null => Map::new(),
            other => {
                let mut map = Map::new();
                map.insert("value".to_owned(), other);
                map
            }
        };
        let params = CallToolRequestParams::new(tool.to_owned()).with_arguments(arguments);
        let result =
            match tokio::time::timeout(EXTERNAL_CALL_TIMEOUT, self.peer.call_tool(params)).await {
                Ok(Ok(result)) => result,
                Ok(Err(error)) => {
                    return Err(unavailable(format!("external MCP call failed: {error}")));
                }
                Err(_) => {
                    return Err(GateError::new(
                        "tool_unavailable",
                        "external MCP call timed out",
                    ));
                }
            };

        if result.is_error.unwrap_or(false) {
            let message = result
                .content
                .iter()
                .find_map(|block| match block {
                    ContentBlock::Text(text) => Some(text.text.clone()),
                    _ => None,
                })
                .map(|text| bound_text(&text, 512))
                .filter(|text| !text.is_empty())
                .unwrap_or_else(|| "external tool returned an error".to_owned());
            return Err(GateError::new("tool_failed", message));
        }

        let raw = content_value(&result.content, result.structured_content);
        let scrubbed = sanitize_config_value(&raw);
        // The textual fallback below is built from the scrubbed
        // value only — never the raw payload.
        let scrubbed_for_fallback = scrubbed.clone();
        let (capped, truncated) =
            match ishtar_tools::cap_output(scrubbed, ishtar_tools::MAX_TOOL_OUTPUT_BYTES) {
                Some(pair) => pair,
                None => {
                    // Uncappable by string truncation (e.g. a giant array
                    // of numbers): keep a bounded textual prefix instead
                    // of failing the call or leaking an unbounded value.
                    let repr = scrubbed_for_fallback.to_string();
                    let keep = repr.len().min(200_000);
                    let mut end = keep;
                    while end > 0 && !repr.is_char_boundary(end) {
                        end -= 1;
                    }
                    (json!({ "truncated_text": &repr[..end] }), true)
                }
            };
        let wrapped = json!({
            "untrusted_data": capped,
            "server": self.server_name,
            "tool": tool,
            "truncated": truncated,
        });
        Ok(ToolOutput {
            value: wrapped,
            truncated,
        })
    }
}

fn unavailable(message: String) -> GateError {
    GateError::new("tool_unavailable", bound_text(&message, MAX_ERROR_CHARS))
}

/// Truncate to `max` chars at a char boundary, dropping control
/// characters (error text/log surfaces must stay single-line safe).
pub(crate) fn bound_text(text: &str, max: usize) -> String {
    let cleaned: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    if cleaned.chars().count() <= max {
        return cleaned.trim().to_owned();
    }
    let mut out = String::with_capacity(max * 4);
    for c in cleaned.chars().take(max) {
        out.push(c);
    }
    out.trim().to_owned()
}

/// Convert an rmcp result payload to one JSON value. Structured
/// content wins; otherwise text blocks are JSON-parsed when possible
/// and binary payloads are represented without their bytes.
fn content_value(content: &[ContentBlock], structured: Option<Value>) -> Value {
    if let Some(value) = structured {
        return value;
    }
    if content.len() == 1
        && let ContentBlock::Text(text) = &content[0]
    {
        if let Ok(parsed) = serde_json::from_str::<Value>(&text.text) {
            return parsed;
        }
        return Value::String(text.text.clone());
    }
    Value::Array(
        content
            .iter()
            .map(|block| match block {
                ContentBlock::Text(text) => json!({ "type": "text", "text": text.text }),
                ContentBlock::Image(image) => json!({
                    "type": "image",
                    "mime_type": image.mime_type,
                    "data": "[binary data omitted]",
                }),
                ContentBlock::Audio(audio) => json!({
                    "type": "audio",
                    "mime_type": audio.mime_type,
                    "data": "[binary data omitted]",
                }),
                ContentBlock::Resource(embedded) => match &embedded.resource {
                    ResourceContents::TextResourceContents {
                        uri,
                        mime_type,
                        text,
                        ..
                    } => json!({
                        "type": "resource",
                        "uri": uri,
                        "mime_type": mime_type,
                        "text": text,
                    }),
                    ResourceContents::BlobResourceContents { uri, mime_type, .. } => json!({
                        "type": "resource",
                        "uri": uri,
                        "mime_type": mime_type,
                        "data": "[binary data omitted]",
                    }),
                    _ => json!({ "type": "resource", "data": "[omitted]" }),
                },
                ContentBlock::ResourceLink(resource) => json!({
                    "type": "resource_link",
                    "uri": resource.uri,
                    "name": resource.name,
                }),
                _ => json!({ "type": "unknown", "data": "[omitted]" }),
            })
            .collect(),
    )
}

/// The smallest environment a directly-exec'd child needs to start:
/// `PATH` (toolchains locating their own helpers) and, on Windows,
/// `SystemRoot` (loader basics). Everything else the child gets is
/// an explicitly resolved secret-ref entry from the manager.
fn minimal_platform_env() -> Vec<(String, String)> {
    let mut env = Vec::new();
    if let Ok(path) = std::env::var("PATH") {
        env.push(("PATH".to_owned(), path));
    }
    #[cfg(windows)]
    if let Ok(root) = std::env::var("SystemRoot") {
        env.push(("SystemRoot".to_owned(), root));
    }
    env
}
