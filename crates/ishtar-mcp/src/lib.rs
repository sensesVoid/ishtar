//! ISHTAR MCP server (AGT-03): the tool gateway OpenCode calls during
//! agent execution, exposed over `rmcp`'s streamable HTTP transport at
//! `/mcp`.
//!
//! Security model: the endpoint requires the instance bearer token at
//! the HTTP layer, and every `tools/call` additionally requires a
//! short-lived HMAC `_execution_token` scoped to one execution,
//! verified **before** argument validation and stripped before the
//! executor runs. Assignment (`agent_tools`) is enforced per call —
//! catalog visibility (`tools/list`) is not permission. AGT-05 layers
//! the permission engine and exact-payload approvals on top; until
//! then restricted (high/critical) tools fail closed.

pub mod client;
pub mod discovery;
pub mod health;
pub mod manager;
pub mod server;
pub mod token;
pub mod tools;

pub use client::{DiscoveredPrompt, DiscoveredResource, DiscoveredTool, McpClient};
pub use health::spawn_health_loop;
pub use manager::{McpManager, McpServerPatch, McpTestResult, public_config};

pub use server::{
    DEFAULT_MCP_URL, IshtarMcpServer, MCP_SERVER_NAME, OpenCodeMcpRegistration, augment_schema,
    mcp_router,
};
pub use token::{DEFAULT_TOKEN_TTL_SECS, ExecutionClaims, TokenError, TokenSigner};
pub use tools::{ApprovalWake, EXECUTION_TOKEN_ARG, GateError, McpToolGateway, authenticate};
