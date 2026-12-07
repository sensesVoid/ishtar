//! Sidecar-backed [`SkillRepository`] (AGT-01).
//!
//! [`MemorySkillResolver`] adapts the core [`MemoryPort`] skill reads
//! (`list_skills` / `get_skill`, always the global Mem_Gods database via
//! the supervised sidecar) to the AGT-01 port. There is no direct
//! SQLite access and no skill data is cached: every call goes to the
//! sidecar, and `resolve` partitions ids from summaries only — bodies
//! are loaded only by `lookup`.

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use ishtar_core::ports::{
    MemoryPort, ResolvedSkills, SkillLookup, SkillRepoError, SkillRepository, SkillSummary,
};

/// [`SkillRepository`] backed by the Mem_Gods sidecar through
/// [`MemoryPort`]. With no port wired (`unavailable`), every read fails
/// as memory-unavailable — except `resolve` of an empty id list, which
/// stays a no-op so skill-free agent writes keep working.
#[derive(Clone)]
pub struct MemorySkillResolver {
    memory: Option<Arc<dyn MemoryPort>>,
}

impl MemorySkillResolver {
    /// Wire the resolver to a memory port (the sidecar adapter).
    pub fn new(memory: Arc<dyn MemoryPort>) -> Self {
        Self {
            memory: Some(memory),
        }
    }

    /// A resolver with no memory behind it: skill reads are unavailable,
    /// skill-free writes still succeed.
    pub fn unavailable() -> Self {
        Self { memory: None }
    }

    async fn catalog(&self) -> Result<Vec<SkillSummary>, SkillRepoError> {
        let Some(memory) = &self.memory else {
            return Err(SkillRepoError::Unavailable(
                "memory is not configured".to_owned(),
            ));
        };
        Ok(memory.list_skills().await?)
    }
}

#[async_trait]
impl SkillRepository for MemorySkillResolver {
    async fn list(&self, include_retired: bool) -> Result<Vec<SkillSummary>, SkillRepoError> {
        let catalog = self.catalog().await?;
        if include_retired {
            Ok(catalog)
        } else {
            Ok(catalog.into_iter().filter(|skill| !skill.retired).collect())
        }
    }

    async fn resolve(&self, ids: &[i64]) -> Result<ResolvedSkills, SkillRepoError> {
        if ids.is_empty() {
            // No sidecar call: agent writes without skill refs must not
            // fail just because memory is down.
            return Ok(ResolvedSkills::default());
        }
        let by_id: HashMap<i64, SkillSummary> = self
            .catalog()
            .await?
            .into_iter()
            .map(|skill| (skill.id, skill))
            .collect();
        let mut resolved = ResolvedSkills::default();
        for id in ids {
            match by_id.get(id) {
                None => resolved.missing.push(*id),
                Some(skill) if skill.retired => resolved.retired.push(*id),
                Some(skill) => resolved.found.push(skill.clone()),
            }
        }
        Ok(resolved)
    }

