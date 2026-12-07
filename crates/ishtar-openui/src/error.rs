//! Errors for `ishtar-openui`.
//!
//! Action and response validation errors are defined on the core
//! [`GenerativeUi`] port (`ishtar_core::ActionError`,
//! `ishtar_core::ResponseValidationError`) so core services can consume
//! them without depending on this adapter. This module adds the
//! contract-loading error and re-exports the port errors for convenience.

pub use ishtar_core::{ActionError, ResponseValidationError};

/// Why the embedded OpenUI contract could not be loaded. The contract is
/// committed and embedded at compile time, so this is a developer/CI
/// error (registry drift), never a runtime surprise from model output.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ContractError {
    /// A contract file is not valid JSON (or a required field has the
    /// wrong type).
    #[error("invalid openui contract {file}: {message}")]
    InvalidJson { file: &'static str, message: String },
    /// A required field is absent from a contract file.
    #[error("openui contract {file} is missing field '{field}'")]
    MissingField {
        file: &'static str,
        field: &'static str,
    },
    /// `library.json`'s `registry_hash` disagrees with `version.json`'s
    /// `hash`: the committed contracts are internally inconsistent.
    #[error("openui registry hash mismatch: library {library_hash} != version {version_hash}")]
    HashMismatch {
        library_hash: String,
        version_hash: String,
    },
    /// The registry in `library.json` no longer matches the positional
    /// prop/action orders this crate mirrors from the TypeScript schemas
    /// (see `library.rs`). Update the tables (and bump
    /// `REGISTRY_VERSION` in `library.ts` + `pnpm openui:export`) together.
    #[error("openui registry drift: {message}")]
    RegistryDrift { message: String },
}
