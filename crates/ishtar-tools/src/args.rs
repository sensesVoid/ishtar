//! Argument decoding shared by built-in tools. Schema validation ran
//! first (registry), so these helpers only need to fail closed with
//! `invalid_args` on anything unexpected — never panic.

use ishtar_core::ports::{ScopeRef, ToolError};
use serde::de::DeserializeOwned;
use serde_json::Value;
use uuid::Uuid;

/// Decode a validated argument object into a typed struct.
pub(crate) fn decode<T>(args: &Value) -> Result<T, ToolError>
where
    T: DeserializeOwned,
{
    serde_json::from_value(args.clone())
        .map_err(|error| ToolError::InvalidArgs(format!("malformed arguments: {error}")))
}

/// Parse a UUID argument (schema `format: uuid` is annotation-only in
/// the default draft handling, so tools re-check explicitly).
pub(crate) fn parse_uuid(raw: &str, field: &str) -> Result<Uuid, ToolError> {
    Uuid::parse_str(raw.trim())
        .map_err(|_| ToolError::InvalidArgs(format!("{field} must be a UUID")))
}

/// Resolve the memory scope for a memory tool: explicit `global`,
/// else the context project, else global.
pub(crate) fn memory_scope(
    requested: Option<&str>,
    ctx_project: Option<Uuid>,
) -> Result<ScopeRef, ToolError> {
    match requested {
        Some("global") => Ok(ScopeRef::Global),
        Some("project") => ctx_project.map(ScopeRef::Project).ok_or_else(|| {
            ToolError::InvalidArgs("project memory scope requires a project in context".to_owned())
        }),
        Some(other) => Err(ToolError::InvalidArgs(format!(
            "scope must be 'global' or 'project' (got {other:?})"
        ))),
        None => Ok(ctx_project.map_or(ScopeRef::Global, ScopeRef::Project)),
    }
}

/// Map a repository failure onto a tool error without leaking driver
/// text: validation/not-found keep their meaning (bounded), database
/// failures become a generic failure.
pub(crate) fn map_repo_error(
    code: &'static str,
    error: ishtar_core::ports::RepoError,
) -> ToolError {
    use ishtar_core::ports::RepoError;
    match error {
        RepoError::NotFound => ToolError::coded(code, "not found"),
        RepoError::Validation(message) => ToolError::InvalidArgs(bound(message)),
        RepoError::Conflict(message) => ToolError::coded("tool_conflict", bound(message)),
        RepoError::VersionConflict { expected, current } => ToolError::coded(
            "tool_conflict",
            bound(format!(
                "version conflict: expected {expected}, current {current}"
            )),
        ),
        RepoError::Database(_) => ToolError::Failed("backing store failed".to_owned()),
    }
}

pub(crate) fn bound(message: String) -> String {
    const LIMIT: usize = 300;
    if message.len() <= LIMIT {
        message
    } else {
        let mut end = LIMIT;
        while end > 0 && !message.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}…", &message[..end])
    }
}
