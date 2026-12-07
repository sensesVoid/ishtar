//! In-code tool registry (AGT-02): registration with JSON Schema
//! compilation, validated dispatch, descriptor timeouts, and the
//! 256 KiB output cap. The Postgres `tools` table is a projection of
//! this registry (see [`sync_registry`]); behaviour lives here.

use std::collections::BTreeMap;
use std::sync::Arc;

use ishtar_core::ports::{
    NewToolRecord, RepoError, ToolContext, ToolDescriptor, ToolError, ToolExecutor, ToolOutput,
    ToolRecord, ToolRepository,
};
use serde_json::Value;

/// Maximum serialized size of one tool result, in bytes (plan AGT-02).
pub const MAX_TOOL_OUTPUT_BYTES: usize = 256 * 1024;
/// Maximum serialized size of one tool argument object. Schemas carry
/// per-field limits; this is the outer bound that keeps a hostile
/// argument payload from reaching the validator unbounded.
pub const MAX_TOOL_ARGS_BYTES: usize = 1024 * 1024;
/// Maximum nesting depth of argument/result values (mirrors GUI-02).
const MAX_VALUE_DEPTH: usize = 64;

/// Registration failures. Distinct from execution failures: a tool
/// that cannot register must fail startup loudly, not at call time.
#[derive(Clone, Debug, thiserror::Error, PartialEq)]
pub enum RegistryError {
    #[error("duplicate tool key: {0}")]
    DuplicateKey(String),
    #[error("invalid schema for tool {tool}: {message}")]
    InvalidSchema {
        /// Tool key whose schema failed to compile.
        tool: String,
        /// Validator's (bounded) explanation.
        message: String,
    },
    #[error("invalid tool descriptor: {0}")]
    InvalidDescriptor(String),
}

impl RegistryError {
    pub fn code(&self) -> &'static str {
        match self {
            RegistryError::DuplicateKey(_) => "duplicate_tool_key",
            RegistryError::InvalidSchema { .. } => "invalid_tool_schema",
            RegistryError::InvalidDescriptor(_) => "invalid_tool_descriptor",
        }
    }
}

struct Registered {
    tool: Arc<dyn ToolExecutor>,
    input_validator: jsonschema::Validator,
    output_validator: jsonschema::Validator,
}

/// The tool registry: every built-in (and, later, plugin/MCP tools)
/// registers here at startup. Registration validates both schemas
/// before the tool is dispatchable; duplicate keys are rejected.
#[derive(Default)]
pub struct ToolRegistry {
    entries: BTreeMap<String, Registered>,
}

impl ToolRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register one executor under its descriptor key.
    pub fn register(
        &mut self,
        tool: Arc<dyn ToolExecutor>,
    ) -> Result<&ToolDescriptor, RegistryError> {
        let descriptor = tool.descriptor().clone();
        if descriptor.key.trim().is_empty() {
            return Err(RegistryError::InvalidDescriptor(
                "tool key must not be blank".to_owned(),
            ));
        }
        if self.entries.contains_key(&descriptor.key) {
            return Err(RegistryError::DuplicateKey(descriptor.key.clone()));
        }
        let input_validator = compile_schema(&descriptor.key, &descriptor.input_schema)?;
        let output_validator = compile_schema(&descriptor.key, &descriptor.output_schema)?;
        self.entries.insert(
            descriptor.key.clone(),
            Registered {
                tool,
                input_validator,
                output_validator,
            },
        );
        Ok(self.entries[&descriptor.key].tool.descriptor())
    }

    /// All registered descriptors in key order.
    pub fn list(&self) -> Vec<&ToolDescriptor> {
        self.entries
            .values()
            .map(|entry| entry.tool.descriptor())
            .collect()
    }

    /// One descriptor by key.
    pub fn find(&self, key: &str) -> Option<&ToolDescriptor> {
        self.entries.get(key).map(|entry| entry.tool.descriptor())
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Dispatch one call: input validated **before** execution,
    /// bounded by the descriptor timeout, output capped at
    /// [`MAX_TOOL_OUTPUT_BYTES`] (marked truncated) and validated
    /// against the output schema — invalid output is a tool error,
    /// never a crash, in every build profile.
    pub async fn execute(
        &self,
        key: &str,
        ctx: ToolContext,
        args: Value,
    ) -> Result<ToolOutput, ToolError> {
        let entry = self
            .entries
            .get(key)
            .ok_or_else(|| ToolError::NotFound(key.to_owned()))?;
        let descriptor = entry.tool.descriptor();

        let args_bytes = serde_json::to_vec(&args)
            .map(|bytes| bytes.len())
            .unwrap_or(usize::MAX);
        if args_bytes > MAX_TOOL_ARGS_BYTES {
            return Err(ToolError::InvalidArgs(format!(
                "arguments exceed the {MAX_TOOL_ARGS_BYTES}-byte limit"
            )));
        }
        if value_depth(&args) > MAX_VALUE_DEPTH {
            return Err(ToolError::InvalidArgs(
                "arguments are nested too deeply".to_owned(),
            ));
        }
        if let Some(problem) = first_validation_problem(&entry.input_validator, &args) {
            return Err(ToolError::InvalidArgs(problem));
        }

        let timeout = descriptor.timeout;
        let output = match tokio::time::timeout(timeout, entry.tool.execute(ctx, args)).await {
            Ok(result) => result?,
            Err(_) => {
                return Err(ToolError::Timeout {
                    timeout_ms: u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX),
                });
            }
        };

        let (value, capped) = cap_output(output.value, MAX_TOOL_OUTPUT_BYTES).ok_or_else(|| {
            ToolError::InvalidOutput(
                "output exceeds the size cap and cannot be truncated safely".to_owned(),
            )
        })?;
        if let Some(problem) = first_validation_problem(&entry.output_validator, &value) {
            return Err(ToolError::InvalidOutput(problem));
        }
        Ok(ToolOutput {
            value,
            truncated: output.truncated || capped,
        })
    }
}

