//! AUT-03 workflow definition schema: pure validation of the JSONB
//! DAG (`{"version":1,"steps":[...]}`), the restricted condition DSL,
//! stable topological ordering, and execution-token scrubbing.
//!
//! Canonical definition shape (step fields are validated strictly;
//! unknown fields are rejected so nothing arbitrary can be smuggled
//! into a definition):
//!
//! - common: `id` (unique, `[A-Za-z0-9_-]{1,100}`), `type`, optional
//!   `depends_on` (known ids, no self-dependency, no duplicates).
//! - `agent`: `agent_id` (UUID), `objective` (1..8000 chars); optional
//!   `success_criteria` / `budget` objects passed to the child task.
//! - `tool`: `tool` or `tool_key` (both may be present only when
//!   equal), optional `agent_id`, optional object `args`. Banned /
//!   approval-gated / external / permission-granting keys are rejected
//!   here; registry risk/enablement/assignment are re-checked against
//!   Postgres + the in-code registry by the repository (definition
//!   time) and again by the executor (execution time).
//! - `condition`: `condition` object (or the same fields at step
//!   level) with `operator` in `equals|contains|exists`, `left`, and
//!   `right` (not required for `exists`). Operands are literals or
//!   prior-output references: `{"step": "<id>", "path": "a.b.0"}`
//!   (aliases `step_id`/`output`, `field`/`key` for `path`), a
//!   dotted string `"<step>.<path>"`, or `{"$ref": "<step>.<path>"}`.
//!   No arbitrary expressions/scripts are accepted.
//! - `approval`: `prompt` (1..2000 chars), optional `risk`
//!   (`low`|`medium`), optional `agent_id`.
//! - `artifact`: `source_step` (known step id, not self).
//! - `notify`: `message` (1..2000 chars), optional `event` (durable
//!   event type to append, default `workflow.notified`), optional
//!   object `payload` merged scrubbed into the notification event.
//!
//! Limits: 1..50 steps, longest dependency chain (depth) at most 20,
//! acyclic. Topological order is stable by source order.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::{Map, Value, json};
use uuid::Uuid;

pub const MAX_WORKFLOW_STEPS: usize = 50;
pub const MAX_WORKFLOW_DEPTH: usize = 20;
pub const MAX_WORKFLOW_NAME_CHARS: usize = 120;
pub const MAX_WORKFLOW_DESCRIPTION_CHARS: usize = 2000;
pub const MAX_STEP_ID_CHARS: usize = 100;
pub const MAX_AGENT_OBJECTIVE_CHARS: usize = 8000;
pub const MAX_APPROVAL_PROMPT_CHARS: usize = 2000;
pub const MAX_NOTIFY_MESSAGE_CHARS: usize = 2000;
pub const MAX_TOOL_ARGS_BYTES: usize = 256 * 1024;

/// One row of `workflows`.
#[derive(Debug, Clone, Serialize)]
pub struct Workflow {
    pub id: Uuid,
    pub project_id: Option<Uuid>,
    pub name: String,
    pub description: Option<String>,
    pub definition: Value,
    pub version: i32,
    pub status: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// One row of `workflow_runs`.
#[derive(Debug, Clone, Serialize)]
pub struct WorkflowRun {
    pub id: Uuid,
    pub workflow_id: Uuid,
    pub task_id: Option<Uuid>,
    pub status: String,
    pub checkpoint: Value,
    pub started_at: Option<DateTime<Utc>>,
    pub ended_at: Option<DateTime<Utc>>,
    pub error: Option<Value>,
}

/// Input for [`crate::PgWorkflowRepository::create`].
#[derive(Debug, Clone)]
pub struct NewWorkflow {
    pub project_id: Option<Uuid>,
    pub name: String,
    pub description: Option<String>,
    pub definition: Value,
}

/// Presence-aware patch for [`crate::PgWorkflowRepository::update`]:
/// `None` leaves the field unchanged; `description` uses
/// `Some(None)` to clear.
#[derive(Debug, Clone, Default)]
pub struct WorkflowPatch {
    pub name: Option<String>,
    pub description: Option<Option<String>>,
    pub definition: Option<Value>,
    pub status: Option<String>,
}

/// Errors returned by the workflow persistence/executor layer.
/// `Validation` carries the offending field so an API layer can render
/// a field error; `VersionConflict` / `InvalidTransition` map to the
/// stable 409 codes used elsewhere in the API.
#[derive(Debug, thiserror::Error)]
pub enum WorkflowServiceError {
    #[error("invalid {field}: {message}")]
    Validation { field: String, message: String },
    #[error("workflow not found: {0}")]
    NotFound(Uuid),
    #[error("workflow run not found: {0}")]
    RunNotFound(Uuid),
    #[error("version conflict: expected {expected}, current {current}")]
    VersionConflict { expected: i32, current: i32 },
    #[error("invalid transition: {from} -> {to}")]
    InvalidTransition { from: String, to: String },
    #[error("database error: {0}")]
    Database(String),
}

pub type WorkflowResult<T> = Result<T, WorkflowServiceError>;

pub fn workflow_validation(field: &str, message: impl Into<String>) -> WorkflowServiceError {
    WorkflowServiceError::Validation {
        field: field.to_owned(),
        message: message.into(),
    }
}

/// Recursively scrub both `_execution_token` and `execution_token`
/// keys. The shared `scrub_execution_token` only removes the
/// underscore form, so workflow payloads (definitions, tool args,
/// outputs, events, checkpoints) pass through this stricter scrub.
pub fn scrub_workflow_value(value: &Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.iter()
                .filter(|(key, _)| {
                    key.as_str() != "_execution_token" && key.as_str() != "execution_token"
                })
                .map(|(key, value)| (key.clone(), scrub_workflow_value(value)))
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.iter().map(scrub_workflow_value).collect()),
        other => other.clone(),
    }
}

