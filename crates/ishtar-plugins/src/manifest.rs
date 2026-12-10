//! Plugin manifest validation (EXT-04).
//!
//! A manifest is an exact-shape JSON object:
//!
//! ```json
//! {
//!   "id": "com.example.csv-tools", "version": "0.1.0",
//!   "name": "CSV Tools", "description": "...",
//!   "runtime": "wasm", "entry": "plugin.wasm",
//!   "capabilities": ["tools"],
//!   "permissions": { "filesystem": "none", "network": "none" },
//!   "tools": [{ "key": "csv.summarize",
//!               "input_schema": {}, "output_schema": {} }],
//!   "config_schema": {}
//! }
//! ```
//!
//! The validator is deliberately fail-closed: unknown keys,
//! widened permissions, reserved/protected/secret keys
//! (`approve_always`, `_execution_token`/`execution_token`,
//! secret-valued keys), high/critical self-declared risk,
//! external-message tool keys, uncompilable or oversized schemas,
//! and over-long generated keys are all rejected before anything
//! is persisted or copied.

use serde_json::{Map, Value};

use crate::{PluginError, bound};
use ishtar_core::services::{is_secret_config_key, suspected_secret_class};

/// Maximum serialized manifest size accepted from a bundle.
pub const MAX_MANIFEST_BYTES: usize = 1024 * 1024;
/// Maximum declared tools per plugin.
pub const MAX_TOOLS: usize = 32;
/// Maximum serialized size of one input/output/config schema.
pub const MAX_SCHEMA_BYTES: usize = 32 * 1024;
/// Maximum length of a generated plugin tool key.
pub const MAX_GENERATED_KEY_LEN: usize = 120;

const TOP_LEVEL_KEYS: &[&str] = &[
    "id",
    "version",
    "name",
    "description",
    "runtime",
    "entry",
    "capabilities",
    "permissions",
    "tools",
    "config_schema",
    "risk",
];

const TOOL_KEYS: &[&str] = &[
    "key",
    "name",
    "description",
    "input_schema",
    "output_schema",
    "risk",
];

/// Keys that may never appear anywhere in a manifest (case-
/// insensitive), apart from the strictly validated top-level
/// `permissions` object itself.
const FORBIDDEN_KEYS: &[&str] = &[
    "approve_always",
    "approve_once",
    "_execution_token",
    "execution_token",
    "permission",
    "permissions",
];

/// Dot-segments a plugin tool key may never use: built-in
/// namespaces it could impersonate, approval/permission machinery,
/// and messaging services (external messages are never granted to
/// plugins in EXT-04).
const RESERVED_SEGMENTS: &[&str] = &[
    "shell",
    "memory",
    "filesystem",
    "approval",
    "approvals",
    "permission",
    "permissions",
    "mcp",
    "plugin",
    "web",
    "external",
    "slack",
    "discord",
    "telegram",
    "email",
    "mail",
    "sms",
    "whatsapp",
    "messenger",
    "webhook",
    "webhooks",
    "twitter",
];

/// Legacy external-message substrings (mirrors the hard
/// prohibition list in `ishtar-core`'s permission engine).
const EXTERNAL_MESSAGE_KEYS: &[&str] = &[
    "message.send",
    "messages.send",
    "email.send",
    "mail.send",
    "slack.send",
    "slack.post",
    "discord.send",
    "telegram.send",
    "twitter.post",
    "x.post",
    "webhook.send",
    "notification.send",
    "sms.send",
    "external.message",
];

/// One declared plugin tool (before registry projection).
#[derive(Clone, Debug, PartialEq)]
pub struct PluginToolDecl {
    /// Declared key, e.g. `csv.summarize`.
    pub key: String,
    /// Display name (defaults to the key).
    pub name: String,
    /// Description (defaults to the plugin description).
    pub description: String,
    pub input_schema: Value,
    pub output_schema: Value,
}

/// A validated plugin manifest.
#[derive(Clone, Debug, PartialEq)]
pub struct PluginManifest {
    pub id: String,
    pub version: String,
    pub name: String,
    pub description: String,
    pub tools: Vec<PluginToolDecl>,
    pub config_schema: Value,
    /// The validated manifest as presented (secret-free by
    /// construction; stored verbatim).
    pub raw: Value,
}

fn invalid(message: impl Into<String>) -> PluginError {
    PluginError::validation(bound(&message.into()))
}

