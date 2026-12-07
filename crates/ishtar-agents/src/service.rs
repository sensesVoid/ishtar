//! Agent use cases (AGT-01): validated create/update with optimistic
//! concurrency and Mem_Gods skill-reference checks.
//!
//! Write path (create and update alike):
//!
//! 1. Validate/normalise the full config ([`validate_config`]).
//! 2. If `skill_ids` is non-empty, resolve them through the
//!    [`SkillRepository`]; unknown or retired ids are rejected with
//!    both partitions (`422 invalid_skill_refs`), and a sidecar failure
//!    is `503 memory_unavailable`. Skill-free writes never touch the
//!    sidecar, so they keep working while memory is down.
//! 3. Persist through the repository, which appends the immutable
//!    version snapshot and the domain event atomically.
//!
//! Because update validates the *merged* config, a retired skill that
//! is already stored still displays on reads but blocks the next save
//! until the user replaces or removes it (ADR-010). Status changes are
//! the deliberate exception: pausing/disabling an agent must never be
//! blocked by a skill catalog outage, so `set_status` skips resolution
//! (it still versions).

use std::sync::Arc;

use ishtar_core::ports::{
    AgentPage, AgentRepoError, AgentRepository, SkillLookup, SkillRepoError, SkillRepository,
    SkillSummary,
};
use ishtar_domain::agent::{Agent, AgentConfig, AgentPatch, AgentSnapshot, AgentStatus};
use uuid::Uuid;

use crate::validation::{ValidationError, validate_config};

/// Default agent list page size.
pub const DEFAULT_LIST_LIMIT: u32 = 50;
/// Maximum agent list page size.
pub const MAX_LIST_LIMIT: u32 = 200;

/// Errors returned by the agent use cases. The API layer maps these to
/// the stable envelopes (`validation_error`, `invalid_skill_refs`,
/// `memory_unavailable`, `version_conflict`, …).
#[derive(Debug, thiserror::Error)]
pub enum AgentServiceError {
    #[error("{message}")]
    Validation { field: String, message: String },
    #[error("invalid skill references: missing {missing:?}, retired {retired:?}")]
    InvalidSkillRefs {
        missing: Vec<i64>,
        retired: Vec<i64>,
    },
    #[error("memory unavailable: {0}")]
    MemoryUnavailable(String),
    #[error("agent {0} not found")]
    NotFound(Uuid),
    #[error("version conflict: expected {expected}, current {current}")]
    VersionConflict { expected: i32, current: i32 },
    #[error("skill {0} not found")]
    SkillNotFound(i64),
    #[error("skill {0} is retired")]
    SkillRetired(i64),
    #[error("repository error: {0}")]
    Repository(String),
}

impl From<ValidationError> for AgentServiceError {
    fn from(error: ValidationError) -> Self {
        Self::Validation {
            field: error.field.to_owned(),
            message: error.message,
        }
    }
}

impl From<SkillRepoError> for AgentServiceError {
    fn from(error: SkillRepoError) -> Self {
        // Any sidecar failure on a skill-referencing write degrades to
        // the stable 503 memory_unavailable envelope: the caller cannot
        // fix a protocol/storage reply, and retrying is the remedy.
        Self::MemoryUnavailable(error.to_string())
    }
}

/// Map a repository error, attributing `NotFound` to `id`.
fn map_repo_error(error: AgentRepoError, id: Uuid) -> AgentServiceError {
    match error {
        AgentRepoError::NotFound => AgentServiceError::NotFound(id),
        AgentRepoError::Validation(message) => AgentServiceError::Validation {
            field: "agent".to_owned(),
            message,
        },
        AgentRepoError::VersionConflict { expected, current } => {
            AgentServiceError::VersionConflict { expected, current }
        }
        AgentRepoError::Database(message) => AgentServiceError::Repository(message),
    }
}

/// Agent CRUD over the repository + skill ports.
pub struct AgentService {
    agents: Arc<dyn AgentRepository>,
    skills: Arc<dyn SkillRepository>,
}

pub type AgentServiceResult<T> = Result<T, AgentServiceError>;

impl AgentService {
    pub fn new(agents: Arc<dyn AgentRepository>, skills: Arc<dyn SkillRepository>) -> Self {
        Self { agents, skills }
    }