/// Tool keys a workflow may never invoke directly, however they are
/// spelled: shell/memory-write/filesystem-write, permission or
/// approval self-grants, plugin/tool installation, and external
/// message sends. Mirrors the permission engine's hard prohibitions;
/// risk/enablement/assignment are checked separately against the
/// registry + Postgres.
pub fn banned_tool_key(key: &str) -> bool {
    let lower = key.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return true;
    }
    const BANNED_EXACT: [&str; 3] = ["memory.remember", "filesystem.write", "shell.exec"];
    if BANNED_EXACT.contains(&lower.as_str()) {
        return true;
    }
    const BANNED_SUBSTRINGS: [&str; 22] = [
        "permission.grant",
        "permission.change",
        "permission.add",
        "permission.set",
        "permissions.grant",
        "permissions.change",
        "approval.grant",
        "grant_permission",
        "plugin.install",
        "plugin.add",
        "plugin.enable",
        "tool.install",
        "mcp.install",
        "package.install",
        "message.send",
        "messages.send",
        "email.send",
        "mail.send",
        "slack.send",
        "slack.post",
        "discord.send",
        "webhook.send",
    ];
    lower.starts_with("approval.")
        || lower.starts_with("approval_")
        || lower == "approval"
        || lower.contains("chmod")
        || BANNED_SUBSTRINGS.iter().any(|b| lower.contains(b))
}

/// One validated step. `raw` is the scrubbed step object as supplied;
/// typed accessors read the canonical fields (with documented
/// aliases) from it.
#[derive(Debug, Clone)]
pub struct WorkflowStep {
    pub id: String,
    pub step_type: String,
    pub depends_on: Vec<String>,
    pub raw: Value,
}

impl WorkflowStep {
    fn get(&self, key: &str) -> Option<&Value> {
        self.raw.get(key)
    }

    pub fn agent_id(&self) -> Option<Uuid> {
        self.get("agent_id")
            .and_then(Value::as_str)
            .and_then(|raw| Uuid::parse_str(raw.trim()).ok())
    }

    /// Trimmed objective for `agent` steps.
    pub fn objective(&self) -> Option<String> {
        self.get("objective")
            .and_then(Value::as_str)
            .map(|raw| raw.trim().to_owned())
            .filter(|raw| !raw.is_empty())
    }

    pub fn tool_key(&self) -> Option<String> {
        self.get("tool_key")
            .or_else(|| self.get("tool"))
            .and_then(Value::as_str)
            .map(|raw| raw.trim().to_owned())
            .filter(|raw| !raw.is_empty())
    }

    /// Scrubbed tool arguments (`{}` when absent).
    pub fn tool_args(&self) -> Value {
        self.get("args")
            .map(scrub_workflow_value)
            .unwrap_or_else(|| json!({}))
    }

    pub fn prompt(&self) -> Option<String> {
        self.get("prompt")
            .or_else(|| self.get("message"))
            .and_then(Value::as_str)
            .map(|raw| raw.trim().to_owned())
            .filter(|raw| !raw.is_empty())
    }

