//! Agent entities (AGT-01, ADR-010): ISHTAR owns agent definitions in
//! Postgres. An agent config references Mem_Gods skills by id only
//! (`skill_ids`); skill names, bodies, and triggers are never copied into
//! ISHTAR state. Every successful write appends an immutable
//! [`AgentSnapshot`] and bumps `version` (optimistic concurrency).

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

/// Maximum number of Mem_Gods skill references one agent may carry.
pub const MAX_SKILLS_PER_AGENT: usize = 64;

/// Lifecycle status of an agent.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentStatus {
    #[default]
    Active,
    Paused,
    Disabled,
}

impl AgentStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            AgentStatus::Active => "active",
            AgentStatus::Paused => "paused",
            AgentStatus::Disabled => "disabled",
        }
    }

    /// Parse the stored `TEXT` value. Unknown values fall back to
    /// `Active` so a future status never breaks reads; writes are
    /// constrained by the DB check and service validation.
    pub fn from_db(value: &str) -> Self {
        Self::parse(value).unwrap_or(AgentStatus::Active)
    }

    /// Parse a user-supplied status strictly.
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "active" => Some(AgentStatus::Active),
            "paused" => Some(AgentStatus::Paused),
            "disabled" => Some(AgentStatus::Disabled),
            _ => None,
        }
    }
}

impl std::str::FromStr for AgentStatus {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::parse(value).ok_or_else(|| format!("unknown agent status {value:?}"))
    }
}

/// Which Mem_Gods scopes an agent's execution recalls from (AGT-03 will
/// consume this; AGT-01 only validates and stores it).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryScope {
    Global,
    #[default]
    Project,
    Required,
}

impl MemoryScope {
    pub fn as_str(self) -> &'static str {
        match self {
            MemoryScope::Global => "global",
            MemoryScope::Project => "project",
            MemoryScope::Required => "required",
        }
    }

    /// Parse the stored `TEXT` value; unknown values fall back to
    /// `Project` (the default) so reads never break.
    pub fn from_db(value: &str) -> Self {
        Self::parse(value).unwrap_or(MemoryScope::Project)
    }

    /// Parse a user-supplied scope strictly.
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "global" => Some(MemoryScope::Global),
            "project" => Some(MemoryScope::Project),
            "required" => Some(MemoryScope::Required),
            _ => None,
        }
    }
}

impl std::str::FromStr for MemoryScope {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::parse(value).ok_or_else(|| format!("unknown memory scope {value:?}"))
    }
}

/// The full agent configuration: every field that a version snapshot
/// captures and that an update may change. `skill_ids` holds Mem_Gods
/// skill ids only (max [`MAX_SKILLS_PER_AGENT`], order preserved).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgentConfig {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    pub instructions: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
    #[serde(default)]
    pub skill_ids: Vec<i64>,
    #[serde(default)]
    pub memory_scope: MemoryScope,
    #[serde(default)]
    pub permissions: Value,
    #[serde(default)]
    pub limits: Value,
    #[serde(default)]
    pub status: AgentStatus,
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            name: String::new(),
            description: None,
            role: None,
            instructions: String::new(),
            model_provider: None,
            model_id: None,
            skill_ids: Vec::new(),
            memory_scope: MemoryScope::Project,
            permissions: Value::Object(Default::default()),
            limits: Value::Object(Default::default()),
            status: AgentStatus::Active,
        }
    }
}

/// A persisted agent: its current config plus identity, optimistic
/// concurrency `version`, and timestamps.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Agent {
    pub id: Uuid,
    pub name: String,
    pub description: Option<String>,
    pub role: Option<String>,
    pub instructions: String,
    pub model_provider: Option<String>,
    pub model_id: Option<String>,
    pub skill_ids: Vec<i64>,
    pub memory_scope: MemoryScope,
    pub permissions: Value,
    pub limits: Value,
    pub status: AgentStatus,
    pub version: i32,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl Agent {
    /// The agent's current configuration (the shape snapshots store).
    pub fn config(&self) -> AgentConfig {
        AgentConfig {
            name: self.name.clone(),
            description: self.description.clone(),
            role: self.role.clone(),
            instructions: self.instructions.clone(),
            model_provider: self.model_provider.clone(),
            model_id: self.model_id.clone(),
            skill_ids: self.skill_ids.clone(),
            memory_scope: self.memory_scope,
            permissions: self.permissions.clone(),
            limits: self.limits.clone(),
            status: self.status,
        }
    }
}

/// One immutable entry in an agent's version history: the full config
/// as of that version. Published versions are never rewritten.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgentSnapshot {
    /// Row id of the `agent_versions` entry.
    pub id: Uuid,
    pub agent_id: Uuid,
    pub version: i32,
    pub snapshot: AgentConfig,
    pub created_at: DateTime<Utc>,
}

