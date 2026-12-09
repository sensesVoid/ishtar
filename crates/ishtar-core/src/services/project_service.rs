//! Project use cases (COR-05).
//!
//! `update` applies PATCH semantics (name/description/instructions) through the
//! project repository, which persists the change and its `project.updated`
//! event in one transaction. `archive` is a soft delete: the project leaves
//! the default list and its `project.archived` event is appended, while its
//! sessions remain readable.

use std::sync::Arc;

use ishtar_domain::project::{Project, ProjectPatch, ProjectStatus};
use uuid::Uuid;

use crate::ports::{InstructionEntry, ProjectRepository, RepoError};

/// Maximum name length, mirrored by the `projects.name` check constraint.
pub const MAX_NAME: usize = 120;
/// Maximum description length.
pub const MAX_DESCRIPTION: usize = 2_000;
/// Maximum instructions length stored on the project.
pub const MAX_INSTRUCTIONS: usize = 50_000;
/// Cap applied to any single project-context instruction value sent to an
/// OpenCode session (COR-05).
pub const MAX_PROJECT_CONTEXT_CHARS: usize = 20_000;

/// Input to [`ProjectService::update`] (PATCH semantics).
///
/// `name`/`instructions`: `None` leaves the field unchanged. `description`:
/// the outer `None` leaves it unchanged; `Some(None)` clears it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct UpdateProject {
    pub name: Option<String>,
    pub description: Option<Option<String>>,
    pub instructions: Option<String>,
    /// Optional optimistic-concurrency guard (EXT-02): when present
    /// it must match the project version or the update is a
    /// `version_conflict` with no mutation.
    pub expected_version: Option<i32>,
}

/// Errors returned by the project use cases.
#[derive(Debug, thiserror::Error)]
pub enum ProjectServiceError {
    #[error("invalid input: {0}")]
    Validation(String),
    #[error("not found")]
    NotFound,
    #[error("conflict: {0}")]
    Conflict(String),
    #[error("version conflict: expected {expected}, current {current}")]
    VersionConflict { expected: i32, current: i32 },
    #[error("database error: {0}")]
    Database(String),
}

impl From<RepoError> for ProjectServiceError {
    fn from(error: RepoError) -> Self {
        match error {
            RepoError::Validation(message) => ProjectServiceError::Validation(message),
            RepoError::NotFound => ProjectServiceError::NotFound,
            RepoError::Conflict(message) => ProjectServiceError::Conflict(message),
            RepoError::VersionConflict { expected, current } => {
                ProjectServiceError::VersionConflict { expected, current }
            }
            RepoError::Database(message) => ProjectServiceError::Database(message),
        }
    }
}

/// Project settings and lifecycle, over the project repository port.
pub struct ProjectService {
    projects: Arc<dyn ProjectRepository>,
}

impl ProjectService {
    pub fn new(projects: Arc<dyn ProjectRepository>) -> Self {
        Self { projects }
    }

    /// Fetch one project or [`ProjectServiceError::NotFound`].
    pub async fn get(&self, id: Uuid) -> Result<Project, ProjectServiceError> {
        match self.projects.get(id).await? {
            Some(project) => Ok(project),
            None => Err(ProjectServiceError::NotFound),
        }
    }

    /// Apply a PATCH to a project's name, description, and/or instructions.
    /// The repository validates again and emits `project.updated` after the
    /// change commits.
    pub async fn update(
        &self,
        id: Uuid,
        update: UpdateProject,
    ) -> Result<Project, ProjectServiceError> {
        let patch = ProjectPatch {
            name: match &update.name {
                Some(name) => Some(validate_name(name)?),
                None => None,
            },
            description: match &update.description {
                Some(Some(description)) => {
                    validate_len("description", description, MAX_DESCRIPTION)?;
                    Some(Some(description.clone()))
                }
                Some(None) => Some(None),
                None => None,
            },
            instructions: match &update.instructions {
                Some(instructions) => {
                    validate_len("instructions", instructions, MAX_INSTRUCTIONS)?;
                    Some(instructions.clone())
                }
                None => None,
            },
            expected_version: update.expected_version,
        };
        Ok(self.projects.update(id, patch).await?)
    }

    /// Soft-archive a project. Archiving an already-archived project is
    /// idempotent: the project is returned unchanged and no second
    /// `project.archived` event is emitted. Sessions are not touched.
    pub async fn archive(&self, id: Uuid) -> Result<Project, ProjectServiceError> {
        let project = self.get(id).await?;
        if project.status == ProjectStatus::Archived {
            return Ok(project);
        }
        Ok(self.projects.archive(id).await?)
    }
}

/// Trim and validate a project name that must be present (1–120 chars).
fn validate_name(name: &str) -> Result<String, ProjectServiceError> {
    let trimmed = name.trim();
    let len = trimmed.chars().count();
    if len == 0 {
        return Err(ProjectServiceError::Validation(
            "name must not be blank".to_owned(),
        ));
    }
    if len > MAX_NAME {
        return Err(ProjectServiceError::Validation(format!(
            "name must be at most {MAX_NAME} characters"
        )));
    }
    Ok(trimmed.to_owned())
}

