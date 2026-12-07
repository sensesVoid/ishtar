//! ISHTAR MCP server (AGT-03): `rmcp`'s `StreamableHttpService` mounted
//! at `/mcp`, behind the instance bearer token.
//!
//! The handler is intentionally thin: `tools/list` presents the
//! registered catalog with `_execution_token` added to each presented
//! input schema (the registry schemas themselves stay token-free), and
//! `tools/call` delegates to [`McpToolGateway`], which authenticates
//! the execution token before argument validation and enforces agent
//! assignment per call. Catalog visibility is not security — an
//! unassigned tool is listed but refused at call time with
//! `tool_not_assigned`.

use std::sync::Arc;

use axum::Router;
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use rmcp::ErrorData as McpError;
use rmcp::handler::server::ServerHandler;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation,
    InitializeResult, ListToolsResult, PaginatedRequestParams, ProtocolVersion, ServerCapabilities,
    Tool,
};
use rmcp::service::{RequestContext, RoleServer};
use rmcp::transport::streamable_http_server::StreamableHttpServerConfig;
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::tower::StreamableHttpService;
use serde_json::{Map, Value, json};

use crate::tools::{EXECUTION_TOKEN_ARG, McpToolGateway};

/// Display name of this MCP server in OpenCode's MCP registry.
pub const MCP_SERVER_NAME: &str = "ishtar";
/// Default loopback URL OpenCode is configured with (env-overridable).
pub const DEFAULT_MCP_URL: &str = "http://127.0.0.1:3001/mcp";

/// MCP handler instance (one per client session, courtesy of the
/// `StreamableHttpService` factory). Holds only the shared gate.
#[derive(Clone)]
pub struct IshtarMcpServer {
    gateway: Arc<McpToolGateway>,
}

impl IshtarMcpServer {
    pub fn new(gateway: Arc<McpToolGateway>) -> Self {
        Self { gateway }
    }
}

impl ServerHandler for IshtarMcpServer {
    fn get_info(&self) -> InitializeResult {
        let mut info = InitializeResult::new(ServerCapabilities::builder().enable_tools().build());
        info.protocol_version = ProtocolVersion::LATEST;
        info.server_info = Implementation::new(MCP_SERVER_NAME, env!("CARGO_PKG_VERSION"));
        info.instructions =
            Some("ISHTAR tools. Every call must include _execution_token.".to_owned());
        info
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        let tools = self
            .gateway
            .catalog()
            .into_iter()
            .map(|descriptor| {
                let mut tool = Tool::new(
                    descriptor.key.clone(),
                    descriptor.description.clone(),
                    Arc::new(augment_schema(&descriptor.input_schema)),
                );
                tool.output_schema = descriptor
                    .output_schema
                    .as_object()
                    .map(|object| Arc::new(object.clone()));
                tool.annotations = Some(
                    rmcp::model::ToolAnnotations::with_title(descriptor.name.clone())
                        .read_only(descriptor.risk.as_str() == "low"),
                );
                tool
            })
            .collect();
        Ok(ListToolsResult {
            tools,
            ..Default::default()
        })
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        let args = Value::Object(request.arguments.unwrap_or_default());
        // AGT-05: observe request cancellation / client disconnect
        // while an exact-payload approval is pending; cancelled
        // approvals are never left hanging.
        let cancellation = async move {
            context.ct.cancelled().await;
        };
        match self
            .gateway
            .call_tool_with_cancel(&request.name, args, cancellation)
            .await
        {
            Ok(output) => {
                let mut result =
                    CallToolResult::success(vec![ContentBlock::text(output.value.to_string())]);
                result.structured_content = Some(output.value);
                Ok(CallToolResponse::Complete(result))
            }
            Err(error) => {
                let mut result =
                    CallToolResult::error(vec![ContentBlock::text(error.to_value().to_string())]);
                result.structured_content = Some(error.to_value());
                Ok(CallToolResponse::Complete(result))
            }
        }
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        self.gateway.catalog().into_iter().find_map(|descriptor| {
            (descriptor.key == name).then(|| {
                let mut tool = Tool::new(
                    descriptor.key.clone(),
                    descriptor.description.clone(),
                    Arc::new(augment_schema(&descriptor.input_schema)),
                );
                tool.output_schema = descriptor
                    .output_schema
                    .as_object()
                    .map(|object| Arc::new(object.clone()));
                tool
            })
        })
    }
}

