//! EXT-03 discovery: turn an external server's advertised
//! tools/resources/prompts into bounded, secret-free registry
//! descriptors and a scrubbed capabilities snapshot.
//!
//! External tool keys are always `mcp.<server_slug>.<tool_slug>` with
//! `handler = "mcp"` and `risk = medium`; they can never collide with
//! (or impersonate) a built-in key. Discovery upserts projection
//! rows only — it never assigns a tool to any agent.

use std::time::Duration;

use ishtar_core::ports::{Risk, ToolDescriptor};
use serde_json::{Map, Value, json};

use crate::client::bound_text;
use crate::client::{DiscoveredPrompt, DiscoveredResource, DiscoveredTool};

/// Maximum serialized size of one stored input schema; larger
/// schemas degrade to a permissive object schema (honest: the
/// external contract is then not enforced locally).
pub const MAX_SCHEMA_BYTES: usize = 32 * 1024;
/// Descriptor timeout for external calls.
pub const EXTERNAL_TOOL_TIMEOUT: Duration = Duration::from_secs(60);

/// Slugify an arbitrary server/tool name into `[a-z0-9-]`, bounded.
/// Empty results fall back to `"server"`.
pub fn slugify(text: &str, max_len: usize) -> String {
    let mut out = String::new();
    let mut last_dash = false;
    for ch in text.trim().to_ascii_lowercase().chars() {
        if ch.is_ascii_lowercase() || ch.is_ascii_digit() {
            out.push(ch);
            last_dash = false;
        } else if !out.is_empty() && !last_dash {
            out.push('-');
            last_dash = true;
        }
        if out.len() >= max_len {
            break;
        }
    }
    let out = out.trim_matches('-');
    if out.is_empty() {
        "server".to_owned()
    } else {
        out.to_owned()
    }
}

/// External tool key for one remote tool on one server.
pub fn external_tool_key(server_slug: &str, remote_tool_name: &str) -> String {
    format!("mcp.{}.{}", server_slug, slugify(remote_tool_name, 64))
}

/// Recursively remove execution-token keys from a schema value
/// (case-insensitive). Other keys — including a legitimately named
/// `token` *property definition* — are schema, not values, and stay.
fn scrub_execution_token_keys(value: &Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.iter()
                .filter(|(key, _)| {
                    !key.eq_ignore_ascii_case("_execution_token")
                        && !key.eq_ignore_ascii_case("execution_token")
                })
                .map(|(key, entry)| (key.clone(), scrub_execution_token_keys(entry)))
                .collect(),
        ),
        Value::Array(items) => Value::Array(
            items
                .iter()
                .filter(|item| {
                    !matches!(item, Value::String(s) if s.eq_ignore_ascii_case("_execution_token") || s.eq_ignore_ascii_case("execution_token"))
                })
                .map(scrub_execution_token_keys)
                .collect(),
        ),
        other => other.clone(),
    }
}

/// Bound + validate one advertised input schema for local storage
/// and call-time validation. Falls back to a permissive object
/// schema when the advertised schema is oversized or does not
/// compile (the fallback is visible in the stored capabilities).
pub fn clean_input_schema(schema: &Value) -> Value {
    let scrubbed = scrub_execution_token_keys(schema);
    let object = match &scrubbed {
        Value::Object(map) => Value::Object(map.clone()),
        _ => return permissive_schema(),
    };
    if serde_json::to_vec(&object)
        .map(|b| b.len())
        .unwrap_or(usize::MAX)
        > MAX_SCHEMA_BYTES
    {
        return permissive_schema();
    }
    if jsonschema::validator_for(&object).is_err() {
        return permissive_schema();
    }
    object
}

/// Bounded, scrubbed copy of an advertised output schema for the
/// capabilities snapshot. Output validation is deliberately
/// permissive (the wrapped untrusted payload is not the raw result
/// shape), so this is stored for inspection, not enforced.
pub fn clean_output_schema(schema: Option<&Value>) -> Value {
    match schema {
        Some(value) => {
            let scrubbed = scrub_execution_token_keys(value);
            if serde_json::to_vec(&scrubbed)
                .map(|b| b.len())
                .unwrap_or(usize::MAX)
                <= MAX_SCHEMA_BYTES
            {
                scrubbed
            } else {
                json!({})
            }
        }
        None => json!({}),
    }
}

pub fn permissive_schema() -> Value {
    json!({ "type": "object", "properties": {} })
}

