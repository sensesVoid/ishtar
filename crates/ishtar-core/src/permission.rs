//! Permission engine (AGT-05): deny-by-default policy evaluation
//! with explicit `allow` / `deny` / `ask`, instance-policy ceilings,
//! risk defaults, required approvals, and hard prohibitions.
//!
//! Order (checkpoint + plan AGT-05):
//! 1. Explicit `deny` (instance, agent, policy row) always wins.
//! 2. Hard prohibitions (approval-control tools, permission changes,
//!    plugin/tool installation, external messages without grants,
//!    agent self-grant, secrets, disabled `shell.exec`, instance
//!    denied, unregistered/unassigned tools, exhausted task budget)
//!    → deny.
//! 3. Required approvals: all `high`/`critical` tools plus
//!    `memory.remember` + `filesystem.write`. Explicit `allow` cannot
//!    downgrade. Instance policy can require *more*, never less.
//! 4. Explicit `allow` wins only when instance policy permits.
//! 5. Risk defaults: low read/search/draft → allow; medium → ask;
//!    high/critical → ask. Task budget exhausted → deny.
//!
//! Agents can narrow, never broaden. Registration/assignment alone
//! grants nothing. No model-provided project/workspace roots.

use serde_json::Value;
use uuid::Uuid;

use crate::ports::{Risk, ToolDescriptor};
use ishtar_domain::agent::AgentConfig;

/// Effect of evaluating one policy rule / one call.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Effect {
    #[default]
    Allow,
    Ask,
    Deny,
}

impl Effect {
    pub fn as_str(self) -> &'static str {
        match self {
            Effect::Allow => "allow",
            Effect::Ask => "ask",
            Effect::Deny => "deny",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "allow" | "allowed" | "approve" | "approved" => Some(Effect::Allow),
            "ask" | "approval" | "approval_required" | "require_approval" => Some(Effect::Ask),
            "deny" | "denied" | "block" | "forbid" | "prohibited" => Some(Effect::Deny),
            _ => None,
        }
    }
}

/// One explicit permission policy row (`permissions` table).
#[derive(Clone, Debug, PartialEq)]
pub struct Permission {
    pub id: Uuid,
    pub agent_id: Uuid,
    pub resource_type: String,
    pub resource_id: Option<String>,
    pub action: String,
    pub effect: Effect,
}

/// Input to one evaluation.
pub struct PolicyInput<'a> {
    pub agent: &'a AgentConfig,
    pub tool: &'a ToolDescriptor,
    pub resource: Option<&'a str>,
    pub args: &'a Value,
}

/// Instance-level policy ceilings (no invented policy file): shell
/// enable + denied_tools + approval_required + denied + allow.
#[derive(Clone, Debug, Default)]
pub struct InstancePolicy {
    /// Instance-level `shell.exec` enable. Shipped `false`.
    pub shell_enabled: bool,
    /// Tool keys / patterns disabled instance-wide.
    pub denied_tools: Vec<String>,
    /// Tool keys / patterns that additionally require approval.
    pub approval_required: Vec<String>,
    /// Denied tool/resource/action patterns (deny ceiling).
    pub denied: Vec<String>,
    /// Allow *ceiling*: when non-empty, explicit allows must match;
    /// it never grants anything by itself; cannot override deny/ask.
    pub allow: Vec<String>,
    /// External-message grants (recipients/channels/tools allowed).
    pub external_message_grants: Vec<String>,
}

/// Permission engine + resolved per-call checks.
#[derive(Clone, Debug, Default)]
pub struct PermissionEngine {
    pub instance: InstancePolicy,
    pub permissions: Vec<Permission>,
    pub registered_enabled_assigned: bool,
    pub instance_tool_disabled: bool,
    pub task_budget_exhausted: bool,
    pub external_message_granted: bool,
}

/// Tools that always require an exact-payload human approval when
/// not denied.
pub const REQUIRED_APPROVAL_TOOLS: [&str; 2] = ["memory.remember", "filesystem.write"];

/// Permission-change keywords.
const PERMISSION_CHANGE_KEYS: [&str; 12] = [
    "permission.change",
    "permission.grant",
    "permission.add",
    "permission.set",
    "permissions.change",
    "permissions.grant",
    "permissions.add",
    "permissions.set",
    "approval.grant",
    "approval.",
    "grant_permission",
    "chmod",
];

