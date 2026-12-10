//! ISHTAR tool registry, JSON Schema validation, and built-in tools
//! (AGT-02).
//!
//! Tools are registered from code at startup and projected into the
//! Postgres `tools` table for UI/assignment; registration never
//! grants permission (deny-by-default lives in the AGT-03 gate and
//! the AGT-05 policy engine). Inputs are schema-validated before
//! execution, outputs are capped at 256 KiB and schema-validated,
//! and approval-gated tools refuse to run without an explicit
//! approval assertion in the context.

pub mod args;
pub mod builtins;
pub mod registry;

pub use builtins::web::{MAX_WEB_FETCH_BYTES, validate_public_url};
pub use builtins::{
    AuditedMemoryRemember, BUILTIN_TOOL_KEYS, DEFAULT_SEARXNG_TIMEOUT_MS,
    MAX_SEARXNG_RESPONSE_BYTES, MAX_SEARXNG_SNIPPET_CHARS, MAX_SEARXNG_TITLE_CHARS,
    MAX_SEARXNG_URL_CHARS, ReqwestWebFetcher, SearXNGWebSearchProvider, ToolDeps,
    UnavailableTaskStatusPort, UnavailableWebSearchProvider, build_registry,
    parse_searxng_timeout_ms, project_workspace_root, web_search_provider_from_values,
};
pub use registry::{
    MAX_TOOL_ARGS_BYTES, MAX_TOOL_OUTPUT_BYTES, RegistryError, ToolRegistry, cap_output,
    sync_registry,
};
