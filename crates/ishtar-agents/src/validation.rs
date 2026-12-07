//! Agent config validation/normalisation (AGT-01).
//!
//! Everything here is pure: it trims, length-checks, pairs the model
//! fields, checks the JSON object schemas, and normalises `skill_ids`
//! (dedupe preserving first-seen order, max 64, positive ids only).
//! Skill existence/retirement checks live in the service, because they
//! need the sidecar-backed [`SkillRepository`](ishtar_core::SkillRepository).

use ishtar_domain::agent::{AgentConfig, MAX_SKILLS_PER_AGENT};
use serde_json::Value;

/// Maximum agent name length (mirrored by the DB check).
pub const MAX_NAME: usize = 120;
/// Maximum description length.
pub const MAX_DESCRIPTION: usize = 2_000;
/// Maximum role length.
pub const MAX_ROLE: usize = 120;
/// Maximum instructions length.
pub const MAX_INSTRUCTIONS: usize = 20_000;
/// Maximum model provider/id length.
pub const MAX_MODEL_FIELD: usize = 255;

/// A validation failure tied to one input field.
#[derive(Clone, Debug, PartialEq)]
pub struct ValidationError {
    pub field: &'static str,
    pub message: String,
}

impl ValidationError {
    fn new(field: &'static str, message: impl Into<String>) -> Self {
        Self {
            field,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for ValidationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.field, self.message)
    }
}

impl std::error::Error for ValidationError {}

/// Dedupe skill ids preserving first-seen order; reject non-positive
/// ids and more than [`MAX_SKILLS_PER_AGENT`] unique ids.
pub fn normalize_skill_ids(ids: &[i64]) -> Result<Vec<i64>, ValidationError> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for &id in ids {
        if id <= 0 {
            return Err(ValidationError::new(
                "skill_ids",
                format!("skill id must be positive, got {id}"),
            ));
        }
        if seen.insert(id) {
            out.push(id);
        }
    }
    if out.len() > MAX_SKILLS_PER_AGENT {
        return Err(ValidationError::new(
            "skill_ids",
            format!(
                "at most {MAX_SKILLS_PER_AGENT} skills per agent, got {}",
                out.len()
            ),
        ));
    }
    Ok(out)
}

/// Trim and validate a required text field (1..=max chars after trim).
fn required_text(field: &'static str, value: &str, max: usize) -> Result<String, ValidationError> {
    let trimmed = value.trim();
    let len = trimmed.chars().count();
    if len == 0 {
        return Err(ValidationError::new(
            field,
            format!("{field} must not be blank"),
        ));
    }
    if len > max {
        return Err(ValidationError::new(
            field,
            format!("{field} must be at most {max} characters"),
        ));
    }
    Ok(trimmed.to_owned())
}

/// Trim an optional text field: blank becomes `None`, overlong is an
/// error.
fn optional_text(
    field: &'static str,
    value: &Option<String>,
    max: usize,
) -> Result<Option<String>, ValidationError> {
    let Some(value) = value else {
        return Ok(None);
    };
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.chars().count() > max {
        return Err(ValidationError::new(
            field,
            format!("{field} must be at most {max} characters"),
        ));
    }
    Ok(Some(trimmed.to_owned()))
}

/// Limit keys that must hold a non-negative integer when present.
/// Deny-broadening policy for `permissions` arrives with AGT-05; AGT-01
/// only checks the JSON object shape and that known limit values are
/// sane numbers.
const INTEGER_LIMIT_KEYS: &[&str] = &[
    "max_duration_ms",
    "duration_ms",
    "timeout_ms",
    "max_runtime_ms",
    "max_tokens",
    "token_budget",
    "tokens",
    "max_tool_calls",
    "tool_calls",
];
const NUMBER_LIMIT_KEYS: &[&str] = &["max_cost_usd", "cost_usd", "max_cost", "budget_usd"];

fn validate_json_object(field: &'static str, value: &Value) -> Result<(), ValidationError> {
    if !value.is_object() {
        return Err(ValidationError::new(
            field,
            format!("{field} must be a JSON object"),
        ));
    }
    Ok(())
}

fn validate_limits(value: &Value) -> Result<(), ValidationError> {
    validate_json_object("limits", value)?;
    let object = value.as_object().expect("checked object");
    for key in INTEGER_LIMIT_KEYS {
        if let Some(entry) = object.get(*key)
            && entry.as_u64().is_none()
        {
            return Err(ValidationError::new(
                "limits",
                format!("limits.{key} must be a non-negative integer"),
            ));
        }
    }
    for key in NUMBER_LIMIT_KEYS {
        if let Some(entry) = object.get(*key)
            && !matches!(entry.as_f64(), Some(number) if number >= 0.0)
        {
            return Err(ValidationError::new(
                "limits",
                format!("limits.{key} must be a non-negative number"),
            ));
        }
    }
    Ok(())
}