    pub fn risk(&self) -> Option<String> {
        self.get("risk")
            .and_then(Value::as_str)
            .map(|raw| raw.trim().to_ascii_lowercase())
            .filter(|raw| !raw.is_empty())
    }

    pub fn source_step(&self) -> Option<String> {
        self.get("source_step")
            .or_else(|| self.get("from_step"))
            .or_else(|| self.get("from"))
            .or_else(|| self.get("step_id"))
            .and_then(Value::as_str)
            .map(|raw| raw.trim().to_owned())
            .filter(|raw| !raw.is_empty())
    }

    pub fn message(&self) -> Option<String> {
        self.get("message")
            .or_else(|| self.get("text"))
            .and_then(Value::as_str)
            .map(|raw| raw.trim().to_owned())
            .filter(|raw| !raw.is_empty())
    }

    pub fn notify_event_type(&self) -> String {
        self.get("event")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|raw| !raw.is_empty())
            .unwrap_or("workflow.notified")
            .to_owned()
    }
}

/// A validated definition: steps in source order.
#[derive(Debug, Clone)]
pub struct ParsedWorkflowDefinition {
    pub steps: Vec<WorkflowStep>,
}

impl ParsedWorkflowDefinition {
    pub fn step(&self, id: &str) -> Option<&WorkflowStep> {
        self.steps.iter().find(|step| step.id == id)
    }

    /// First `agent_id` among agent steps (source order) — the
    /// parent-task agent when the workflow has agent steps.
    pub fn first_agent_id(&self) -> Option<Uuid> {
        self.steps
            .iter()
            .filter(|step| step.step_type == "agent")
            .find_map(WorkflowStep::agent_id)
    }
}

fn validation(field: &str, message: impl Into<String>) -> WorkflowServiceError {
    workflow_validation(field, message)
}

fn check_text(field: &str, value: &str, max: usize) -> WorkflowResult<()> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(validation(field, "must not be blank"));
    }
    if trimmed.chars().count() > max {
        return Err(validation(
            field,
            format!("must be at most {max} characters"),
        ));
    }
    Ok(())
}

fn step_fields(step: &Value) -> WorkflowResult<Map<String, Value>> {
    step.as_object()
        .cloned()
        .ok_or_else(|| validation("steps", "each step must be a JSON object"))
}

fn reject_unknown_fields(
    step: &Map<String, Value>,
    allowed: &[&str],
    field: &str,
) -> WorkflowResult<()> {
    for key in step.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(validation(
                field,
                format!("unknown field '{key}' for this step type"),
            ));
        }
    }
    Ok(())
}

fn require_string<'a>(
    step: &'a Map<String, Value>,
    key: &str,
    field: &str,
) -> WorkflowResult<&'a str> {
    step.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| validation(field, format!("{key} is required and must be a string")))
}

fn parse_agent_id(step: &Map<String, Value>, field: &str) -> WorkflowResult<Uuid> {
    let raw = require_string(step, "agent_id", field)?;
    Uuid::parse_str(raw.trim())
        .map_err(|_| validation(field, format!("agent_id '{raw}' must be a UUID")))
}

fn optional_agent_id(step: &Map<String, Value>, field: &str) -> WorkflowResult<()> {
    if let Some(value) = step.get("agent_id") {
        let raw = value
            .as_str()
            .ok_or_else(|| validation(field, "agent_id must be a UUID string"))?;
        Uuid::parse_str(raw.trim())
            .map_err(|_| validation(field, format!("agent_id '{raw}' must be a UUID")))?;
    }
    Ok(())
}