/// Parse and validate one manifest JSON value.
pub fn parse_manifest(value: &Value) -> Result<PluginManifest, PluginError> {
    let object = value
        .as_object()
        .ok_or_else(|| invalid("manifest must be a JSON object"))?;

    for key in object.keys() {
        if !TOP_LEVEL_KEYS.contains(&key.as_str()) {
            return Err(invalid(format!("manifest key {key:?} is not allowed")));
        }
    }

    let id = required_string(object, "id")?;
    validate_plugin_id(&id)?;
    let version = required_string(object, "version")?;
    validate_semver(&version)?;
    let name = required_string(object, "name")?;
    validate_bounded_text(&name, "name", 120, true)?;
    let description = required_string_allow_empty(object, "description")?;
    validate_bounded_text(&description, "description", 1000, false)?;

    let runtime = required_string(object, "runtime")?;
    if runtime != "wasm" {
        return Err(invalid("manifest.runtime must be \"wasm\""));
    }
    let entry = required_string(object, "entry")?;
    if entry != "plugin.wasm" {
        return Err(invalid(
            "manifest.entry must be \"plugin.wasm\" (no paths, traversal, or other files)",
        ));
    }

    let capabilities = object
        .get("capabilities")
        .ok_or_else(|| invalid("manifest.capabilities is required"))?;
    let caps: Vec<&str> = match capabilities.as_array() {
        Some(items) => items
            .iter()
            .map(|item| item.as_str().unwrap_or_default())
            .collect(),
        None => return Err(invalid("manifest.capabilities must be an array")),
    };
    if caps != ["tools"] {
        return Err(invalid(
            "manifest.capabilities must be exactly [\"tools\"]; memory/network/filesystem/shell/mcp/plugin/approval/permission capabilities are not granted",
        ));
    }

    validate_permissions(object)?;

    if let Some(risk) = object.get("risk") {
        validate_declared_risk(risk, "manifest.risk")?;
    }

    let tools = parse_tools(object)?;
    let config_schema = object
        .get("config_schema")
        .ok_or_else(|| invalid("manifest.config_schema is required"))?
        .clone();
    validate_schema(&config_schema, "manifest.config_schema")?;

    // Recursive secret/self-grant sweep over the whole document
    // (the top-level permissions object was validated strictly
    // above and is exempt from the `permissions` key ban).
    scan_forbidden(value, true)?;

    // Generated keys: bounded + unique (slug collisions count).
    let mut generated: Vec<String> = Vec::with_capacity(tools.len());
    for tool in &tools {
        let key = generated_tool_key(&id, &tool.key);
        if key.chars().count() > MAX_GENERATED_KEY_LEN {
            return Err(invalid(format!(
                "generated tool key for {:?} exceeds {MAX_GENERATED_KEY_LEN} characters",
                tool.key
            )));
        }
        if generated.contains(&key) {
            return Err(invalid(format!(
                "tools generate a duplicate tool key {key:?}"
            )));
        }
        generated.push(key);
    }

    Ok(PluginManifest {
        id,
        version,
        name,
        description: description.trim().to_owned(),
        tools,
        config_schema,
        raw: value.clone(),
    })
}

fn required_string(object: &Map<String, Value>, field: &str) -> Result<String, PluginError> {
    match object.get(field) {
        Some(Value::String(text)) if !text.trim().is_empty() => Ok(text.clone()),
        Some(Value::String(_)) => Err(invalid(format!("manifest.{field} must not be blank"))),
        Some(_) => Err(invalid(format!("manifest.{field} must be a string"))),
        None => Err(invalid(format!("manifest.{field} is required"))),
    }
}

fn required_string_allow_empty(
    object: &Map<String, Value>,
    field: &str,
) -> Result<String, PluginError> {
    match object.get(field) {
        Some(Value::String(text)) => Ok(text.clone()),
        Some(_) => Err(invalid(format!("manifest.{field} must be a string"))),
        None => Err(invalid(format!("manifest.{field} is required"))),
    }
}

fn validate_bounded_text(
    text: &str,
    field: &str,
    max_chars: usize,
    non_blank: bool,
) -> Result<(), PluginError> {
    if text.chars().count() > max_chars {
        return Err(invalid(format!(
            "manifest.{field} exceeds {max_chars} characters"
        )));
    }
    if text.chars().any(|c| c.is_control()) {
        return Err(invalid(format!(
            "manifest.{field} contains control characters"
        )));
    }
    if non_blank && text.trim().is_empty() {
        return Err(invalid(format!("manifest.{field} must not be blank")));
    }
    Ok(())
}