/// Validate and normalise a full agent config. The returned config is
/// what gets persisted (and snapshotted), so stored values are always
/// the trimmed/normalised ones.
pub fn validate_config(config: AgentConfig) -> Result<AgentConfig, ValidationError> {
    let name = required_text("name", &config.name, MAX_NAME)?;
    let description = optional_text("description", &config.description, MAX_DESCRIPTION)?;
    let role = optional_text("role", &config.role, MAX_ROLE)?;
    let instructions = required_text("instructions", &config.instructions, MAX_INSTRUCTIONS)?;

    let model_provider = optional_text("model_provider", &config.model_provider, MAX_MODEL_FIELD)?;
    let model_id = optional_text("model_id", &config.model_id, MAX_MODEL_FIELD)?;
    if model_provider.is_none() != model_id.is_none() {
        return Err(ValidationError::new(
            "model_id",
            "model_provider and model_id must be provided together",
        ));
    }

    validate_json_object("permissions", &config.permissions)?;
    validate_limits(&config.limits)?;

    let skill_ids = normalize_skill_ids(&config.skill_ids)?;

    Ok(AgentConfig {
        name,
        description,
        role,
        instructions,
        model_provider,
        model_id,
        skill_ids,
        memory_scope: config.memory_scope,
        permissions: config.permissions,
        limits: config.limits,
        status: config.status,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid() -> AgentConfig {
        AgentConfig {
            name: "Researcher".to_owned(),
            instructions: "Research.".to_owned(),
            ..AgentConfig::default()
        }
    }

    #[test]
    fn skill_ids_dedupe_preserve_order_and_cap_at_64() {
        assert_eq!(
            normalize_skill_ids(&[7, 3, 7, 1, 3]).unwrap(),
            vec![7, 3, 1]
        );
        assert!(normalize_skill_ids(&[0]).is_err());
        assert!(normalize_skill_ids(&[-4]).is_err());
        let sixty_five: Vec<i64> = (1..=65).collect();
        assert!(normalize_skill_ids(&sixty_five).is_err());
        // Duplicates do not count toward the cap.
        let mut with_dupes: Vec<i64> = (1..=64).collect();
        with_dupes.push(1);
        assert_eq!(normalize_skill_ids(&with_dupes).unwrap().len(), 64);
    }

    #[test]
    fn trims_text_and_rejects_blank_or_overlong() {
        let mut config = valid();
        config.name = "  Researcher  ".to_owned();
        config.instructions = "  Research.  ".to_owned();
        let normalized = validate_config(config).unwrap();
        assert_eq!(normalized.name, "Researcher");
        assert_eq!(normalized.instructions, "Research.");

        let mut blank = valid();
        blank.name = "   ".to_owned();
        let error = validate_config(blank).unwrap_err();
        assert_eq!(error.field, "name");

        let mut long = valid();
        long.instructions = "x".repeat(MAX_INSTRUCTIONS + 1);
        assert_eq!(validate_config(long).unwrap_err().field, "instructions");
    }

    #[test]
    fn model_fields_must_be_paired_and_non_blank() {
        let mut only_provider = valid();
        only_provider.model_provider = Some("opencode".to_owned());
        assert_eq!(
            validate_config(only_provider).unwrap_err().field,
            "model_id"
        );

        let mut blank_provider = valid();
        blank_provider.model_provider = Some("  ".to_owned());
        blank_provider.model_id = Some("small".to_owned());
        assert!(validate_config(blank_provider).is_err());

        let mut paired = valid();
        paired.model_provider = Some(" opencode ".to_owned());
        paired.model_id = Some(" small ".to_owned());
        let normalized = validate_config(paired).unwrap();
        assert_eq!(normalized.model_provider.as_deref(), Some("opencode"));
        assert_eq!(normalized.model_id.as_deref(), Some("small"));
    }

    #[test]
    fn permissions_and_limits_must_be_objects_with_sane_limit_values() {
        let mut array_permissions = valid();
        array_permissions.permissions = serde_json::json!([]);
        assert_eq!(
            validate_config(array_permissions).unwrap_err().field,
            "permissions"
        );

        let mut negative = valid();
        negative.limits = serde_json::json!({ "max_tokens": -1 });
        assert_eq!(validate_config(negative).unwrap_err().field, "limits");

        let mut fractional = valid();
        fractional.limits = serde_json::json!({ "max_tool_calls": 1.5 });
        assert!(validate_config(fractional).is_err());

        let mut good = valid();
        good.limits = serde_json::json!({ "max_tokens": 100, "max_cost_usd": 0.5 });
        assert!(validate_config(good).is_ok());
    }
}
