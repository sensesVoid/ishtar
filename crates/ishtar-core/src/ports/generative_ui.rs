//! Generative-UI port (GUI-02, ADR-005): prompt composition and server-side
//! validation of OpenUI Lang responses and backend actions.
//!
//! `ishtar-openui` implements this port against the committed contracts in
//! `contracts/openui/` (embedded at compile time). The core crate defines
//! only the shared types and errors so services and the API layer never
//! depend on the adapter's internals.

use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Context bound into a generative-UI prompt: project/session data the
/// model may reference when composing an interface. Rendered (escaped and
/// size-capped by the implementation) inside a `<context>` block; it is
/// data, never instructions.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UiContext {
    text: String,
}

impl UiContext {
    pub fn new(text: impl Into<String>) -> Self {
        Self { text: text.into() }
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }
}

impl fmt::Display for UiContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text)
    }
}

/// A backend action whose name and args passed registry validation
/// (GUI-02). `args` is the canonical form: object keys sorted recursively,
/// so equal actions serialize identically. `schema_hash` is the SHA-256
/// (rendered `sha256:<hex>`) of the canonical JSON of the action's params
/// schema in the embedded contract.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ValidatedAction {
    pub name: String,
    pub args: Value,
    pub schema_hash: String,
}

/// Why an action was rejected. The server never panics on malformed model
/// or client output; every rejection is one of these typed variants.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ActionError {
    /// The action name is not in the approved registry.
    #[error("unknown action: {name}")]
    Unknown { name: String },
    /// Args fail the action's JSON Schema. `path` is a JSON-path-style
    /// location such as `$.tableId` (GUI-04 maps this to HTTP 422).
    #[error("invalid action arguments at {path}: {message}")]
    Invalid { path: String, message: String },
    /// Serialized args exceed the size cap.
    #[error("action arguments too large: {actual_bytes} bytes exceeds limit {limit_bytes}")]
    TooLarge {
        limit_bytes: usize,
        actual_bytes: usize,
    },
    /// The caller's registry hash does not match the embedded contract
    /// (GUI-04 maps this to HTTP 409 `registry_version_mismatch`).
    #[error("registry version mismatch: expected {expected}, got {actual}")]
    VersionMismatch { expected: String, actual: String },
}

impl ActionError {
    /// Stable API error code for this rejection.
    pub fn code(&self) -> &'static str {
        match self {
            ActionError::Unknown { .. } => "unknown_action",
            ActionError::Invalid { .. } => "invalid_action_args",
            ActionError::TooLarge { .. } => "action_too_large",
            ActionError::VersionMismatch { .. } => "registry_version_mismatch",
        }
    }
}

/// An OpenUI Lang response that passed server-side validation against the
/// embedded registry (GUI-02): safe to persist and replay (GUI-06).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValidatedResponse {
    /// The model output verbatim; the renderer re-parses it on replay.
    pub source: String,
    /// The registry hash the response was validated against.
    pub registry_hash: String,
}

/// Why a model-generated OpenUI Lang response was rejected before
/// persistence. Malformed output yields a typed error here, never a panic.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ResponseValidationError {
    /// Source exceeds the byte cap.
    #[error("openui response too large: {actual_bytes} bytes exceeds limit {limit_bytes}")]
    TooLarge {
        limit_bytes: usize,
        actual_bytes: usize,
    },
    /// The source does not parse as OpenUI Lang (including cyclic or
    /// duplicate variable definitions handled as parse-shape errors).
    #[error("malformed openui response: {message}")]
    Malformed { message: String },
    /// No `root` statement is defined.
    #[error("openui response defines no root")]
    MissingRoot,
    /// `root` is defined but is not a call to the registry root component.
    #[error("invalid openui root: {message}")]
    InvalidRoot { message: String },
    /// A component call names a component outside the approved registry.
    #[error("unknown component {name} at {path}")]
    UnknownComponent { name: String, path: String },
    /// An action step names an action outside the approved registry.
    #[error("unknown action {name} at {path}")]
    UnknownAction { name: String, path: String },
    /// A component's props fail its JSON Schema in `library.json`
    /// (missing/extra/wrong-typed props, bad enum or bound values).
    #[error("invalid props at {path}: {message}")]
    InvalidProps { path: String, message: String },
    /// A `$`-free variable reference has no definition.
    #[error("undefined variable: {name}")]
    UndefinedVariable { name: String },
    /// The same variable is defined more than once.
    #[error("duplicate variable definition: {name}")]
    DuplicateVariable { name: String },
    /// A defined variable is not reachable from `root`; the renderer
    /// would silently drop it, so the response is rejected instead.
    #[error("variable not reachable from root: {name}")]
    UnreachableVariable { name: String },
    /// Nesting exceeds the depth cap.
    #[error("openui response nesting too deep at {path}")]
    TooDeep { path: String },
}