/// `[a-z0-9]([a-z0-9.-]*[a-z0-9])?`, no `..`, max 120 chars.
fn validate_plugin_id(id: &str) -> Result<(), PluginError> {
    let invalid_id = || invalid(format!("manifest.id {id:?} is not a safe plugin key"));
    if id.is_empty() || id.chars().count() > 120 || id.contains("..") {
        return Err(invalid_id());
    }
    let first = id.chars().next().unwrap_or_default();
    let last = id.chars().last().unwrap_or_default();
    let alnum = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit();
    if !alnum(first) || !alnum(last) {
        return Err(invalid_id());
    }
    if !id.chars().all(|c| alnum(c) || c == '.' || c == '-') {
        return Err(invalid_id());
    }
    Ok(())
}

/// Strict `major.minor.patch` with optional `-prerelease`/`+build`
/// (dot-separated `[0-9A-Za-z-]` identifiers; numeric identifiers
/// carry no leading zeros).
fn validate_semver(version: &str) -> Result<(), PluginError> {
    let invalid_semver = || invalid(format!("manifest.version {version:?} is not strict semver"));
    let (core_and_pre, _build) = match version.split_once('+') {
        Some((left, build)) => {
            if build.is_empty() || !valid_ident_list(build, false) {
                return Err(invalid_semver());
            }
            (left, Some(build))
        }
        None => (version, None),
    };
    let (core, _pre) = match core_and_pre.split_once('-') {
        Some((left, pre)) => {
            if pre.is_empty() || !valid_ident_list(pre, true) {
                return Err(invalid_semver());
            }
            (left, Some(pre))
        }
        None => (core_and_pre, None),
    };
    let parts: Vec<&str> = core.split('.').collect();
    if parts.len() != 3 {
        return Err(invalid_semver());
    }
    for part in parts {
        if part.is_empty()
            || !part.bytes().all(|b| b.is_ascii_digit())
            || (part.len() > 1 && part.starts_with('0'))
            || part.parse::<u64>().is_err()
        {
            return Err(invalid_semver());
        }
    }
    Ok(())
}

fn valid_ident_list(list: &str, numeric_no_leading_zero: bool) -> bool {
    !list.is_empty()
        && list.split('.').all(|ident| {
            !ident.is_empty()
                && ident
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
                && !(numeric_no_leading_zero
                    && ident.bytes().all(|b| b.is_ascii_digit())
                    && ident.len() > 1
                    && ident.starts_with('0'))
        })
}

fn validate_permissions(object: &Map<String, Value>) -> Result<(), PluginError> {
    let permissions = object
        .get("permissions")
        .ok_or_else(|| invalid("manifest.permissions is required"))?;
    let perms = permissions
        .as_object()
        .ok_or_else(|| invalid("manifest.permissions must be an object"))?;
    for key in perms.keys() {
        if key != "filesystem" && key != "network" {
            return Err(invalid(format!(
                "manifest.permissions key {key:?} is not allowed; plugins receive no permissions"
            )));
        }
    }
    for field in ["filesystem", "network"] {
        match perms.get(field) {
            Some(Value::String(level)) if level == "none" => {}
            _ => {
                return Err(invalid(format!(
                    "manifest.permissions.{field} must be \"none\""
                )));
            }
        }
    }
    Ok(())
}

fn validate_declared_risk(value: &Value, field: &str) -> Result<(), PluginError> {
    match value.as_str() {
        Some("medium") => Ok(()),
        _ => Err(invalid(format!(
            "{field} must be \"medium\" when declared; plugins cannot self-declare low/high/critical risk"
        ))),
    }
}

