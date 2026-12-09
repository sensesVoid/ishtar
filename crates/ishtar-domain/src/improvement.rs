//! Controlled agent-improvement domain types (EXT-01): a *proposed*
//! patch to an agent's proposable configuration, its lifecycle status,
//! and the dry-run evaluation cases it is measured against.
//!
//! Only `instructions`, `skill_ids`, `tools`, and
//! `limits.max_tool_calls` are proposable (see `ishtar-agents`). This
//! crate carries the plain data shapes; validation lives in the
//! agents service layer.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

/// Lifecycle of one improvement proposal. `published` is terminal and
/// immutable; `testing` is the transient evaluation state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImprovementStatus {
    #[default]
    Proposed,
    Testing,
    Approved,
    Rejected,
    Published,
}

impl ImprovementStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Proposed => "proposed",
            Self::Testing => "testing",
            Self::Approved => "approved",
            Self::Rejected => "rejected",
            Self::Published => "published",
        }
    }

    /// Parse the stored `TEXT` value; unknown values fall back to
    /// `Proposed` so a future status never breaks reads (writes are
    /// constrained by the DB check).
    pub fn from_db(value: &str) -> Self {
        Self::parse(value).unwrap_or(Self::Proposed)
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "proposed" => Some(Self::Proposed),
            "testing" => Some(Self::Testing),
            "approved" => Some(Self::Approved),
            "rejected" => Some(Self::Rejected),
            "published" => Some(Self::Published),
            _ => None,
        }
    }
}

/// The typed proposable patch: only present fields change anything.
/// `instructions: None` (absent or explicit `null` upstream) leaves the
/// agent's instructions unchanged. `tools` holds stable registry keys
/// and may only retain/remove existing enabled assignments (enforced
/// in the agents service, never here).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Proposal {
    pub instructions: Option<String>,
    pub skill_ids: Option<Vec<i64>>,
    pub tools: Option<Vec<String>>,
    /// The only proposable limit key.
    pub max_tool_calls: Option<u64>,
    /// Rationale-like free text; never applied to the agent.
    pub notes: Option<String>,
}

impl Proposal {
    /// Serialize the patch for storage: only present fields appear.
    pub fn to_value(&self) -> Value {
        let mut object = serde_json::Map::new();
        if let Some(instructions) = &self.instructions {
            object.insert(
                "instructions".to_owned(),
                Value::String(instructions.clone()),
            );
        }
        if let Some(skill_ids) = &self.skill_ids {
            object.insert(
                "skill_ids".to_owned(),
                serde_json::to_value(skill_ids).unwrap_or(Value::Null),
            );
        }
        if let Some(tools) = &self.tools {
            object.insert(
                "tools".to_owned(),
                serde_json::to_value(tools).unwrap_or(Value::Null),
            );
        }
        if let Some(max_tool_calls) = self.max_tool_calls {
            object.insert(
                "limits".to_owned(),
                serde_json::json!({ "max_tool_calls": max_tool_calls }),
            );
        }
        if let Some(notes) = &self.notes {
            object.insert("notes".to_owned(), Value::String(notes.clone()));
        }
        Value::Object(object)
    }

    /// Whether the patch carries no field at all.
    pub fn is_blank(&self) -> bool {
        self.instructions.is_none()
            && self.skill_ids.is_none()
            && self.tools.is_none()
            && self.max_tool_calls.is_none()
            && self.notes.is_none()
    }
}

/// One stored improvement proposal.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgentImprovement {
    pub id: Uuid,
    pub agent_id: Uuid,
    pub base_version: i32,
    pub status: ImprovementStatus,
    /// The validated proposable patch, as stored JSON.
    pub proposal: Value,
    pub rationale: String,
    /// The dry-run evaluation report, once evaluated.
    pub eval: Option<Value>,
    /// Scrubbed human decision reason (approve/reject), when given.
    pub decision_reason: Option<String>,
    pub created_at: DateTime<Utc>,
    pub decided_at: Option<DateTime<Utc>>,
    pub decided_by: Option<String>,
}

/// Input to persist a new proposal (already validated).
#[derive(Clone, Debug, PartialEq)]
pub struct NewImprovement {
    pub agent_id: Uuid,
    pub base_version: i32,
    pub proposal: Value,
    pub rationale: String,
}

/// One dry-run evaluation case.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EvalCase {
    pub id: Uuid,
    pub name: String,
    pub agent_id: Option<Uuid>,
    pub objective: String,
    pub success_criteria: Value,
    pub fixture: Value,
    pub enabled: bool,
}

/// Input to create an evaluation case (already validated/scrubbed).
#[derive(Clone, Debug, PartialEq)]
pub struct NewEvalCase {
    pub name: String,
    pub agent_id: Option<Uuid>,
    pub objective: String,
    pub success_criteria: Value,
    pub fixture: Value,
    pub enabled: bool,
}

/// A bounded task summary used to ground proposal generation and
/// post-publish monitoring. Raw fields are scrubbed/bounded by the
/// agents service before they reach a prompt or a response.
#[derive(Clone, Debug, PartialEq)]
pub struct ImprovementTaskSummary {
    pub id: Uuid,
    pub agent_id: Uuid,
    /// Uppercase outer task status (`FAILED`, `COMPLETED`, …).
    pub status: String,
    pub objective: String,
    pub success_criteria: Value,
    pub error: Option<Value>,
    pub created_at: DateTime<Utc>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_round_trips_and_unknown_falls_back() {
        for (text, status) in [
            ("proposed", ImprovementStatus::Proposed),
            ("testing", ImprovementStatus::Testing),
            ("approved", ImprovementStatus::Approved),
            ("rejected", ImprovementStatus::Rejected),
            ("published", ImprovementStatus::Published),
        ] {
            assert_eq!(status.as_str(), text);
            assert_eq!(ImprovementStatus::parse(text), Some(status));
            assert_eq!(
                serde_json::to_value(status).unwrap(),
                serde_json::json!(text)
            );
        }
        assert_eq!(ImprovementStatus::parse("bogus"), None);
        assert_eq!(
            ImprovementStatus::from_db("bogus"),
            ImprovementStatus::Proposed
        );
    }

    #[test]
    fn proposal_serializes_only_present_fields() {
        let proposal = Proposal {
            instructions: Some("New.".to_owned()),
            skill_ids: Some(vec![3]),
            tools: Some(vec!["web.search".to_owned()]),
            max_tool_calls: Some(10),
            notes: Some("why".to_owned()),
        };
        assert_eq!(
            proposal.to_value(),
            serde_json::json!({
                "instructions": "New.",
                "skill_ids": [3],
                "tools": ["web.search"],
                "limits": { "max_tool_calls": 10 },
                "notes": "why",
            })
        );
        assert!(!proposal.is_blank());
        assert!(Proposal::default().is_blank());
        assert_eq!(Proposal::default().to_value(), serde_json::json!({}));
    }
}