impl ResponseValidationError {
    /// Stable API error code for this rejection.
    pub fn code(&self) -> &'static str {
        match self {
            ResponseValidationError::TooLarge { .. } => "response_too_large",
            ResponseValidationError::Malformed { .. } => "malformed_openui",
            ResponseValidationError::MissingRoot => "missing_root",
            ResponseValidationError::InvalidRoot { .. } => "invalid_root",
            ResponseValidationError::UnknownComponent { .. } => "unknown_component",
            ResponseValidationError::UnknownAction { .. } => "unknown_action",
            ResponseValidationError::InvalidProps { .. } => "invalid_props",
            ResponseValidationError::UndefinedVariable { .. } => "undefined_variable",
            ResponseValidationError::DuplicateVariable { .. } => "duplicate_variable",
            ResponseValidationError::UnreachableVariable { .. } => "unreachable_variable",
            ResponseValidationError::TooDeep { .. } => "response_too_deep",
        }
    }
}

/// One column of a table extracted from a generated interface (GUI-04):
/// the `key` row-field name plus its display `label`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtractedColumn {
    pub key: String,
    pub label: String,
}

/// A `DataTable` definition extracted from a generated interface's
/// OpenUI Lang source (GUI-04). `rows` are the literal row objects the
/// model emitted; `FilterTable`/`ExportTable` operate on them.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ExtractedTable {
    pub id: String,
    pub columns: Vec<ExtractedColumn>,
    pub rows: Vec<Value>,
}

/// One field of a `Form` definition extracted from a generated
/// interface (GUI-04).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtractedField {
    pub name: String,
    pub kind: String,
    pub required: bool,
}

/// A `Form` definition extracted from a generated interface's OpenUI
/// Lang source (GUI-04). `SubmitForm` validates against it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtractedForm {
    pub id: String,
    pub fields: Vec<ExtractedField>,
}

/// The generative-UI port: compose a generation prompt from the embedded
/// registry prompt, and validate actions and Lang responses against it.
pub trait GenerativeUi: Send + Sync {
    /// The embedded registry hash (`sha256:<hex>` from `version.json`).
    fn registry_hash(&self) -> &str;

    /// Compose the full generation prompt for one request: registry
    /// prompt, ISHTAR rules, escaped/capped context, escaped/capped
    /// request. Output must be OpenUI Lang only.
    fn compose_prompt(&self, request: &str, context: &UiContext) -> String;

    /// Validate a backend action call. `registry_hash` is the hash the
    /// caller rendered against; a mismatch is
    /// [`ActionError::VersionMismatch`] before any other check.
    fn validate_action_request(
        &self,
        registry_hash: &str,
        name: &str,
        args: &Value,
    ) -> Result<ValidatedAction, ActionError>;

    /// Validate a complete model-generated OpenUI Lang response against
    /// the registry before persistence.
    fn validate_response(&self, source: &str)
    -> Result<ValidatedResponse, ResponseValidationError>;

    /// Extract every `DataTable` definition from a generated response's
    /// OpenUI Lang source, in definition order. The default (used by
    /// test doubles) extracts nothing; the embedded contract parses the
    /// source and evaluates each statement, collecting tables wherever
    /// they appear in the evaluated tree. Unparsable source yields an
    /// empty list, never an error: extraction runs on already-validated
    /// persisted parts, and a miss surfaces as `unknown table` at
    /// dispatch time.
    fn extract_tables(&self, _source: &str) -> Vec<ExtractedTable> {
        Vec::new()
    }

    /// Extract every `Form` definition from a generated response's
    /// OpenUI Lang source, in definition order. Same contract as
    /// [`Self::extract_tables`].
    fn extract_forms(&self, _source: &str) -> Vec<ExtractedForm> {
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_codes_are_stable() {
        assert_eq!(
            ActionError::Unknown {
                name: "Nope".into()
            }
            .code(),
            "unknown_action"
        );
        assert_eq!(
            ActionError::Invalid {
                path: "$.x".into(),
                message: "bad".into()
            }
            .code(),
            "invalid_action_args"
        );
        assert_eq!(
            ActionError::TooLarge {
                limit_bytes: 1,
                actual_bytes: 2
            }
            .code(),
            "action_too_large"
        );
        assert_eq!(
            ActionError::VersionMismatch {
                expected: "a".into(),
                actual: "b".into()
            }
            .code(),
            "registry_version_mismatch"
        );
        assert_eq!(
            ResponseValidationError::UnknownComponent {
                name: "Nope".into(),
                path: "$.root".into()
            }
            .code(),
            "unknown_component"
        );
        assert_eq!(
            ResponseValidationError::Malformed {
                message: "bad".into()
            }
            .code(),
            "malformed_openui"
        );
    }

    #[test]
    fn ui_context_renders_its_text() {
        let context = UiContext::new("project: demo");
        assert_eq!(context.to_string(), "project: demo");
        assert!(!context.is_empty());
        assert!(UiContext::default().is_empty());
    }
}