/// Present a registry input schema to MCP clients with the
/// `_execution_token` argument added (required string). The registry
/// schema itself never mentions the token; the gate strips it before
/// validation. Non-object schemas are wrapped minimally so the token
/// is still presentable.
pub fn augment_schema(schema: &Value) -> Map<String, Value> {
    let mut object = match schema {
        Value::Object(object) => object.clone(),
        _ => Map::new(),
    };
    object
        .entry("type".to_owned())
        .or_insert_with(|| Value::String("object".to_owned()));
    let properties = object
        .entry("properties".to_owned())
        .or_insert_with(|| Value::Object(Map::new()));
    if let Value::Object(properties) = properties {
        properties.insert(
            EXECUTION_TOKEN_ARG.to_owned(),
            json!({
                "type": "string",
                "description": "Per-execution ISHTAR token from the tool-use instruction; required on every call."
            }),
        );
    }
    let required = object
        .entry("required".to_owned())
        .or_insert_with(|| Value::Array(Vec::new()));
    if let Value::Array(required) = required
        && !required
            .iter()
            .any(|value| value.as_str() == Some(EXECUTION_TOKEN_ARG))
    {
        required.push(Value::String(EXECUTION_TOKEN_ARG.to_owned()));
    }
    object
}

/// Build the `/mcp` router: `StreamableHttpService` behind the instance
/// bearer token (`Authorization: Bearer <ISHTAR_AUTH_TOKEN>`, the same
/// token OpenCode is configured with). The per-execution
/// `_execution_token` is checked separately, per call, by the gate.
///
/// The bearer check runs inside this router so mounting under the API
/// router does not double-apply (the API auth middleware exempts
/// `/mcp`); the token is never logged.
pub fn mcp_router(gateway: Arc<McpToolGateway>, bearer_token: String) -> Router {
    let service = StreamableHttpService::new(
        {
            let gateway = Arc::clone(&gateway);
            move || Ok(IshtarMcpServer::new(Arc::clone(&gateway)))
        },
        Arc::new(LocalSessionManager::default()),
        StreamableHttpServerConfig::default(),
    );
    Router::new()
        .route_service("/mcp", service)
        .layer(middleware::from_fn_with_state(
            bearer_token,
            bearer_auth_middleware,
        ))
}

/// Constant-time bearer check for the MCP endpoint.
async fn bearer_auth_middleware(
    axum::extract::State(expected): axum::extract::State<String>,
    request: axum::extract::Request,
    next: Next,
) -> Response {
    let expected_header = format!("Bearer {expected}");
    let provided = request
        .headers()
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    if constant_time_eq(provided.as_bytes(), expected_header.as_bytes()) {
        next.run(request).await
    } else {
        axum::http::StatusCode::UNAUTHORIZED.into_response()
    }
}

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

/// What OpenCode must be configured with to reach this server: one
/// remote MCP entry named `ishtar` pointing at [`DEFAULT_MCP_URL`]
/// (or `ISHTAR_MCP_BASE_URL`) with the instance bearer token.
///
/// Registration itself is deliberately **not** performed here: no
/// OpenCode HTTP endpoint for MCP registration was verified when this
/// landed (probing `/api` config mutation routes did not establish
/// one), so rather than inventing a route the composition root prints
/// [`OpenCodeMcpRegistration::instructions`] for the operator. See the
/// AGT-03 report: registration is the pending prerequisite, and the
/// MCP server + per-call gate work standalone either way.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenCodeMcpRegistration {
    pub server_name: String,
    /// Remote MCP endpoint URL.
    pub url: String,
}

impl OpenCodeMcpRegistration {
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            server_name: MCP_SERVER_NAME.to_owned(),
            url: url.into(),
        }
    }

    /// Resolve from the environment: `ISHTAR_MCP_BASE_URL` overrides
    /// the default loopback URL.
    pub fn from_env() -> Self {
        let url = std::env::var("ISHTAR_MCP_BASE_URL")
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| DEFAULT_MCP_URL.to_owned());
        Self::new(url.trim_end_matches('/').to_owned())
    }

    /// Operator instructions for the one-time OpenCode registration
    /// (remote MCP entry + instance bearer token). Contains no secret
    /// values — the token comes from `ISHTAR_AUTH_TOKEN` at the
    /// OpenCode side only.
    pub fn instructions(&self) -> String {
        format!(
            "Register the ISHTAR MCP server with OpenCode once: add a remote MCP \
             server named \"{}\" with URL {} and an Authorization: Bearer \
             <ISHTAR_AUTH_TOKEN> header (the same local token the ISHTAR API \
             requires). No verified OpenCode HTTP registration endpoint was \
             found during AGT-03, so this is configuration, not an API call.",
            self.server_name, self.url
        )
    }
}