    async fn lookup(&self, id: i64) -> Result<SkillLookup, SkillRepoError> {
        let Some(memory) = &self.memory else {
            return Err(SkillRepoError::Unavailable(
                "memory is not configured".to_owned(),
            ));
        };
        match memory.get_skill(id).await? {
            None => Ok(SkillLookup::Missing),
            Some(detail) if detail.retired => Ok(SkillLookup::Retired),
            Some(detail) => Ok(SkillLookup::Active(detail)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ishtar_core::ports::{
        MemoryError, MemoryItem, RecallPacket, RecallRequest, ScopeRef, SkillDetail,
    };
    use std::sync::atomic::{AtomicBool, Ordering};

    struct FakeMemory {
        catalog: Vec<SkillSummary>,
        details: HashMap<i64, SkillDetail>,
        down: AtomicBool,
    }

    impl FakeMemory {
        fn new() -> Self {
            let mut details = HashMap::new();
            details.insert(
                7,
                SkillDetail {
                    id: 7,
                    name: "deploy".to_owned(),
                    body: "secret body".to_owned(),
                    pattern: None,
                    confidence_floor: None,
                    trigger_keys: vec!["deploy".to_owned()],
                    version: 2,
                    retired: false,
                },
            );
            details.insert(
                8,
                SkillDetail {
                    id: 8,
                    name: "legacy".to_owned(),
                    body: "retired secret body".to_owned(),
                    pattern: None,
                    confidence_floor: None,
                    trigger_keys: vec!["legacy".to_owned()],
                    version: 1,
                    retired: true,
                },
            );
            Self {
                catalog: vec![
                    SkillSummary {
                        id: 7,
                        name: "deploy".to_owned(),
                        trigger_keys: vec!["deploy".to_owned()],
                        version: 2,
                        retired: false,
                    },
                    SkillSummary {
                        id: 8,
                        name: "legacy".to_owned(),
                        trigger_keys: vec!["legacy".to_owned()],
                        version: 1,
                        retired: true,
                    },
                ],
                details,
                down: AtomicBool::new(false),
            }
        }
    }

    #[async_trait]
    impl MemoryPort for FakeMemory {
        async fn recall(&self, _request: RecallRequest) -> Result<RecallPacket, MemoryError> {
            Ok(RecallPacket::default())
        }
        async fn search(
            &self,
            _scope: ScopeRef,
            _query: &str,
            _limit: u64,
        ) -> Result<Vec<MemoryItem>, MemoryError> {
            Ok(Vec::new())
        }
        async fn get_fact(
            &self,
            _scope: ScopeRef,
            _id: i64,
        ) -> Result<Option<MemoryItem>, MemoryError> {
            Ok(None)
        }
        async fn list_skills(&self) -> Result<Vec<SkillSummary>, MemoryError> {
            if self.down.load(Ordering::SeqCst) {
                return Err(MemoryError::Unavailable("down".to_owned()));
            }
            Ok(self.catalog.clone())
        }
        async fn get_skill(&self, id: i64) -> Result<Option<SkillDetail>, MemoryError> {
            if self.down.load(Ordering::SeqCst) {
                return Err(MemoryError::Unavailable("down".to_owned()));
            }
            Ok(self.details.get(&id).cloned())
        }
    }

    fn resolver(fake: Arc<FakeMemory>) -> MemorySkillResolver {
        let port: Arc<dyn MemoryPort> = fake;
        MemorySkillResolver::new(port)
    }

    #[tokio::test]
    async fn resolve_partitions_found_missing_and_retired_in_request_order() {
        let resolver = resolver(Arc::new(FakeMemory::new()));
        let resolved = resolver.resolve(&[9, 7, 8]).await.unwrap();
        assert_eq!(
            resolved.found.iter().map(|s| s.id).collect::<Vec<_>>(),
            vec![7]
        );
        assert_eq!(resolved.missing, vec![9]);
        assert_eq!(resolved.retired, vec![8]);
    }

    #[tokio::test]
    async fn empty_resolve_never_touches_the_sidecar() {
        let fake = Arc::new(FakeMemory::new());
        fake.down.store(true, Ordering::SeqCst);
        let resolved = resolver(fake).resolve(&[]).await.unwrap();
        assert_eq!(resolved, ResolvedSkills::default());
    }

    #[tokio::test]
    async fn down_sidecar_fails_nonempty_resolve_and_list() {
        let fake = Arc::new(FakeMemory::new());
        fake.down.store(true, Ordering::SeqCst);
        let resolver = resolver(fake);
        let error = resolver.resolve(&[7]).await.unwrap_err();
        assert!(error.is_unavailable());
        assert_eq!(error.code(), "memory_unavailable");
        assert!(resolver.list(false).await.is_err());
        assert!(resolver.lookup(7).await.is_err());
    }

    #[tokio::test]
    async fn list_filters_retired_by_default() {
        let resolver = resolver(Arc::new(FakeMemory::new()));
        let active = resolver.list(false).await.unwrap();
        assert_eq!(active.iter().map(|s| s.id).collect::<Vec<_>>(), vec![7]);
        let all = resolver.list(true).await.unwrap();
        assert_eq!(all.iter().map(|s| s.id).collect::<Vec<_>>(), vec![7, 8]);
    }

    #[tokio::test]
    async fn lookup_distinguishes_active_retired_and_missing() {
        let resolver = resolver(Arc::new(FakeMemory::new()));
        match resolver.lookup(7).await.unwrap() {
            SkillLookup::Active(detail) => assert_eq!(detail.body, "secret body"),
            other => panic!("expected active, got {other:?}"),
        }
        assert_eq!(resolver.lookup(8).await.unwrap(), SkillLookup::Retired);
        assert_eq!(resolver.lookup(9).await.unwrap(), SkillLookup::Missing);
    }

    #[tokio::test]
    async fn unavailable_resolver_rejects_reads_but_resolves_empty() {
        let resolver = MemorySkillResolver::unavailable();
        assert!(resolver.list(true).await.is_err());
        assert!(resolver.resolve(&[1]).await.is_err());
        assert!(resolver.resolve(&[]).await.is_ok());
    }
}