/// Validate a workflow definition value (already scrubbed or not;
/// validation is identical either way — token keys are rejected only
/// as *unknown fields* when they appear at step level, and scrubbed
/// everywhere else by the caller).
pub fn validate_workflow_definition(
    definition: &Value,
) -> WorkflowResult<ParsedWorkflowDefinition> {
    let root = definition
        .as_object()
        .ok_or_else(|| validation("definition", "definition must be a JSON object"))?;
    for key in root.keys() {
        if key != "version" && key != "steps" {
            return Err(validation(
                "definition",
                format!("unknown definition field '{key}'"),
            ));
        }
    }
    let version = root
        .get("version")
        .and_then(Value::as_i64)
        .ok_or_else(|| validation("definition.version", "version is required and must be 1"))?;
    if version != 1 {
        return Err(validation(
            "definition.version",
            format!("unsupported definition version {version}"),
        ));
    }
    let raw_steps = root
        .get("steps")
        .and_then(Value::as_array)
        .ok_or_else(|| validation("steps", "steps is required and must be an array"))?;
    if raw_steps.is_empty() {
        return Err(validation("steps", "at least one step is required"));
    }
    if raw_steps.len() > MAX_WORKFLOW_STEPS {
        return Err(validation(
            "steps",
            format!("at most {MAX_WORKFLOW_STEPS} steps are allowed"),
        ));
    }

    let mut steps: Vec<WorkflowStep> = Vec::with_capacity(raw_steps.len());
    let mut seen: HashSet<String> = HashSet::new();
    for raw_step in raw_steps {
        let step = scrub_workflow_value(raw_step);
        let fields = step_fields(&step)?;
        let id_raw = require_string(&fields, "id", "steps.id")?;
        let id = id_raw.trim();
        check_text("steps.id", id, MAX_STEP_ID_CHARS)?;
        if !id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        {
            return Err(validation(
                "steps.id",
                format!("step id '{id}' may only contain letters, digits, '_' and '-'"),
            ));
        }
        if !seen.insert(id.to_owned()) {
            return Err(validation("steps.id", format!("duplicate step id '{id}'")));
        }
        let step_type = require_string(&fields, "type", "steps.type")?.trim();
        if !matches!(
            step_type,
            "agent" | "tool" | "condition" | "approval" | "artifact" | "notify"
        ) {
            return Err(validation(
                "steps.type",
                format!("unknown step type '{step_type}'"),
            ));
        }
        let depends_on = parse_depends_on(&fields, id)?;
        validate_step_fields(&fields, step_type, id)?;
        steps.push(WorkflowStep {
            id: id.to_owned(),
            step_type: step_type.to_owned(),
            depends_on,
            raw: step,
        });
    }

    // Cross-step references that need the full id set.
    let ids: HashSet<&str> = steps.iter().map(|s| s.id.as_str()).collect();
    for step in &steps {
        for dep in &step.depends_on {
            if !ids.contains(dep.as_str()) {
                return Err(validation(
                    "steps.depends_on",
                    format!("step '{}' depends on unknown step '{dep}'", step.id),
                ));
            }
        }
        if step.step_type == "artifact"
            && let Some(source) = step.source_step()
            && !ids.contains(source.as_str())
        {
            return Err(validation(
                "steps.source_step",
                format!(
                    "step '{}' references unknown source_step '{source}'",
                    step.id
                ),
            ));
        }
    }

    let parsed = ParsedWorkflowDefinition { steps };
    check_acyclic_and_depth(&parsed)?;
    Ok(parsed)
}

fn parse_depends_on(fields: &Map<String, Value>, id: &str) -> WorkflowResult<Vec<String>> {
    let Some(value) = fields.get("depends_on") else {
        return Ok(Vec::new());
    };
    let items = value
        .as_array()
        .ok_or_else(|| validation("steps.depends_on", "depends_on must be an array of strings"))?;
    let mut out: Vec<String> = Vec::with_capacity(items.len());
    for item in items {
        let dep = item
            .as_str()
            .ok_or_else(|| validation("steps.depends_on", "depends_on entries must be strings"))?
            .trim()
            .to_owned();
        if dep.is_empty() {
            return Err(validation(
                "steps.depends_on",
                "depends_on entries must not be blank",
            ));
        }
        if dep == id {
            return Err(validation(
                "steps.depends_on",
                format!("step '{id}' must not depend on itself"),
            ));
        }
        if out.contains(&dep) {
            return Err(validation(
                "steps.depends_on",
                format!("duplicate dependency '{dep}' on step '{id}'"),
            ));
        }
        out.push(dep);
    }
    Ok(out)
}