    /// Create an agent at version 1 after validation + skill resolution.
    pub async fn create(&self, config: AgentConfig) -> AgentServiceResult<Agent> {
        let config = validate_config(config)?;
        self.resolve_skills(&config.skill_ids).await?;
        self.agents
            .create(config)
            .await
            .map_err(|error| match error {
                AgentRepoError::NotFound => {
                    AgentServiceError::Repository("agent vanished on create".to_owned())
                }
                other => map_repo_error(other, Uuid::nil()),
            })
    }

    /// Fetch one agent or [`AgentServiceError::NotFound`].
    pub async fn get(&self, id: Uuid) -> AgentServiceResult<Agent> {
        let agent = self
            .agents
            .get(id)
            .await
            .map_err(|error| map_repo_error(error, id))?;
        agent.ok_or(AgentServiceError::NotFound(id))
    }

    /// List agents newest first, optionally filtered by status.
    pub async fn list(
        &self,
        status: Option<AgentStatus>,
        cursor: Option<Uuid>,
        limit: Option<u32>,
    ) -> AgentServiceResult<AgentPage> {
        let limit = limit.unwrap_or(DEFAULT_LIST_LIMIT).clamp(1, MAX_LIST_LIMIT);
        self.agents
            .list(status, cursor, limit)
            .await
            .map_err(|error| match error {
                AgentRepoError::Validation(message) => AgentServiceError::Validation {
                    field: "cursor".to_owned(),
                    message,
                },
                other => map_repo_error(other, Uuid::nil()),
            })
    }

    /// Apply a presence-aware patch guarded by `expected_version`.
    /// Every successful update increments the version and appends a
    /// full snapshot (via the repository).
    pub async fn update(
        &self,
        id: Uuid,
        expected_version: i32,
        patch: AgentPatch,
    ) -> AgentServiceResult<Agent> {
        if expected_version < 1 {
            return Err(AgentServiceError::Validation {
                field: "expected_version".to_owned(),
                message: "expected_version must be at least 1".to_owned(),
            });
        }
        let current = self.get(id).await?;
        let candidate = patch.apply_to(&current.config());
        let config = validate_config(candidate)?;
        self.resolve_skills(&config.skill_ids).await?;
        self.agents
            .update(id, expected_version, config)
            .await
            .map_err(|error| map_repo_error(error, id))
    }

    /// Change an agent's status. Versioned like any write; when
    /// `expected_version` is supplied it is enforced. Skill references
    /// are intentionally not re-resolved (see module docs).
    pub async fn set_status(
        &self,
        id: Uuid,
        status: AgentStatus,
        expected_version: Option<i32>,
    ) -> AgentServiceResult<Agent> {
        if let Some(expected) = expected_version
            && expected < 1
        {
            return Err(AgentServiceError::Validation {
                field: "expected_version".to_owned(),
                message: "expected_version must be at least 1".to_owned(),
            });
        }
        self.agents
            .set_status(id, expected_version, status)
            .await
            .map_err(|error| map_repo_error(error, id))
    }

    /// List an agent's immutable version snapshots (ascending).
    pub async fn list_versions(&self, id: Uuid) -> AgentServiceResult<Vec<AgentSnapshot>> {
        self.agents
            .list_versions(id)
            .await
            .map_err(|error| map_repo_error(error, id))
    }

    /// The skill catalog through the resolver (consumer filters).
    pub async fn list_skills(
        &self,
        include_retired: bool,
    ) -> AgentServiceResult<Vec<SkillSummary>> {
        Ok(self.skills.list(include_retired).await?)
    }

    /// Fetch one skill (with body) for the catalog/detail routes.
    pub async fn get_skill(&self, id: i64) -> AgentServiceResult<ishtar_core::ports::SkillDetail> {
        match self.skills.lookup(id).await? {
            SkillLookup::Active(detail) => Ok(detail),
            SkillLookup::Retired => Err(AgentServiceError::SkillRetired(id)),
            SkillLookup::Missing => Err(AgentServiceError::SkillNotFound(id)),
        }
    }