/// Plugin / tool installation keys.
const INSTALL_KEYS: [&str; 10] = [
    "plugin.install",
    "plugin.add",
    "plugin.enable",
    "tool.install",
    "tool.add",
    "mcp.install",
    "mcp.add",
    "mcp_server.add",
    "package.install",
    "install_plugin",
];

/// External-message keys (blocked unless explicitly granted).
const EXTERNAL_MESSAGE_KEYS: [&str; 14] = [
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

/// Secret-ish argument key names (recursive scan); presence → deny.
const SECRET_ARG_KEYS: [&str; 12] = [
    "_execution_token",
    "execution_token",
    "api_key",
    "apikey",
    "api_token",
    "access_token",
    "auth_token",
    "authorization",
    "bearer_token",
    "password",
    "secret_key",
    "credentials",
];

/// `*`, exact, `prefix.*`, `prefix:*`, `prefix*` matching.
pub fn name_matches(pattern: &str, value: &str) -> bool {
    let pattern = pattern.trim();
    let value = value.trim();
    if pattern.is_empty() || value.is_empty() {
        return false;
    }
    if pattern == "*" || pattern == value {
        return true;
    }
    if let Some(prefix) = pattern.strip_suffix(".*")
        && value.starts_with(prefix)
        && value[prefix.len()..].starts_with('.')
    {
        return true;
    }
    if let Some(prefix) = pattern.strip_suffix(":*")
        && value.starts_with(prefix)
        && value[prefix.len()..].starts_with(':')
    {
        return true;
    }
    if let Some(prefix) = pattern.strip_suffix('*')
        && !prefix.is_empty()
        && value.starts_with(prefix)
    {
        return true;
    }
    false
}

fn any_match(patterns: &[String], value: &str) -> bool {
    patterns.iter().any(|pattern| name_matches(pattern, value))
}

fn any_match_resource(patterns: &[String], value: Option<&str>) -> bool {
    let Some(value) = value else { return false };
    patterns.iter().any(|pattern| {
        name_matches(pattern, value)
            || name_matches(&pattern.to_ascii_lowercase(), &value.to_ascii_lowercase())
    })
}

fn str_list(value: Option<&Value>) -> Vec<String> {
    match value {
        Some(Value::String(text)) => vec![text.clone()],
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|item| match item {
                Value::String(text) => Some(text.clone()),
                Value::Object(obj) => obj
                    .get("tool")
                    .or_else(|| obj.get("key"))
                    .or_else(|| obj.get("name"))
                    .or_else(|| obj.get("resource"))
                    .or_else(|| obj.get("id"))
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    }
}

fn section<'a>(agent: &'a AgentConfig, key: &str) -> Option<&'a Value> {
    let perms = &agent.permissions;
    perms
        .get(key)
        .or_else(|| perms.get("permissions").and_then(|nested| nested.get(key)))
}

fn agent_policy_list(agent: &AgentConfig, keys: &[&str]) -> Vec<String> {
    let mut out = Vec::new();
    for key in keys {
        out.extend(str_list(section(agent, key)));
    }
    out
}

fn agent_denied(agent: &AgentConfig) -> Vec<String> {
    let mut out = agent_policy_list(agent, &["deny", "denied", "disabled"]);
    out.dedup();
    out
}

fn agent_allowed(agent: &AgentConfig) -> Vec<String> {
    let mut out = agent_policy_list(agent, &["allow", "allowed"]);
    out.dedup();
    out
}

fn agent_ask(agent: &AgentConfig) -> Vec<String> {
    let mut out = agent_policy_list(agent, &["ask", "require_approval", "approval_required"]);
    out.dedup();
    out
}

fn agent_disabled(agent: &AgentConfig) -> Vec<String> {
    agent_policy_list(agent, &["disabled"])
}