fn validate_step_fields(
    fields: &Map<String, Value>,
    step_type: &str,
    id: &str,
) -> WorkflowResult<()> {
    let field = format!("steps.{id}");
    match step_type {
        "agent" => {
            reject_unknown_fields(
                fields,
                &[
                    "id",
                    "type",
                    "depends_on",
                    "agent_id",
                    "objective",
                    "success_criteria",
                    "budget",
                ],
                &field,
            )?;
            parse_agent_id(fields, &field)?;
            let objective = require_string(fields, "objective", &field)?;
            check_text(&field, objective, MAX_AGENT_OBJECTIVE_CHARS)?;
            for key in ["success_criteria", "budget"] {
                if let Some(value) = fields.get(key)
                    && !value.is_object()
                {
                    return Err(validation(&field, format!("{key} must be a JSON object")));
                }
            }
        }
        "tool" => {
            reject_unknown_fields(
                fields,
                &[
                    "id",
                    "type",
                    "depends_on",
                    "tool",
                    "tool_key",
                    "agent_id",
                    "args",
                ],
                &field,
            )?;
            optional_agent_id(fields, &field)?;
            let tool_keys: Vec<&str> = ["tool", "tool_key"]
                .iter()
                .filter_map(|key| fields.get(*key))
                .map(|value| {
                    value
                        .as_str()
                        .ok_or_else(|| validation(&field, "tool/tool_key must be a string"))
                })
                .collect::<WorkflowResult<Vec<_>>>()?;
            if tool_keys.is_empty() {
                return Err(validation(&field, "tool or tool_key is required"));
            }
            if tool_keys.len() == 2 && tool_keys[0].trim() != tool_keys[1].trim() {
                return Err(validation(
                    &field,
                    "tool and tool_key disagree; provide a single tool key",
                ));
            }
            let key = tool_keys[0].trim();
            check_text(&field, key, 200)?;
            if banned_tool_key(key) {
                return Err(validation(
                    &field,
                    format!("tool '{key}' is not allowed in workflows"),
                ));
            }
            if let Some(args) = fields.get("args") {
                if !args.is_object() {
                    return Err(validation(&field, "args must be a JSON object"));
                }
                let bytes = serde_json::to_vec(args)
                    .map(|b| b.len())
                    .unwrap_or(usize::MAX);
                if bytes > MAX_TOOL_ARGS_BYTES {
                    return Err(validation(
                        &field,
                        format!("args exceed the {MAX_TOOL_ARGS_BYTES}-byte limit"),
                    ));
                }
            }
        }
        "condition" => {
            reject_unknown_fields(
                fields,
                &[
                    "id",
                    "type",
                    "depends_on",
                    "condition",
                    // flat aliases for the condition object
                    "operator",
                    "op",
                    "left",
                    "right",
                    "field",
                    "key",
                    "path",
                    "value",
                    "expected",
                    "step",
                    "step_id",
                    "output",
                    "source",
                    "input",
                    "equals",
                    "contains",
                    "exists",
                ],
                &field,
            )?;
            // Shape-check via the same parser the executor uses.
            let probe = WorkflowStep {
                id: id.to_owned(),
                step_type: step_type.to_owned(),
                depends_on: Vec::new(),
                raw: Value::Object(fields.clone()),
            };
            parse_condition(&probe).map_err(|error| match error {
                WorkflowServiceError::Validation { message, .. } => validation(&field, message),
                other => other,
            })?;
        }
        "approval" => {
            reject_unknown_fields(
                fields,
                &[
                    "id",
                    "type",
                    "depends_on",
                    "prompt",
                    "message",
                    "risk",
                    "agent_id",
                ],
                &field,
            )?;
            optional_agent_id(fields, &field)?;
            let prompt = fields
                .get("prompt")
                .or_else(|| fields.get("message"))
                .and_then(Value::as_str)
                .ok_or_else(|| validation(&field, "prompt is required and must be a string"))?;
            check_text(&field, prompt, MAX_APPROVAL_PROMPT_CHARS)?;
            if let Some(raw) = fields.get("risk") {
                let risk = raw
                    .as_str()
                    .ok_or_else(|| validation(&field, "risk must be a string"))?
                    .trim()
                    .to_ascii_lowercase();
                if risk != "low" && risk != "medium" {
                    return Err(validation(
                        &field,
                        format!("risk '{risk}' is not offered for workflow approvals (low|medium)"),
                    ));
                }
            }
        }
        "artifact" => {
            reject_unknown_fields(
                fields,
                &[
                    "id",
                    "type",
                    "depends_on",
                    "source_step",
                    "from_step",
                    "from",
                    "step_id",
                    "name",
                ],
                &field,
            )?;
            let source = fields
                .get("source_step")
                .or_else(|| fields.get("from_step"))
                .or_else(|| fields.get("from"))
                .or_else(|| fields.get("step_id"))
                .and_then(Value::as_str)
                .ok_or_else(|| validation(&field, "source_step is required and must be a string"))?
                .trim();
            check_text(&field, source, MAX_STEP_ID_CHARS)?;
            if source == id {
                return Err(validation(
                    &field,
                    "source_step must not reference the artifact step itself",
                ));
            }
            if let Some(name) = fields.get("name") {
                let name = name
                    .as_str()
                    .ok_or_else(|| validation(&field, "name must be a string"))?;
                check_text(&field, name, 200)?;
            }
        }
        "notify" => {
            reject_unknown_fields(
                fields,
                &[
                    "id",
                    "type",
                    "depends_on",
                    "message",
                    "text",
                    "event",
                    "payload",
                ],
                &field,
            )?;
            let message = fields
                .get("message")
                .or_else(|| fields.get("text"))
                .and_then(Value::as_str)
                .ok_or_else(|| validation(&field, "message is required and must be a string"))?;
            check_text(&field, message, MAX_NOTIFY_MESSAGE_CHARS)?;
            if let Some(event) = fields.get("event") {
                let event = event
                    .as_str()
                    .ok_or_else(|| validation(&field, "event must be a string"))?;
                check_text(&field, event, 100)?;
            }
            if let Some(payload) = fields.get("payload") {
                if !payload.is_object() {
                    return Err(validation(&field, "payload must be a JSON object"));
                }
                let bytes = serde_json::to_vec(payload)
                    .map(|b| b.len())
                    .unwrap_or(usize::MAX);
                if bytes > MAX_TOOL_ARGS_BYTES {
                    return Err(validation(
                        &field,
                        format!("payload exceeds the {MAX_TOOL_ARGS_BYTES}-byte limit"),
                    ));
                }
            }
        }
        _ => unreachable!("step type checked by caller"),
    }
    Ok(())
}