/// Presence-aware PATCH input for an agent update. `None` leaves a field
/// unchanged; `Some(None)` on the optional text fields clears them.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AgentPatch {
    pub name: Option<String>,
    pub description: Option<Option<String>>,
    pub role: Option<Option<String>>,
    pub instructions: Option<String>,
    pub model_provider: Option<Option<String>>,
    pub model_id: Option<Option<String>>,
    pub skill_ids: Option<Vec<i64>>,
    pub memory_scope: Option<MemoryScope>,
    pub permissions: Option<Value>,
    pub limits: Option<Value>,
    pub status: Option<AgentStatus>,
}

impl AgentPatch {
    /// Apply this patch on top of `current`, producing the full
    /// candidate config (validation happens in the service).
    pub fn apply_to(&self, current: &AgentConfig) -> AgentConfig {
        let mut next = current.clone();
        if let Some(name) = &self.name {
            next.name = name.clone();
        }
        if let Some(description) = &self.description {
            next.description = description.clone();
        }
        if let Some(role) = &self.role {
            next.role = role.clone();
        }
        if let Some(instructions) = &self.instructions {
            next.instructions = instructions.clone();
        }
        if let Some(model_provider) = &self.model_provider {
            next.model_provider = model_provider.clone();
        }
        if let Some(model_id) = &self.model_id {
            next.model_id = model_id.clone();
        }
        if let Some(skill_ids) = &self.skill_ids {
            next.skill_ids = skill_ids.clone();
        }
        if let Some(memory_scope) = self.memory_scope {
            next.memory_scope = memory_scope;
        }
        if let Some(permissions) = &self.permissions {
            next.permissions = permissions.clone();
        }
        if let Some(limits) = &self.limits {
            next.limits = limits.clone();
        }
        if let Some(status) = self.status {
            next.status = status;
        }
        next
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_and_scope_serialize_and_parse_as_snake_case() {
        assert_eq!(
            serde_json::to_string(&AgentStatus::Paused).unwrap(),
            "\"paused\""
        );
        assert_eq!(AgentStatus::parse("disabled"), Some(AgentStatus::Disabled));
        assert_eq!(AgentStatus::parse("bogus"), None);
        assert_eq!(AgentStatus::from_db("bogus"), AgentStatus::Active);

        assert_eq!(MemoryScope::Required.as_str(), "required");
        assert_eq!(MemoryScope::parse("global"), Some(MemoryScope::Global));
        assert_eq!(MemoryScope::parse("tenant"), None);
        assert_eq!(MemoryScope::from_db("tenant"), MemoryScope::Project);
        assert_eq!(
            serde_json::to_value(MemoryScope::Project).unwrap(),
            serde_json::json!("project")
        );
    }

    #[test]
    fn patch_merges_presence_aware_fields_and_clears_optionals() {
        let current = AgentConfig {
            name: "A".to_owned(),
            description: Some("old".to_owned()),
            role: Some("analyst".to_owned()),
            instructions: "Do it.".to_owned(),
            model_provider: Some("opencode".to_owned()),
            model_id: Some("small".to_owned()),
            skill_ids: vec![7],
            memory_scope: MemoryScope::Project,
            permissions: serde_json::json!({}),
            limits: serde_json::json!({}),
            status: AgentStatus::Active,
        };
        let patch = AgentPatch {
            name: Some("B".to_owned()),
            description: Some(None),
            role: None,
            instructions: None,
            model_provider: None,
            model_id: Some(None),
            skill_ids: Some(vec![3]),
            memory_scope: Some(MemoryScope::Required),
            permissions: None,
            limits: Some(serde_json::json!({ "max_tokens": 10 })),
            status: Some(AgentStatus::Paused),
        };
        let next = patch.apply_to(&current);
        assert_eq!(next.name, "B");
        assert_eq!(next.description, None, "Some(None) clears");
        assert_eq!(
            next.role.as_deref(),
            Some("analyst"),
            "None leaves unchanged"
        );
        assert_eq!(next.model_provider.as_deref(), Some("opencode"));
        assert_eq!(next.model_id, None);
        assert_eq!(next.skill_ids, vec![3]);
        assert_eq!(next.memory_scope, MemoryScope::Required);
        assert_eq!(next.limits["max_tokens"], 10);
        assert_eq!(next.status, AgentStatus::Paused);
    }

    #[test]
    fn config_defaults_are_the_stored_defaults() {
        let config = AgentConfig::default();
        assert_eq!(config.memory_scope, MemoryScope::Project);
        assert_eq!(config.status, AgentStatus::Active);
        assert_eq!(config.permissions, serde_json::json!({}));
        assert_eq!(config.limits, serde_json::json!({}));
    }
}