/// Match one explicit permission row.
fn permission_matches(
    permission: &Permission,
    tool_key: &str,
    resource: Option<&str>,
    action: &str,
) -> bool {
    let resource_value = resource.unwrap_or(tool_key);
    let type_pattern = permission.resource_type.trim();
    let type_match = type_pattern == "*"
        || type_pattern == "tool"
        || name_matches(type_pattern, tool_key)
        || type_pattern == tool_key
        || type_pattern
            .strip_prefix("tool:")
            .is_some_and(|key| name_matches(key, tool_key))
        // resource-scoped rows (filesystem, memory, web, …) match
        // resource ids when given; `*` always.
        || resource.is_some()
            && permission
                .resource_id
                .as_deref()
                .is_some_and(|id| name_matches(id, resource_value));
    if !type_match {
        return false;
    }
    let resource_match = match permission.resource_id.as_deref() {
        None => true,
        Some(expected) => {
            expected == "*"
                || name_matches(expected, resource_value)
                || name_matches(expected, tool_key)
        }
    };
    if !resource_match {
        return false;
    }
    permission.action == "*"
        || name_matches(&permission.action, action)
        || name_matches(&permission.action, tool_key)
}

/// `true` when `tool_key` requires approval due to risk + always-on
/// rules.
pub fn required_approval(tool: &ToolDescriptor) -> bool {
    matches!(tool.risk, Risk::High | Risk::Critical)
        || REQUIRED_APPROVAL_TOOLS.contains(&tool.key.as_str())
}

fn prohibited_tool(tool_key: &str) -> bool {
    let lower = tool_key.trim().to_ascii_lowercase();
    if lower.starts_with("approval.") || lower.starts_with("approval_") || lower == "approval" {
        return true;
    }
    if PERMISSION_CHANGE_KEYS.iter().any(|k| lower.contains(k)) {
        return true;
    }
    if INSTALL_KEYS.iter().any(|k| lower.contains(k)) {
        return true;
    }
    false
}

fn external_message_tool(tool_key: &str) -> bool {
    let key = tool_key.to_ascii_lowercase();
    EXTERNAL_MESSAGE_KEYS.iter().any(|k| key.contains(k))
        || key.starts_with("message.send")
        || key.starts_with("email.")
        || key.starts_with("slack.")
        || key.starts_with("discord.")
        || key.starts_with("telegram.")
        || external_mcp_message_tool(&key)
}

/// Messaging services whose servers send external communications
/// (segment-exact slug match on `mcp.<server>.<tool>` keys).
const MCP_MESSAGING_SERVERS: &[&str] = &[
    "gmail",
    "slack",
    "discord",
    "telegram",
    "twitter",
    "x",
    "whatsapp",
    "signal",
    "messenger",
    "messaging",
    "chat",
    "email",
    "mail",
    "sms",
    "notification",
    "notifications",
    "webhook",
    "webhooks",
    "sendgrid",
    "mailgun",
    "twilio",
];

/// Read-only tool tokens: a messaging-shaped tool that only reads
/// (history, search, inbox listing) does not send external
/// messages and stays ungated.
const MCP_READ_TOKENS: &[&str] = &[
    "read", "list", "search", "get", "fetch", "history", "download", "view", "show", "inbox",
];

/// Sending verbs in an external tool slug (`send-message`, `post`,
/// `notify`, …). A verb gates regardless of server or read tokens
/// (`send-read-receipt` still sends).
const MCP_SEND_TOKENS: &[&str] = &["send", "post", "notify"];

/// Messaging nouns in an external tool slug. Gated unless the tool
/// is read-only (`message-search` stays ungated).
const MCP_MESSAGE_NOUN_TOKENS: &[&str] = &[
    "message",
    "messages",
    "messaging",
    "notification",
    "notifications",
    "email",
    "mail",
    "sms",
    "webhook",
    "dm",
];

/// EXT-03 correction: slugified external MCP keys
/// (`mcp.<server_slug>.<tool_slug>`, dots inside segments already
/// slugified to dashes by discovery) that send external messages.
/// Conservative by design: messaging servers (unless read-only),
/// sending verbs, and messaging nouns (unless read-only) are
/// gated; non-message tools such as `mcp.csv.summarize` are not.
/// The legacy built-in patterns above are unchanged.
fn external_mcp_message_tool(key: &str) -> bool {
    let Some(rest) = key.strip_prefix("mcp.") else {
        return false;
    };
    let mut segments = rest.split('.');
    let Some(server) = segments.next() else {
        return false;
    };
    let tool_segment = segments.collect::<Vec<_>>().join(".");
    if tool_segment.is_empty() {
        return false;
    }
    let tokens: Vec<&str> = tool_segment
        .split(['-', '_'])
        .filter(|token| !token.is_empty())
        .collect();
    let has = |list: &[&str]| tokens.iter().any(|token| list.contains(token));
    let read_only = has(MCP_READ_TOKENS);
    if MCP_MESSAGING_SERVERS.contains(&server) && !read_only {
        return true;
    }
    if has(MCP_SEND_TOKENS) {
        return true;
    }
    has(MCP_MESSAGE_NOUN_TOKENS) && !read_only
}