    /// Resolve `ids` against the catalog; unknown/retired ids reject
    /// the write with both partitions. Empty lists never call out.
    async fn resolve_skills(&self, ids: &[i64]) -> AgentServiceResult<()> {
        if ids.is_empty() {
            return Ok(());
        }
        let resolved = self.skills.resolve(ids).await?;
        if !resolved.missing.is_empty() || !resolved.retired.is_empty() {
            return Err(AgentServiceError::InvalidSkillRefs {
                missing: resolved.missing,
                retired: resolved.retired,
            });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ishtar_core::ports::{ResolvedSkills, SkillDetail};
    use ishtar_domain::agent::MemoryScope;
    use std::collections::HashMap;
    use std::sync::Mutex;

    fn config(skill_ids: Vec<i64>) -> AgentConfig {
        AgentConfig {
            name: "Researcher".to_owned(),
            instructions: "Research carefully.".to_owned(),
            skill_ids,
            ..AgentConfig::default()
        }
    }

    fn summary(id: i64, retired: bool) -> SkillSummary {
        SkillSummary {
            id,
            name: format!("skill-{id}"),
            trigger_keys: vec![format!("k{id}")],
            version: 1,
            retired,
        }
    }

    #[derive(Default)]
    struct FakeAgents {
        rows: Mutex<HashMap<Uuid, Agent>>,
        snapshots: Mutex<Vec<AgentSnapshot>>,
    }

    #[async_trait::async_trait]
    impl AgentRepository for FakeAgents {
        async fn create(&self, config: AgentConfig) -> Result<Agent, AgentRepoError> {
            let now = chrono::Utc::now();
            let agent = Agent {
                id: Uuid::now_v7(),
                name: config.name.clone(),
                description: config.description.clone(),
                role: config.role.clone(),
                instructions: config.instructions.clone(),
                model_provider: config.model_provider.clone(),
                model_id: config.model_id.clone(),
                skill_ids: config.skill_ids.clone(),
                memory_scope: config.memory_scope,
                permissions: config.permissions.clone(),
                limits: config.limits.clone(),
                status: config.status,
                version: 1,
                created_at: now,
                updated_at: now,
            };
            self.snapshots.lock().unwrap().push(AgentSnapshot {
                id: Uuid::now_v7(),
                agent_id: agent.id,
                version: 1,
                snapshot: config,
                created_at: now,
            });
            self.rows.lock().unwrap().insert(agent.id, agent.clone());
            Ok(agent)
        }

        async fn get(&self, id: Uuid) -> Result<Option<Agent>, AgentRepoError> {
            Ok(self.rows.lock().unwrap().get(&id).cloned())
        }

        async fn list(
            &self,
            status: Option<AgentStatus>,
            _cursor: Option<Uuid>,
            _limit: u32,
        ) -> Result<AgentPage, AgentRepoError> {
            let mut items: Vec<Agent> = self
                .rows
                .lock()
                .unwrap()
                .values()
                .filter(|agent| status.is_none_or(|status| agent.status == status))
                .cloned()
                .collect();
            items.sort_by_key(|agent| agent.created_at);
            Ok(AgentPage {
                items,
                next_cursor: None,
            })
        }

        async fn update(
            &self,
            id: Uuid,
            expected_version: i32,
            config: AgentConfig,
        ) -> Result<Agent, AgentRepoError> {
            let mut rows = self.rows.lock().unwrap();
            let current = rows.get(&id).ok_or(AgentRepoError::NotFound)?;
            if current.version != expected_version {
                return Err(AgentRepoError::VersionConflict {
                    expected: expected_version,
                    current: current.version,
                });
            }
            let now = chrono::Utc::now();
            let agent = Agent {
                id,
                name: config.name.clone(),
                description: config.description.clone(),
                role: config.role.clone(),
                instructions: config.instructions.clone(),
                model_provider: config.model_provider.clone(),
                model_id: config.model_id.clone(),
                skill_ids: config.skill_ids.clone(),
                memory_scope: config.memory_scope,
                permissions: config.permissions.clone(),
                limits: config.limits.clone(),
                status: config.status,
                version: expected_version + 1,
                created_at: current.created_at,
                updated_at: now,
            };
            self.snapshots.lock().unwrap().push(AgentSnapshot {
                id: Uuid::now_v7(),
                agent_id: id,
                version: agent.version,
                snapshot: config,
                created_at: now,
            });
            rows.insert(id, agent.clone());
            Ok(agent)
        }

        async fn set_status(
            &self,
            id: Uuid,
            expected_version: Option<i32>,
            status: AgentStatus,
        ) -> Result<Agent, AgentRepoError> {
            let current = self.get(id).await?.ok_or(AgentRepoError::NotFound)?;
            if let Some(expected) = expected_version
                && expected != current.version
            {
                return Err(AgentRepoError::VersionConflict {
                    expected,
                    current: current.version,
                });
            }
            let patch = AgentPatch {
                status: Some(status),
                ..AgentPatch::default()
            };
            self.update(id, current.version, patch.apply_to(&current.config()))
                .await
        }

        async fn list_versions(&self, id: Uuid) -> Result<Vec<AgentSnapshot>, AgentRepoError> {
            if !self.rows.lock().unwrap().contains_key(&id) {
                return Err(AgentRepoError::NotFound);
            }
            Ok(self
                .snapshots
                .lock()
                .unwrap()
                .iter()
                .filter(|snapshot| snapshot.agent_id == id)
                .cloned()
                .collect())
        }
    }

    struct FakeSkills {
        catalog: Mutex<Vec<SkillSummary>>,
        down: std::sync::atomic::AtomicBool,
    }

    impl FakeSkills {
        fn new() -> Self {
            Self {
                catalog: Mutex::new(vec![summary(7, false), summary(3, false)]),
                down: std::sync::atomic::AtomicBool::new(false),
            }
        }
        fn retire(&self, id: i64) {
            let mut catalog = self.catalog.lock().unwrap();
            for skill in catalog.iter_mut().filter(|skill| skill.id == id) {
                skill.retired = true;
            }
        }
        fn set_down(&self, down: bool) {
            self.down.store(down, std::sync::atomic::Ordering::SeqCst);
        }
    }

    #[async_trait::async_trait]
    impl SkillRepository for FakeSkills {
        async fn list(&self, include_retired: bool) -> Result<Vec<SkillSummary>, SkillRepoError> {
            if self.down.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(SkillRepoError::Unavailable("down".to_owned()));
            }
            let catalog = self.catalog.lock().unwrap();
            Ok(catalog
                .iter()
                .filter(|skill| include_retired || !skill.retired)
                .cloned()
                .collect())
        }

        async fn resolve(&self, ids: &[i64]) -> Result<ResolvedSkills, SkillRepoError> {
            if self.down.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(SkillRepoError::Unavailable("down".to_owned()));
            }
            let catalog = self.catalog.lock().unwrap();
            let mut resolved = ResolvedSkills::default();
            for id in ids {
                match catalog.iter().find(|skill| skill.id == *id) {
                    None => resolved.missing.push(*id),
                    Some(skill) if skill.retired => resolved.retired.push(*id),
                    Some(skill) => resolved.found.push(skill.clone()),
                }
            }
            Ok(resolved)
        }

        async fn lookup(&self, id: i64) -> Result<SkillLookup, SkillRepoError> {
            if self.down.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(SkillRepoError::Unavailable("down".to_owned()));
            }
            let catalog = self.catalog.lock().unwrap();
            match catalog.iter().find(|skill| skill.id == id) {
                None => Ok(SkillLookup::Missing),
                Some(skill) if skill.retired => Ok(SkillLookup::Retired),
                Some(skill) => Ok(SkillLookup::Active(SkillDetail {
                    id: skill.id,
                    name: skill.name.clone(),
                    body: format!("body-{}", skill.id),
                    pattern: None,
                    confidence_floor: None,
                    trigger_keys: skill.trigger_keys.clone(),
                    version: skill.version,
                    retired: false,
                })),
            }
        }
    }

    fn service() -> (AgentService, Arc<FakeSkills>) {
        let skills = Arc::new(FakeSkills::new());
        let skills_dyn: Arc<dyn SkillRepository> = skills.clone();
        (
            AgentService::new(Arc::new(FakeAgents::default()), skills_dyn),
            skills,
        )
    }

    #[tokio::test]
    async fn create_dedupes_and_resolves_valid_skills() {
        let (service, _) = service();
        let agent = service.create(config(vec![7, 3, 7])).await.unwrap();
        assert_eq!(agent.skill_ids, vec![7, 3]);
        assert_eq!(agent.version, 1);
    }

    #[tokio::test]
    async fn create_rejects_unknown_and_retired_with_partitions() {
        let (service, skills) = service();
        skills.retire(3);
        let error = service.create(config(vec![7, 99, 3])).await.unwrap_err();
        assert!(matches!(
            error,
            AgentServiceError::InvalidSkillRefs { missing, retired }
                if missing == vec![99] && retired == vec![3]
        ));
    }

    #[tokio::test]
    async fn sidecar_down_blocks_skill_writes_but_not_skill_free_ones() {
        let (service, skills) = service();
        skills.set_down(true);
        let error = service.create(config(vec![7])).await.unwrap_err();
        assert!(matches!(error, AgentServiceError::MemoryUnavailable(_)));

        let agent = service.create(config(vec![])).await.unwrap();
        assert_eq!(agent.version, 1);
    }

    #[tokio::test]
    async fn update_appends_snapshot_and_stale_version_conflicts() {
        let (service, _) = service();
        let agent = service.create(config(vec![7])).await.unwrap();

        let patch = AgentPatch {
            name: Some("Senior Researcher".to_owned()),
            skill_ids: Some(vec![3, 7]),
            ..AgentPatch::default()
        };
        let updated = service.update(agent.id, 1, patch).await.unwrap();
        assert_eq!(updated.version, 2);
        assert_eq!(updated.skill_ids, vec![3, 7]);

        let versions = service.list_versions(agent.id).await.unwrap();
        assert_eq!(versions.len(), 2);
        assert_eq!(versions[0].snapshot.skill_ids, vec![7], "v1 untouched");
        assert_eq!(versions[1].snapshot.skill_ids, vec![3, 7]);

        let error = service
            .update(agent.id, 1, AgentPatch::default())
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            AgentServiceError::VersionConflict {
                expected: 1,
                current: 2
            }
        ));
        assert_eq!(
            service.list_versions(agent.id).await.unwrap().len(),
            2,
            "stale update appends nothing"
        );
    }

    #[tokio::test]
    async fn retired_stored_skill_blocks_resave_until_removed() {
        let (service, skills) = service();
        let agent = service.create(config(vec![7])).await.unwrap();
        skills.retire(7);

        // Reads still show the stored reference.
        assert_eq!(service.get(agent.id).await.unwrap().skill_ids, vec![7]);

        let unchanged = AgentPatch {
            name: Some("Renamed".to_owned()),
            ..AgentPatch::default()
        };
        let error = service.update(agent.id, 1, unchanged).await.unwrap_err();
        assert!(matches!(
            error,
            AgentServiceError::InvalidSkillRefs { ref retired, .. } if retired == &vec![7]
        ));

        let remove = AgentPatch {
            skill_ids: Some(vec![]),
            ..AgentPatch::default()
        };
        let updated = service.update(agent.id, 1, remove).await.unwrap();
        assert_eq!(updated.skill_ids, Vec::<i64>::new());
    }

    #[tokio::test]
    async fn set_status_versions_without_skill_resolution() {
        let (service, skills) = service();
        let agent = service.create(config(vec![7])).await.unwrap();
        skills.retire(7);
        skills.set_down(true);

        let paused = service
            .set_status(agent.id, AgentStatus::Paused, Some(1))
            .await
            .unwrap();
        assert_eq!(paused.status, AgentStatus::Paused);
        assert_eq!(paused.version, 2);
        assert_eq!(paused.memory_scope, MemoryScope::Project);

        let error = service
            .set_status(agent.id, AgentStatus::Active, Some(1))
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            AgentServiceError::VersionConflict { current: 2, .. }
        ));
    }

    #[tokio::test]
    async fn validation_rejects_blank_name_pairing_and_bad_json() {
        let (service, _) = service();

        let mut blank = config(vec![]);
        blank.name = "  ".to_owned();
        assert!(matches!(
            service.create(blank).await.unwrap_err(),
            AgentServiceError::Validation { ref field, .. } if field == "name"
        ));

        let mut unpaired = config(vec![]);
        unpaired.model_provider = Some("opencode".to_owned());
        assert!(service.create(unpaired).await.is_err());

        let mut bad_permissions = config(vec![]);
        bad_permissions.permissions = serde_json::json!(["web"]);
        assert!(matches!(
            service.create(bad_permissions).await.unwrap_err(),
            AgentServiceError::Validation { ref field, .. } if field == "permissions"
        ));
    }

    #[tokio::test]
    async fn unknown_agent_is_not_found() {
        let (service, _) = service();
        let id = Uuid::now_v7();
        assert!(matches!(
            service.get(id).await.unwrap_err(),
            AgentServiceError::NotFound(found) if found == id
        ));
        assert!(service.list_versions(id).await.is_err());
    }
}