fn parse_tools(object: &Map<String, Value>) -> Result<Vec<PluginToolDecl>, PluginError> {
    let raw_tools = object
        .get("tools")
        .ok_or_else(|| invalid("manifest.tools is required"))?;
    let items = raw_tools
        .as_array()
        .ok_or_else(|| invalid("manifest.tools must be an array"))?;
    if items.is_empty() {
        return Err(invalid("manifest.tools must declare at least one tool"));
    }
    if items.len() > MAX_TOOLS {
        return Err(invalid(format!(
            "manifest.tools declares {} tools; maximum is {MAX_TOOLS}",
            items.len()
        )));
    }
    let mut out = Vec::with_capacity(items.len());
    let mut seen: Vec<String> = Vec::new();
    for (index, item) in items.iter().enumerate() {
        let tool = item
            .as_object()
            .ok_or_else(|| invalid(format!("manifest.tools[{index}] must be an object")))?;
        for key in tool.keys() {
            if !TOOL_KEYS.contains(&key.as_str()) {
                return Err(invalid(format!(
                    "manifest.tools[{index}] key {key:?} is not allowed"
                )));
            }
        }
        let key = match tool.get("key") {
            Some(Value::String(text)) => text.clone(),
            _ => {
                return Err(invalid(format!(
                    "manifest.tools[{index}].key must be a string"
                )));
            }
        };
        validate_tool_key(&key)?;
        if seen.contains(&key) {
            return Err(invalid(format!("duplicate tool key {key:?}")));
        }
        seen.push(key.clone());
        if let Some(risk) = tool.get("risk") {
            validate_declared_risk(risk, &format!("manifest.tools[{index}].risk"))?;
        }
        let name = match tool.get("name") {
            Some(Value::String(text)) => {
                validate_bounded_text(text, &format!("tools[{index}].name"), 120, true)?;
                text.trim().to_owned()
            }
            Some(_) => {
                return Err(invalid(format!(
                    "manifest.tools[{index}].name must be a string"
                )));
            }
            None => key.clone(),
        };
        let description = match tool.get("description") {
            Some(Value::String(text)) => {
                validate_bounded_text(text, &format!("tools[{index}].description"), 1000, false)?;
                text.clone()
            }
            Some(_) => {
                return Err(invalid(format!(
                    "manifest.tools[{index}].description must be a string"
                )));
            }
            None => String::new(),
        };
        let input_schema = tool
            .get("input_schema")
            .ok_or_else(|| invalid(format!("manifest.tools[{index}].input_schema is required")))?
            .clone();
        validate_schema(
            &input_schema,
            &format!("manifest.tools[{index}].input_schema"),
        )?;
        let output_schema = tool
            .get("output_schema")
            .ok_or_else(|| invalid(format!("manifest.tools[{index}].output_schema is required")))?
            .clone();
        validate_schema(
            &output_schema,
            &format!("manifest.tools[{index}].output_schema"),
        )?;
        out.push(PluginToolDecl {
            key,
            name,
            description,
            input_schema,
            output_schema,
        });
    }
    Ok(out)
}

/// Safe tool key: dot-separated `[a-z0-9]([a-z0-9-]*[a-z0-9])?`
/// segments, max 120 chars, no reserved segments, no
/// external-message shape.
fn validate_tool_key(key: &str) -> Result<(), PluginError> {
    let invalid_key = || invalid(format!("tool key {key:?} is not a safe plugin tool key"));
    if key.is_empty() || key.chars().count() > 120 {
        return Err(invalid_key());
    }
    let lower = key.to_ascii_lowercase();
    if EXTERNAL_MESSAGE_KEYS.iter().any(|k| lower.contains(k))
        || lower.starts_with("message.send")
        || lower.starts_with("email.")
        || lower.starts_with("slack.")
        || lower.starts_with("discord.")
        || lower.starts_with("telegram.")
    {
        return Err(invalid(format!(
            "tool key {key:?} names an external message; plugins cannot send external messages"
        )));
    }
    for segment in key.split('.') {
        if segment.is_empty() {
            return Err(invalid_key());
        }
        let alnum = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit();
        let first = segment.chars().next().unwrap_or_default();
        let last = segment.chars().last().unwrap_or_default();
        if !alnum(first) || !alnum(last) || !segment.chars().all(|c| alnum(c) || c == '-') {
            return Err(invalid_key());
        }
        if RESERVED_SEGMENTS.contains(&segment) {
            return Err(invalid(format!(
                "tool key {key:?} uses reserved segment {segment:?}"
            )));
        }
        // Grant/install machinery by prefix (`grant-all`, `install-x`).
        if segment.starts_with("grant") || segment.starts_with("install") {
            return Err(invalid(format!(
                "tool key {key:?} names permission/install machinery"
            )));
        }
    }
    Ok(())
}

/// One JSON Schema document: object, bounded, compilable, and
/// free of secret/execution-token keys or values.
fn validate_schema(schema: &Value, field: &str) -> Result<(), PluginError> {
    if !schema.is_object() {
        return Err(invalid(format!("{field} must be a JSON Schema object")));
    }
    let size = serde_json::to_vec(schema)
        .map(|b| b.len())
        .unwrap_or(usize::MAX);
    if size > MAX_SCHEMA_BYTES {
        return Err(invalid(format!(
            "{field} exceeds the {MAX_SCHEMA_BYTES}-byte schema limit"
        )));
    }
    jsonschema_validator(schema)
        .map_err(|_| invalid(format!("{field} is not a compilable JSON Schema")))?;
    scan_schema_secrets(schema, field)?;
    Ok(())
}