fn check_acyclic_and_depth(parsed: &ParsedWorkflowDefinition) -> WorkflowResult<()> {
    // Kahn over source-ordered steps; leftover nodes imply a cycle.
    let order = topological_indices(&parsed.steps);
    if order.len() != parsed.steps.len() {
        return Err(validation(
            "steps.depends_on",
            "step dependencies contain a cycle",
        ));
    }
    // Depth = longest dependency chain (a root step has depth 1).
    let mut depth: HashMap<&str, usize> = HashMap::new();
    for &index in &order {
        let step = &parsed.steps[index];
        let value = step
            .depends_on
            .iter()
            .map(|dep| depth.get(dep.as_str()).copied().unwrap_or(0))
            .max()
            .unwrap_or(0)
            + 1;
        if value > MAX_WORKFLOW_DEPTH {
            return Err(validation(
                "steps",
                format!("step dependency depth exceeds {MAX_WORKFLOW_DEPTH}"),
            ));
        }
        depth.insert(&step.id, value);
    }
    Ok(())
}

/// Stable topological order (Kahn; among ready steps the earliest in
/// source order goes first). Indices into `steps`.
pub fn topological_indices(steps: &[WorkflowStep]) -> Vec<usize> {
    let mut emitted: HashSet<&str> = HashSet::new();
    let mut order: Vec<usize> = Vec::with_capacity(steps.len());
    loop {
        let mut progressed = false;
        for (index, step) in steps.iter().enumerate() {
            if emitted.contains(step.id.as_str()) {
                continue;
            }
            if step
                .depends_on
                .iter()
                .all(|dep| emitted.contains(dep.as_str()))
            {
                emitted.insert(&step.id);
                order.push(index);
                progressed = true;
            }
        }
        if !progressed {
            break;
        }
    }
    order
}

/// Step ids in stable topological execution order.
pub fn topological_step_ids(parsed: &ParsedWorkflowDefinition) -> Vec<String> {
    topological_indices(&parsed.steps)
        .into_iter()
        .map(|index| parsed.steps[index].id.clone())
        .collect()
}

/// Parse + validate a definition, convenience for callers/tests that
/// already hold the JSONB value.
pub fn parsed_workflow(definition: &Value) -> WorkflowResult<ParsedWorkflowDefinition> {
    validate_workflow_definition(definition)
}

// ------------------------- condition DSL -------------------------

/// Parsed restricted condition.
#[derive(Debug, Clone, PartialEq)]
pub struct ConditionSpec {
    pub operator: String,
    pub left: Value,
    pub right: Option<Value>,
}

/// Outcome of evaluating a condition. A false condition completes
/// its step with `passed: false` (the DAG has no branch edges, so
/// there is nothing to skip to) and never fails the run by itself.
#[derive(Debug, Clone, PartialEq)]
pub struct ConditionOutcome {
    pub passed: bool,
    pub reason: String,
}