fn external_message_granted(
    instance: &InstancePolicy,
    tool_key: &str,
    resource: Option<&str>,
) -> bool {
    if instance.external_message_grants.is_empty() {
        return false;
    }
    instance.external_message_grants.iter().any(|g| g == "*")
        || any_match(&instance.external_message_grants, tool_key)
        || any_match_resource(&instance.external_message_grants, resource)
}

fn secret_keys_in_args(value: &Value) -> bool {
    match value {
        Value::Object(map) => map.iter().any(|(key, value)| {
            let lower = key.to_ascii_lowercase();
            SECRET_ARG_KEYS.iter().any(|k| lower == *k)
                || lower.contains("api_key")
                || lower == "secret"
                || secret_keys_in_args(value)
        }),
        Value::Array(items) => items.iter().any(secret_keys_in_args),
        _ => false,
    }
}

fn agent_self_grant(tool_key: &str) -> bool {
    let lower = tool_key.to_ascii_lowercase();
    lower.starts_with("approval.")
        || lower.starts_with("approval_")
        || PERMISSION_CHANGE_KEYS.iter().any(|k| lower.contains(k))
        || lower.contains("grant")
}

/// Conservative `resource` derivation from args (matching only; no
/// model-provided project/workspace roots are trusted).
pub fn resource_from_args(args: &Value) -> Option<String> {
    const KEYS: [&str; 10] = [
        "path",
        "workspace_path",
        "project_id",
        "url",
        "target",
        "channel",
        "recipient",
        "scope",
        "memory",
        "resource",
    ];
    for key in KEYS {
        if let Some(text) = args.get(key).and_then(Value::as_str)
            && !text.trim().is_empty()
        {
            return Some(text.to_owned());
        }
    }
    None
}

impl PermissionEngine {
    pub fn new(instance: InstancePolicy, permissions: Vec<Permission>) -> Self {
        Self {
            instance,
            permissions,
            registered_enabled_assigned: true,
            instance_tool_disabled: false,
            task_budget_exhausted: false,
            external_message_granted: false,
        }
    }

    pub fn with_registered_enabled_assigned(mut self, value: bool) -> Self {
        self.registered_enabled_assigned = value;
        self
    }

    pub fn with_instance_tool_disabled(mut self, value: bool) -> Self {
        self.instance_tool_disabled = value;
        self
    }

    pub fn with_task_budget_exhausted(mut self, value: bool) -> Self {
        self.task_budget_exhausted = value;
        self
    }

