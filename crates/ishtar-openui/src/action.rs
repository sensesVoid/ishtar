//! Backend action validation (GUI-02): check an action name and args
//! against the embedded registry before any handler executes them
//! (handlers and the HTTP gateway land in GUI-04). The 64 KiB args cap
//! is also the bound for `SubmitForm.values`, an open record in the
//! registry schema.

use std::collections::BTreeMap;

use ishtar_core::{ActionError, ValidatedAction};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::library::{OpenUiContract, validate_schema};

/// Maximum serialized size of one action's args, in bytes (plan GUI-02).
pub const MAX_ACTION_ARGS_BYTES: usize = 64 * 1024;
/// Maximum nesting depth of action args. Mirrors the depth at which
/// JSON parsers already refuse input; guards the schema validator's
/// recursion on programmatically constructed values.
const MAX_ACTION_ARGS_DEPTH: usize = 64;

impl OpenUiContract {
    /// Validate an action by name, without a registry-hash check.
    pub fn validate_action(
        &self,
        name: &str,
        args: &Value,
    ) -> Result<ValidatedAction, ActionError> {
        let schema =
            self.library
                .action_params_schema(name)
                .ok_or_else(|| ActionError::Unknown {
                    name: name.to_owned(),
                })?;
        let actual_bytes = serde_json::to_vec(args)
            .map(|bytes| bytes.len())
            .unwrap_or(usize::MAX);
        if actual_bytes > MAX_ACTION_ARGS_BYTES {
            return Err(ActionError::TooLarge {
                limit_bytes: MAX_ACTION_ARGS_BYTES,
                actual_bytes,
            });
        }
        if value_depth(args) > MAX_ACTION_ARGS_DEPTH {
            return Err(ActionError::Invalid {
                path: "$".to_owned(),
                message: "action arguments are nested too deeply".to_owned(),
            });
        }
        validate_schema(self.library.raw(), schema, args, "$", 0).map_err(|issue| {
            ActionError::Invalid {
                path: issue.path,
                message: issue.message,
            }
        })?;
        Ok(ValidatedAction {
            name: name.to_owned(),
            args: canonicalize(args),
            schema_hash: schema_hash(schema),
        })
    }

    /// Validate an action call carrying the registry hash it was
    /// rendered against. A stale hash is rejected before any other
    /// check (GUI-04 maps it to `409 registry_version_mismatch`).
    pub fn validate_action_request(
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
}

/// Recursively rebuild a value with object keys in sorted order, so the
/// canonical args serialize identically regardless of input key order
/// (and regardless of `serde_json` feature unification in the build).
pub(crate) fn canonicalize(value: &Value) -> Value {
    match value {
        Value::Object(object) => {
            let sorted: BTreeMap<String, Value> = object
                .iter()
                .map(|(key, value)| (key.clone(), canonicalize(value)))
                .collect();
            let mut map = Map::new();
            for (key, value) in sorted {
                map.insert(key, value);
            }
            Value::Object(map)
        }
        Value::Array(items) => Value::Array(items.iter().map(canonicalize).collect()),
        other => other.clone(),
    }
}

/// SHA-256 of the canonical JSON of an action's params schema, rendered
/// `sha256:<hex>` like the registry hash.
fn schema_hash(schema: &Value) -> String {
    let canonical = canonicalize(schema);
    let bytes = serde_json::to_vec(&canonical).unwrap_or_default();
    let digest = Sha256::digest(&bytes);
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        hex.push_str(&format!("{byte:02x}"));
    }
    format!("sha256:{hex}")
}

/// Iterative depth of a JSON value (scalar = 0, container = 1 + deepest
/// child). Iterative so measuring a hostile value cannot itself
/// overflow the stack.
fn value_depth(value: &Value) -> usize {
    let mut deepest = 0usize;
    let mut stack: Vec<(&Value, usize)> = vec![(value, 0)];
    while let Some((current, depth)) = stack.pop() {
        deepest = deepest.max(depth);
        match current {
            Value::Array(items) => {
                for item in items {
                    stack.push((item, depth + 1));
                }
            }
            Value::Object(object) => {
                for item in object.values() {
                    stack.push((item, depth + 1));
                }
            }
            _ => {}
        }
    }
    deepest
}