/// Build the registry descriptor for one discovered external tool.
pub fn descriptor_for(key: &str, remote: &DiscoveredTool, input_schema: &Value) -> ToolDescriptor {
    let name = remote
        .title
        .as_deref()
        .filter(|t| !t.trim().is_empty())
        .unwrap_or(&remote.name);
    ToolDescriptor {
        key: key.to_owned(),
        name: bound_text(name, 120),
        description: bound_text(remote.description.as_deref().unwrap_or_default(), 500),
        input_schema: input_schema.clone(),
        // Permissive by design: the gateway-exposed value is the
        // wrapped untrusted payload, never the raw external shape.
        output_schema: json!({}),
        risk: Risk::Medium,
        timeout: EXTERNAL_TOOL_TIMEOUT,
    }
}

/// Assemble the scrubbed capabilities snapshot persisted on the
/// server row and served (after the same scrubbing) by the API.
pub fn capabilities_value(
    configured_name: &str,
    peer_name: &str,
    peer_version: &str,
    tools: &[(String, DiscoveredTool, Value, Value)],
    resources: &[DiscoveredResource],
    prompts: &[DiscoveredPrompt],
) -> Value {
    let mut tool_entries = Vec::with_capacity(tools.len());
    for (key, remote, input_schema, output_schema) in tools {
        tool_entries.push(json!({
            "key": key,
            "remote_name": bound_text(&remote.name, 200),
            "title": bound_text(remote.title.as_deref().unwrap_or_default(), 200),
            "description": bound_text(
                remote.description.as_deref().unwrap_or_default(),
                500,
            ),
            "input_schema": input_schema,
            "output_schema": output_schema,
        }));
    }
    let resource_entries: Vec<Value> = resources
        .iter()
        .map(|resource| {
            json!({
                "uri": bound_text(&resource.uri, 500),
                "name": bound_text(&resource.name, 200),
                "title": bound_text(resource.title.as_deref().unwrap_or_default(), 200),
                "description": bound_text(
                    resource.description.as_deref().unwrap_or_default(),
                    500,
                ),
                "mime_type": bound_text(resource.mime_type.as_deref().unwrap_or_default(), 120),
            })
        })
        .collect();
    let prompt_entries: Vec<Value> = prompts
        .iter()
        .map(|prompt| {
            json!({
                "name": bound_text(&prompt.name, 200),
                "title": bound_text(prompt.title.as_deref().unwrap_or_default(), 200),
                "description": bound_text(
                    prompt.description.as_deref().unwrap_or_default(),
                    500,
                ),
                "arguments": prompt.arguments,
            })
        })
        .collect();
    let mut root = Map::new();
    root.insert(
        "server".to_owned(),
        json!({
            "name": bound_text(peer_name, 200),
            "version": bound_text(peer_version, 120),
            "configured_name": bound_text(configured_name, 200),
        }),
    );
    root.insert("tools".to_owned(), Value::Array(tool_entries));
    root.insert("resources".to_owned(), Value::Array(resource_entries));
    root.insert("prompts".to_owned(), Value::Array(prompt_entries));
    root.insert(
        "discovered_at".to_owned(),
        Value::String(chrono::Utc::now().to_rfc3339()),
    );
    Value::Object(root)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugify_is_safe_and_bounded() {
        assert_eq!(slugify("Fake Server!", 48), "fake-server");
        assert_eq!(slugify("  ", 48), "server");
        assert_eq!(slugify("A_B.C/D", 48), "a-b-c-d");
        assert_eq!(slugify(&"x".repeat(100), 10).len(), 10);
        assert_eq!(
            external_tool_key("fake-server", "Echo Thing"),
            "mcp.fake-server.echo-thing"
        );
    }

    #[test]
    fn schema_cleaning_strips_execution_tokens_and_falls_back() {
        let schema = json!({
            "type": "object",
            "properties": { "_execution_token": {"type": "string"}, "text": {"type": "string"} },
            "required": ["_execution_token"]
        });
        let cleaned = clean_input_schema(&schema);
        assert!(!cleaned.to_string().contains("_execution_token"));
        assert_eq!(cleaned["properties"]["text"]["type"], "string");
        // Non-object / garbage falls back permissively.
        assert_eq!(clean_input_schema(&json!(42)), permissive_schema());
        assert_eq!(
            clean_input_schema(&json!({"type": "nonsense"})),
            permissive_schema()
        );
    }
}
