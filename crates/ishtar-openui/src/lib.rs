//! ISHTAR's OpenUI contract adapter (GUI-02, ADR-005): embeds the
//! TypeScript-owned registry exported to `contracts/openui/`, composes
//! the generation prompt from it, and validates backend actions and
//! complete OpenUI Lang responses server-side before persistence.
//!
//! Implements the [`GenerativeUi`] port from `ishtar-core`;
//! [`OpenUiContract::embedded`] is the production instance. Unknown
//! components/actions, schema violations, oversize input, and malformed
//! model output all come back as typed errors — never panics.
//!
//! [`GenerativeUi`]: ishtar_core::GenerativeUi

pub mod action;
pub mod error;
pub mod library;
pub mod prompt;

pub use action::MAX_ACTION_ARGS_BYTES;
pub use error::ContractError;
pub use ishtar_core::{
    ActionError, GenerativeUi, ResponseValidationError, UiContext, ValidatedAction,
    ValidatedResponse,
};
pub use library::{
    LibrarySpec, MAX_RESPONSE_BYTES, MAX_RESPONSE_DEPTH, MAX_RESPONSE_STATEMENTS, ROOT_COMPONENT,
    RegistryVersion,
};
pub use prompt::{MAX_CONTEXT_BYTES, MAX_REQUEST_BYTES, compose_prompt};

use ishtar_core::ResponseValidationError as ResponseError;
use serde_json::Value;

pub use library::OpenUiContract;

impl GenerativeUi for OpenUiContract {
    fn registry_hash(&self) -> &str {
        &self.version.hash
    }

    fn compose_prompt(&self, request: &str, context: &UiContext) -> String {
        prompt::compose_with_prompt(self.prompt, request, context)
    }

    fn validate_action_request(
        &self,
        registry_hash: &str,
        name: &str,
        args: &Value,
    ) -> Result<ValidatedAction, ActionError> {
        if registry_hash != self.version.hash {
            return Err(ActionError::VersionMismatch {
                expected: self.version.hash.clone(),
                actual: registry_hash.to_owned(),
            });
        }
        self.validate_action(name, args)
    }

    fn validate_response(&self, source: &str) -> Result<ValidatedResponse, ResponseError> {
        OpenUiContract::validate_response(self, source)
    }

    fn extract_tables(&self, source: &str) -> Vec<ishtar_core::ExtractedTable> {
        OpenUiContract::extract_tables(self, source)
    }

    fn extract_forms(&self, source: &str) -> Vec<ishtar_core::ExtractedForm> {
        OpenUiContract::extract_forms(self, source)
    }
}