fn compile_schema(tool: &str, schema: &Value) -> Result<jsonschema::Validator, RegistryError> {
    jsonschema::validator_for(schema).map_err(|error| RegistryError::InvalidSchema {
        tool: tool.to_owned(),
        message: bound_message(&error.to_string()),
    })
}

/// First validation problem as `path: kind`, bounded. The instance
/// value itself is never echoed (it can be arbitrarily large).
fn first_validation_problem(validator: &jsonschema::Validator, instance: &Value) -> Option<String> {
    let mut errors = validator.iter_errors(instance);
    errors.next().map(|error| {
        let path = error.instance_path().to_string();
        let path = if path.is_empty() {
            "$".to_owned()
        } else {
            path
        };
        bound_message(&format!("{path}: {:?}", error.kind()))
    })
}

fn bound_message(message: &str) -> String {
    const LIMIT: usize = 300;
    if message.len() <= LIMIT {
        message.to_owned()
    } else {
        let mut end = LIMIT;
        while end > 0 && !message.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}…", &message[..end])
    }
}

/// Iterative depth of a JSON value (scalar = 0, container = 1 +
/// deepest child). Iterative so measuring a hostile value cannot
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

/// Cap a serialized tool result at `limit` bytes by truncating the
/// longest strings in the tree, halving at a time. Returns the
/// (possibly shortened) value and whether anything was cut, or
/// `None` when the value cannot be brought under the limit by string
/// truncation alone (e.g. a huge array of numbers).
pub fn cap_output(value: Value, limit: usize) -> Option<(Value, bool)> {
    let serialized_len = |v: &Value| serde_json::to_vec(v).map(|b| b.len()).unwrap_or(usize::MAX);
    if serialized_len(&value) <= limit {
        return Some((value, false));
    }
    let mut value = value;
    loop {
        let current_len = serialized_len(&value);
        if current_len <= limit {
            return Some((value, true));
        }
        let longest = longest_string_mut(&mut value)?;
        let excess = current_len - limit;
        let keep = longest
            .len()
            .saturating_sub(excess + 16)
            .min(longest.len() / 2);
        if keep == 0 {
            // One giant string: keep a prefix that fits, if any does.
            let keep = longest.len().saturating_sub(excess + 16);
            if keep == 0 {
                return None;
            }
            truncate_to(longest, keep);
        } else {
            truncate_to(longest, keep);
        }
    }
}

fn truncate_to(text: &mut String, mut keep: usize) {
    if keep >= text.len() {
        return;
    }
    while keep > 0 && !text.is_char_boundary(keep) {
        keep -= 1;
    }
    text.truncate(keep);
}

/// The longest string anywhere in the tree, mutably (for capping).
fn longest_string_mut(value: &mut Value) -> Option<&mut String> {
    match value {
        Value::String(text) => Some(text),
        Value::Array(items) => items
            .iter_mut()
            .filter_map(longest_string_mut)
            .max_by_key(|text| text.len()),
        Value::Object(object) => object
            .values_mut()
            .filter_map(longest_string_mut)
            .max_by_key(|text| text.len()),
        _ => None,
    }
}

/// Upsert every registered descriptor into the Postgres projection,
/// in key order. The handler is the tool key for built-ins. Existing
/// rows keep their stored `enabled` flag and their `agent_tools`
/// assignments (the repository owns those invariants); newly inserted
/// rows take the executor's [`ToolExecutor::default_enabled`].
pub async fn sync_registry(
    repo: &dyn ToolRepository,
    registry: &ToolRegistry,
) -> Result<Vec<ToolRecord>, RepoError> {
    let mut records = Vec::with_capacity(registry.entries.len());
    for entry in registry.entries.values() {
        let descriptor = entry.tool.descriptor().clone();
        let record = repo
            .upsert(NewToolRecord {
                handler: descriptor.key.clone(),
                enabled: entry.tool.default_enabled(),
                descriptor,
            })
            .await?;
        records.push(record);
    }
    Ok(records)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn cap_output_leaves_small_values_untouched() {
        let value = json!({"a": "short"});
        let (capped, truncated) = cap_output(value.clone(), 1024).unwrap();
        assert_eq!(capped, value);
        assert!(!truncated);
    }

    #[test]
    fn cap_output_truncates_longest_string_first() {
        let value = json!({"short": "tiny", "long": "x".repeat(10_000)});
        let (capped, truncated) = cap_output(value, 256).unwrap();
        assert!(truncated);
        assert!(serde_json::to_vec(&capped).unwrap().len() <= 256);
        assert_eq!(capped["short"], "tiny");
    }

    #[test]
    fn cap_output_rejects_untruncatable_values() {
        let value = Value::Array((0..10_000).map(Value::from).collect());
        assert!(cap_output(value, 64).is_none());
    }
}
