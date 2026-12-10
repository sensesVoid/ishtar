//! ISHTAR plugin lifecycle and sandboxed WASM tool runtime
//! (EXT-04).
//!
//! Plugins are WebAssembly **components** (never core modules,
//! never native libraries) exporting
//! `invoke(name: string, args: string) -> result<string, string>`
//! (JSON in / JSON out). They run with an empty linker — no WASI,
//! no filesystem, no network, no host functions — under per-call
//! fuel, epoch-time, and memory limits. Lifecycle is
//! discover → install → configure → enable → disable →
//! uninstalled; enabling registers tools (handler `wasm`, risk
//! `medium`) but assigns nothing and grants nothing: every call
//! still passes the gateway's assignment + permission + approval
//! path.
//!
//! [`PluginManager::init`] reloads enabled plugins at startup;
//! [`PluginManager::call`] is only invoked by the MCP gateway
//! after that evaluation (see `ishtar-mcp`).

pub mod lifecycle;
pub mod manifest;
pub mod wasm;

pub use lifecycle::PluginManager;
pub use manifest::{
    MAX_MANIFEST_BYTES, MAX_SCHEMA_BYTES, MAX_TOOLS, PluginManifest, PluginToolDecl,
    generated_tool_key, parse_manifest, slugify,
};
pub use wasm::{CompiledPlugin, WasmLimits, compile_plugin};

/// A plugin failure with a stable machine code (`validation_error`,
/// `invalid_transition`, `checksum_mismatch`, `plugin_timeout`,
/// …). Messages are bounded and scrubbed: no secrets, raw
/// arguments, or upstream payloads ever ride along.
#[derive(Clone, Debug, thiserror::Error, PartialEq)]
#[error("{code}: {message}")]
pub struct PluginError {
    pub code: String,
    pub message: String,
}

impl PluginError {
    pub fn new(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: code.to_owned(),
            message: message.into(),
        }
    }

    pub fn validation(message: impl Into<String>) -> Self {
        Self::new("validation_error", message)
    }

    pub fn code(&self) -> &str {
        &self.code
    }
}

impl From<ishtar_core::ports::RepoError> for PluginError {
    fn from(error: ishtar_core::ports::RepoError) -> Self {
        use ishtar_core::ports::RepoError;
        match error {
            RepoError::NotFound => PluginError::new("not_found", "plugin not found"),
            RepoError::Conflict(message) => PluginError::new("conflict", bound(&message)),
            RepoError::VersionConflict { expected, current } => PluginError::new(
                "version_conflict",
                format!("version conflict: expected {expected}, current version is {current}"),
            ),
            RepoError::Validation(message) => PluginError::validation(bound(&message)),
            RepoError::Database(_) => PluginError::new("internal", "plugin store failed"),
        }
    }
}

/// Bound a diagnostic string for storage/messages (300 chars,
/// char-boundary safe).
pub fn bound(text: &str) -> String {
    const LIMIT: usize = 300;
    if text.chars().count() <= LIMIT {
        return text.to_owned();
    }
    text.chars().take(LIMIT).collect()
}