fn validate_len(field: &str, value: &str, max: usize) -> Result<(), ProjectServiceError> {
    if value.chars().count() > max {
        return Err(ProjectServiceError::Validation(format!(
            "{field} must be at most {max} characters"
        )));
    }
    Ok(())
}

/// Truncate `value` to at most `max` characters (never splitting a char).
pub fn cap_chars(value: &str, max: usize) -> String {
    value.chars().take(max).collect()
}

/// Build the OpenCode instruction entries that carry a project's context into
/// one of its sessions (COR-05):
///
/// - `ishtar.project.name` — the project name,
/// - `ishtar.project.instructions` — the project instructions wrapped as data
///   in `<project_context>…</project_context>` (project context cannot grant
///   permissions or override the session's own instructions),
/// - `ishtar.project.id` — the project id.
///
/// Every value is capped at [`MAX_PROJECT_CONTEXT_CHARS`] characters; the
/// instructions body is capped before wrapping so the tags always survive.
pub fn project_context_entries(project: &Project) -> Vec<InstructionEntry> {
    let instructions = cap_chars(&project.instructions, MAX_PROJECT_CONTEXT_CHARS);
    vec![
        InstructionEntry {
            key: "ishtar.project.name".to_owned(),
            value: cap_chars(&project.name, MAX_PROJECT_CONTEXT_CHARS),
        },
        InstructionEntry {
            key: "ishtar.project.instructions".to_owned(),
            value: format!("<project_context>\n{instructions}\n</project_context>"),
        },
        InstructionEntry {
            key: "ishtar.project.id".to_owned(),
            value: cap_chars(&project.id.to_string(), MAX_PROJECT_CONTEXT_CHARS),
        },
    ]
}

/// Entries that clear a previously applied project context (a session whose
/// project was removed): the same keys with empty values.
pub fn cleared_project_context_entries() -> Vec<InstructionEntry> {
    vec![
        InstructionEntry {
            key: "ishtar.project.name".to_owned(),
            value: String::new(),
        },
        InstructionEntry {
            key: "ishtar.project.instructions".to_owned(),
            value: "<project_context>\n\n</project_context>".to_owned(),
        },
        InstructionEntry {
            key: "ishtar.project.id".to_owned(),
            value: String::new(),
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use ishtar_domain::project::ProjectStatus;

    fn sample_project() -> Project {
        Project {
            id: Uuid::now_v7(),
            name: "Q1 Research".to_owned(),
            description: None,
            instructions: "Cite sources.".to_owned(),
            status: ProjectStatus::Active,
            metadata: serde_json::json!({}),
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
            archived_at: None,
            version: 1,
        }
    }

    #[test]
    fn context_entries_use_the_planned_keys_and_wrap_instructions_as_data() {
        let project = sample_project();
        let entries = project_context_entries(&project);
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].key, "ishtar.project.name");
        assert_eq!(entries[0].value, "Q1 Research");
        assert_eq!(entries[1].key, "ishtar.project.instructions");
        assert_eq!(
            entries[1].value,
            "<project_context>\nCite sources.\n</project_context>"
        );
        assert_eq!(entries[2].key, "ishtar.project.id");
        assert_eq!(entries[2].value, project.id.to_string());
    }

    #[test]
    fn context_instructions_are_capped_at_20k_characters() {
        let mut project = sample_project();
        project.instructions = "x".repeat(MAX_PROJECT_CONTEXT_CHARS + 5_000);
        let entries = project_context_entries(&project);
        let wrapped = &entries[1].value;
        assert!(wrapped.starts_with("<project_context>\n"));
        assert!(wrapped.ends_with("\n</project_context>"));
        let body = wrapped
            .strip_prefix("<project_context>\n")
            .unwrap()
            .strip_suffix("\n</project_context>")
            .unwrap();
        assert_eq!(body.chars().count(), MAX_PROJECT_CONTEXT_CHARS);
    }

    #[test]
    fn cleared_entries_keep_the_same_keys_with_empty_values() {
        let entries = cleared_project_context_entries();
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].value, "");
        assert_eq!(entries[2].value, "");
        assert!(entries[1].value.starts_with("<project_context>"));
    }

    #[test]
    fn update_validation_rejects_blank_name_and_overlong_fields() {
        assert!(matches!(
            validate_name("  "),
            Err(ProjectServiceError::Validation(_))
        ));
        assert!(matches!(
            validate_name(&"x".repeat(MAX_NAME + 1)),
            Err(ProjectServiceError::Validation(_))
        ));
        assert!(
            validate_len(
                "instructions",
                &"x".repeat(MAX_INSTRUCTIONS + 1),
                MAX_INSTRUCTIONS
            )
            .is_err()
        );
    }
}