/// Parse the condition from a step: the `condition` object when
/// present, otherwise the flat step-level fields.
pub fn parse_condition(step: &WorkflowStep) -> WorkflowResult<ConditionSpec> {
    let field = format!("steps.{}", step.id);
    let mut source: Map<String, Value> = match step.raw.get("condition") {
        Some(value) => value
            .as_object()
            .cloned()
            .ok_or_else(|| validation(&field, "condition must be a JSON object"))?,
        None => step.raw.as_object().cloned().unwrap_or_default(),
    };
    // Operator-as-key form: {"equals": {"left": ..., "right": ...}}.
    if let Some(op_key) = ["equals", "contains", "exists"]
        .iter()
        .find(|key| source.contains_key(**key))
    {
        let inner = source
            .get(*op_key)
            .and_then(Value::as_object)
            .cloned()
            .ok_or_else(|| validation(&field, "condition operator value must be an object"))?;
        let mut merged = inner;
        merged.insert("operator".to_owned(), json!(*op_key));
        source = merged;
    }
    const CONDITION_KEYS: [&str; 20] = [
        "operator",
        "op",
        "left",
        "right",
        "field",
        "key",
        "path",
        "value",
        "expected",
        "step",
        "step_id",
        "output",
        "source",
        "input",
        "equals",
        "contains",
        "exists",
        // step-level keys tolerated when the condition is flat
        "id",
        "type",
        "depends_on",
    ];
    for key in source.keys() {
        if !CONDITION_KEYS.contains(&key.as_str()) {
            return Err(validation(
                &field,
                format!("unknown condition field '{key}' (restricted DSL only)"),
            ));
        }
    }
    let operator = source
        .get("operator")
        .or_else(|| source.get("op"))
        .and_then(Value::as_str)
        .map(|raw| raw.trim().to_ascii_lowercase())
        .ok_or_else(|| validation(&field, "condition operator is required"))?;
    if !matches!(operator.as_str(), "equals" | "contains" | "exists") {
        return Err(validation(
            &field,
            format!("unsupported condition operator '{operator}' (equals|contains|exists)"),
        ));
    }
    // Left operand: explicit `left` wins; otherwise the
    // field/path/step triple at this level describes it.
    let left = source
        .get("left")
        .or_else(|| source.get("source"))
        .or_else(|| source.get("input"))
        .cloned()
        .or_else(|| {
            let step_ref = source
                .get("step")
                .or_else(|| source.get("step_id"))
                .or_else(|| source.get("output"));
            let path = source
                .get("field")
                .or_else(|| source.get("path"))
                .or_else(|| source.get("key"));
            match (step_ref, path) {
                (Some(step), Some(path)) => Some(json!({"step": step, "path": path})),
                (Some(step), None) => Some(json!({"step": step})),
                _ => None,
            }
        })
        .ok_or_else(|| validation(&field, "condition left operand is required"))?;
    let right = match operator.as_str() {
        "exists" => source
            .get("right")
            .cloned()
            .or_else(|| source.get("value").cloned()),
        _ => Some(
            source
                .get("right")
                .or_else(|| source.get("value"))
                .or_else(|| source.get("expected"))
                .cloned()
                .ok_or_else(|| validation(&field, "condition right operand is required"))?,
        ),
    };
    Ok(ConditionSpec {
        operator,
        left,
        right,
    })
}

/// Evaluate a parsed condition over prior step outputs.
pub fn evaluate_condition(spec: &ConditionSpec, outputs: &Map<String, Value>) -> ConditionOutcome {
    let left = resolve_operand(&spec.left, outputs);
    let passed = match spec.operator.as_str() {
        "equals" => {
            let right = spec
                .right
                .as_ref()
                .and_then(|right| resolve_operand_value(right, outputs));
            left.is_some() && right.is_some() && left == right
        }
        "contains" => {
            let right = spec
                .right
                .as_ref()
                .and_then(|right| resolve_operand_value(right, outputs));
            match (&left, &right) {
                (Some(Value::String(haystack)), Some(Value::String(needle))) => {
                    haystack.contains(needle.as_str())
                }
                (Some(Value::Array(items)), Some(needle)) => items.iter().any(|i| i == needle),
                _ => false,
            }
        }
        "exists" => left.as_ref().is_some_and(|value| !value.is_null()),
        _ => false,
    };
    let reason = match spec.operator.as_str() {
        "equals" => {
            if left.is_none() {
                "left operand references missing output"
            } else if passed {
                "operands are exactly equal"
            } else {
                "operands are not equal"
            }
        }
        "contains" => {
            if passed {
                "left operand contains right operand"
            } else {
                "left operand does not contain right operand"
            }
        }
        "exists" => {
            if passed {
                "left operand is present and not null"
            } else {
                "left operand is missing or null"
            }
        }
        _ => "unsupported operator",
    };
    ConditionOutcome {
        passed,
        reason: reason.to_owned(),
    }
}