/// Compile one JSON Schema (used for manifest schemas and for
/// operator config validation).
pub fn jsonschema_validator(schema: &Value) -> Result<jsonschema::Validator, PluginError> {
    jsonschema::validator_for(schema).map_err(|error| {
        PluginError::validation(format!(
            "invalid JSON Schema: {}",
            bound(&error.to_string())
        ))
    })
}

/// Reject secret-valued keys and execution-token references
/// anywhere inside a schema/config-shaped value.
fn scan_schema_secrets(value: &Value, field: &str) -> Result<(), PluginError> {
    match value {
        Value::Object(map) => {
            for (key, entry) in map {
                let lower = key.trim().to_ascii_lowercase();
                if is_secret_config_key(key) || lower == "approve_always" || lower == "approve_once"
                {
                    return Err(invalid(format!("{field} contains forbidden key {key:?}")));
                }
                scan_schema_secrets(entry, field)?;
            }
            Ok(())
        }
        Value::Array(items) => {
            for item in items {
                if let Value::String(text) = item {
                    let lower = text.trim().to_ascii_lowercase();
                    if lower == "_execution_token" || lower == "execution_token" {
                        return Err(invalid(format!("{field} references an execution token")));
                    }
                }
                scan_schema_secrets(item, field)?;
            }
            Ok(())
        }
        Value::String(text) => {
            let lower = text.trim().to_ascii_lowercase();
            if lower == "_execution_token" || lower == "execution_token" {
                return Err(invalid(format!("{field} references an execution token")));
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// Recursive whole-manifest sweep: forbidden control keys,
/// secret-valued keys (outside the validated top-level
/// `permissions` object), and secret-shaped string values.
fn scan_forbidden(value: &Value, top_level: bool) -> Result<(), PluginError> {
    match value {
        Value::Object(map) => {
            for (key, entry) in map {
                let lower = key.trim().to_ascii_lowercase();
                let is_root_permissions = top_level && lower == "permissions";
                if !is_root_permissions {
                    if FORBIDDEN_KEYS.contains(&lower.as_str()) {
                        return Err(invalid(format!("manifest contains forbidden key {key:?}")));
                    }
                    if is_secret_config_key(key) {
                        return Err(invalid(format!("manifest contains forbidden key {key:?}")));
                    }
                }
                if is_root_permissions {
                    // Already strictly validated; values are the
                    // literal "none" strings only.
                    continue;
                }
                scan_forbidden(entry, false)?;
            }
            Ok(())
        }
        Value::Array(items) => {
            for item in items {
                scan_forbidden(item, false)?;
            }
            Ok(())
        }
        Value::String(text) => {
            if suspected_secret_class(text).is_some() {
                return Err(invalid("manifest contains a secret-shaped value"));
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// Slugify an arbitrary plugin/tool identifier into `[a-z0-9-]`,
/// bounded. Empty results fall back to `"plugin"`.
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
        "plugin".to_owned()
    } else {
        out.to_owned()
    }
}

/// Registry key for one plugin tool:
/// `plugin.<slug(plugin id)>.<slug(tool key)>`. The `plugin.`
/// prefix makes collisions with built-in/MCP keys impossible;
/// length/uniqueness are enforced at parse time.
pub fn generated_tool_key(plugin_id: &str, tool_key: &str) -> String {
    // Full-length slugs (no silent truncation): the 120-char
    // generated-key bound is enforced at parse time instead.
    format!(
        "plugin.{}.{}",
        slugify(plugin_id, 120),
        slugify(tool_key, 120)
    )
}

/// First validation problem of `instance` against `validator` as
/// `path: kind`, bounded (the instance value is never echoed).
pub fn first_validation_problem(
    validator: &jsonschema::Validator,
    instance: &Value,
) -> Option<String> {
    let mut errors = validator.iter_errors(instance);
    errors.next().map(|error| {
        let path = error.instance_path().to_string();
        let path = if path.is_empty() {
            "$".to_owned()
        } else {
            path
        };
        bound(&format!("{path}: {:?}", error.kind()))
    })
}