    pub fn evaluate(&self, input: PolicyInput<'_>) -> Effect {
        let tool_key = input.tool.key.as_str();
        let action = tool_key;
        let resource = input.resource;
        let args = input.args;
        let agent = input.agent;

        // 1. explicit deny always wins
        if any_match(&self.instance.denied_tools, tool_key)
            || any_match_resource(&self.instance.denied_tools, resource)
            || any_match(&self.instance.denied, tool_key)
            || any_match_resource(&self.instance.denied, resource)
        {
            return Effect::Deny;
        }
        let agent_denied = agent_denied(agent);
        if agent_denied.iter().any(|k| name_matches(k, tool_key))
            || agent_denied.iter().any(|k| k == action)
            || any_match_resource(&agent_denied, resource)
        {
            return Effect::Deny;
        }
        if self
            .permissions
            .iter()
            .any(|p| p.effect == Effect::Deny && permission_matches(p, tool_key, resource, action))
        {
            return Effect::Deny;
        }

        // 2. hard prohibitions + instance checks
        if prohibited_tool(tool_key) {
            return Effect::Deny;
        }
        if agent_self_grant(tool_key) {
            return Effect::Deny;
        }
        if secret_keys_in_args(args) {
            return Effect::Deny;
        }
        if !self.registered_enabled_assigned || self.instance_tool_disabled {
            return Effect::Deny;
        }
        if tool_key == "shell.exec" && !self.instance.shell_enabled {
            return Effect::Deny;
        }
        if external_message_tool(tool_key)
            && !external_message_granted(&self.instance, tool_key, resource)
            && !self.external_message_granted
        {
            return Effect::Deny;
        }
        if self.task_budget_exhausted {
            return Effect::Deny;
        }
        if agent_disabled(agent)
            .iter()
            .any(|k| name_matches(k, tool_key))
        {
            return Effect::Deny;
        }

        // 3. required approvals can't be downgraded
        let required = required_approval(input.tool);
        let instance_approval_required = any_match(&self.instance.approval_required, tool_key)
            || any_match_resource(&self.instance.approval_required, resource);
        let agent_ask = agent_ask(agent);
        let agent_approval_required =
            any_match(&agent_ask, tool_key) || any_match_resource(&agent_ask, resource);
        let approval_required = required || instance_approval_required || agent_approval_required;

        // 4. explicit allow
        let explicit_allow = self.permissions.iter().any(|p| {
            p.effect == Effect::Allow && permission_matches(p, tool_key, resource, action)
        }) || any_match(&agent_allowed(agent), tool_key)
            || any_match_resource(&agent_allowed(agent), resource);
        let explicit_ask =
            self.permissions.iter().any(|p| {
                p.effect == Effect::Ask && permission_matches(p, tool_key, resource, action)
            }) || agent_approval_required;

        if explicit_allow {
            let instance_permits = (self.instance.allow.is_empty()
                || any_match(&self.instance.allow, tool_key)
                || any_match_resource(&self.instance.allow, resource))
                && !any_match(&self.instance.denied, tool_key);
            if instance_permits {
                return if approval_required || explicit_ask {
                    Effect::Ask
                } else {
                    Effect::Allow
                };
            }
            // can't broaden instance; fall through
        }

        if explicit_ask || approval_required {
            return Effect::Ask;
        }

        // 5. risk defaults
        match input.tool.risk {
            Risk::Low => Effect::Allow,
            Risk::Medium => Effect::Ask,
            Risk::High | Risk::Critical => Effect::Ask,
        }
    }
}

/// Recursively scrub `_execution_token` keys (never part of an
/// approval payload or payload hash; every other argument stays
/// approval-bound verbatim).
pub fn scrub_execution_token(value: &Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.iter()
                .filter(|(key, _)| key.as_str() != "_execution_token")
                .map(|(key, value)| (key.clone(), scrub_execution_token(value)))
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.iter().map(scrub_execution_token).collect()),
        other => other.clone(),
    }
}

/// Canonical JSON: recursively sort object keys; preserve array order
/// and JSON values; no insignificant whitespace.
pub fn canonical_json(value: &Value) -> String {
    let mut out = String::new();
    write_canonical(value, &mut out);
    out
}

fn write_canonical(value: &Value, out: &mut String) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Number(number) => {
            let rendered = serde_json::to_string(number).unwrap_or_else(|_| "null".to_owned());
            out.push_str(&rendered);
        }
        Value::String(text) => {
            let rendered = serde_json::to_string(text).unwrap_or_else(|_| "\"\"".to_owned());
            out.push_str(&rendered);
        }
        Value::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                write_canonical(item, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            out.push('{');
            for (index, key) in keys.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                let rendered_key = serde_json::to_string(key).unwrap_or_else(|_| "\"\"".to_owned());
                out.push_str(&rendered_key);
                out.push(':');
                if let Some(entry) = map.get(*key) {
                    write_canonical(entry, out);
                }
            }
            out.push('}');
        }
    }
}

/// SHA-256 hex digest.
pub fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::Digest;
    let digest = sha2::Sha256::digest(bytes);
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write;
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

/// Exact-payload binding hash. Envelope serialized canonical:
/// `{agent_id, task_id, tool, args, target}`; `_execution_token`
/// keys inside `args` are recursively removed; `args` otherwise
/// unchanged; `target: Option<&str>`. `tool_key` maps to `tool`.
pub fn payload_hash(
    agent_id: Uuid,
    task_id: Uuid,
    tool_key: &str,
    args: &Value,
    target: Option<&str>,
) -> String {
    let scrubbed = scrub_execution_token(args);
    let envelope = serde_json::json!({
        "agent_id": agent_id.to_string(),
        "task_id": task_id.to_string(),
        "tool": tool_key,
        "args": scrubbed,
        "target": target,
    });
    sha256_hex(canonical_json(&envelope).as_bytes())
}

#[cfg(test)]
mod tests;