/// Test convenience: parse a raw condition object and evaluate it.
pub fn evaluate_condition_for_test(
    condition: &Value,
    outputs: &Map<String, Value>,
) -> ConditionOutcome {
    let step = WorkflowStep {
        id: "c".to_owned(),
        step_type: "condition".to_owned(),
        depends_on: Vec::new(),
        raw: json!({"id": "c", "type": "condition", "condition": condition}),
    };
    match parse_condition(&step) {
        Ok(spec) => evaluate_condition(&spec, outputs),
        Err(_) => ConditionOutcome {
            passed: false,
            reason: "invalid condition".to_owned(),
        },
    }
}

/// Resolve one operand. Reference shapes resolve against prior
/// outputs; strings of the form `<step>` or `<step>.<path>` and
/// `{"$ref": ...}` objects are references only when `<step>` is a
/// known prior output; anything else is a literal.
fn resolve_operand(operand: &Value, outputs: &Map<String, Value>) -> Option<Value> {
    resolve_operand_value(operand, outputs)
}

fn resolve_operand_value(operand: &Value, outputs: &Map<String, Value>) -> Option<Value> {
    match operand {
        Value::Object(map) => {
            if let Some(reference) = reference_of_object(map) {
                return navigate(outputs, &reference);
            }
            if let Some(Value::String(reference)) = map.get("$ref") {
                return navigate(outputs, reference);
            }
            Some(operand.clone())
        }
        Value::String(text) => match navigate(outputs, text) {
            Some(value) => Some(value),
            None => Some(operand.clone()),
        },
        other => Some(other.clone()),
    }
}

fn reference_of_object(map: &Map<String, Value>) -> Option<String> {
    for key in ["$ref", "$output", "$from"] {
        if let Some(reference) = map.get(key).and_then(Value::as_str) {
            return Some(reference.to_owned());
        }
    }
    let step = map
        .get("step")
        .or_else(|| map.get("step_id"))
        .or_else(|| map.get("output"))
        .or_else(|| map.get("$step"))
        .and_then(Value::as_str)?;
    let path = map
        .get("path")
        .or_else(|| map.get("field"))
        .or_else(|| map.get("key"))
        .and_then(Value::as_str);
    Some(match path {
        Some(path) if !path.trim().is_empty() => format!("{step}.{path}"),
        _ => step.to_owned(),
    })
}

/// Navigate `<step>[.<segment>...]` in prior outputs. Returns `None`
/// when the step is unknown or any segment is missing (so callers
/// can distinguish "missing" from a literal `null`).
fn navigate(outputs: &Map<String, Value>, reference: &str) -> Option<Value> {
    let reference = reference.trim().trim_start_matches('$');
    let mut segments = reference.split('.');
    let step_id = segments.next()?;
    let mut current = outputs.get(step_id)?.clone();
    for segment in segments {
        if segment.is_empty() {
            return None;
        }
        current = match &current {
            Value::Object(map) => map.get(segment)?.clone(),
            Value::Array(items) => {
                let index: usize = segment.parse().ok()?;
                items.get(index)?.clone()
            }
            _ => return None,
        };
    }
    Some(current)
}

/// Initial checkpoint for a new run.
pub fn initial_checkpoint() -> Value {
    json!({
        "completed": [],
        "outputs": {},
        "waiting": {},
    })
}

/// Read checkpoint pieces defensively (stored checkpoints are
/// written by this crate, but a hand-edited row must degrade to
/// "nothing completed" rather than panic the executor).
pub fn checkpoint_completed(checkpoint: &Value) -> Vec<String> {
    checkpoint
        .get("completed")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

pub fn checkpoint_outputs(checkpoint: &Value) -> Map<String, Value> {
    checkpoint
        .get("outputs")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
}

pub fn checkpoint_waiting(checkpoint: &Value) -> Option<(String, Uuid)> {
    let waiting = checkpoint.get("waiting")?;
    let step = waiting.get("step").and_then(Value::as_str)?;
    let approval_raw = waiting.get("approval_id").and_then(Value::as_str)?;
    let approval_id = Uuid::parse_str(approval_raw).ok()?;
    Some((step.to_owned(), approval_id))
}

pub fn checkpoint_failed_step(checkpoint: &Value) -> Option<String> {
    checkpoint
        .get("failed_step")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .filter(|raw| !raw.is_empty())
}
