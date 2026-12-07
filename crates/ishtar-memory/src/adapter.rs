//! `MemoryPort` read adapter (MEM-02): routes every read through the
//! [`MemoryRouter`] to its scope database file, speaks to the supervised
//! sidecar, and merges global + project recall into one budgeted packet.
//!
//! Merge rules (Phase 3 plan, MEM-02):
//!
//! 1. Recall global (T0 agent state / skills when requested), then the
//!    project scope (facts; skills never come from a project DB).
//! 2. Dedupe by `(scope, kind, id)`, preserving each item's native score.
//! 3. Order global T0 items first, then explicit skills, then facts by
//!    score (descending).
//! 4. Fit within the token budget (default 1,200; cap 4,000), skipping
//!    items that would overflow and continuing with smaller ones.
//!
//! Degradation: one scope failing returns the other scope's packet with
//! `degraded: true` and a warning; every attempted scope failing is
//! [`MemoryError::Unavailable`](ishtar_core::MemoryError::Unavailable) so
//! the caller (MEM-03) decides whether memory is required.
//!
//! A missing scope database file is created empty (schema v1) via the
//! sidecar's `ensure_db` before reading, so a brand-new project recalls
//! as empty rather than failing until its first write.

use std::collections::HashSet;
use std::path::Path;

use async_trait::async_trait;
use ishtar_core::ports::{
    MemoryPort, RecallPacket, RecallRequest, ScopeRef, SkillDetail, SkillSummary,
};
use uuid::Uuid;

use crate::error::MemoryError as SidecarError;
use crate::protocol::{
    EnsureDbParams, GetFactParams, GetSkillParams, ListSkillsParams, MemoryItem as WireItem,
    RecallParams, SearchParams,
};
use crate::router::MemoryRouter;
use crate::sidecar::Sidecar;

/// Map a sidecar/router error into the core port's error type.
pub(crate) fn map_error(error: SidecarError) -> ishtar_core::MemoryError {
    use ishtar_core::MemoryError as CoreError;
    match error {
        SidecarError::Protocol(message) => CoreError::Protocol(message),
        SidecarError::Timeout { timeout_ms } => CoreError::Timeout { timeout_ms },
        SidecarError::Unavailable(message) => CoreError::Unavailable(message),
        SidecarError::SecretDetected(message) => CoreError::SecretDetected(message),
        SidecarError::InvalidParams(message) => CoreError::InvalidParams(message),
        SidecarError::NotFound(message) => CoreError::NotFound(message),
        SidecarError::Remote { code, message } => CoreError::Remote { code, message },
        SidecarError::Io(message) => CoreError::Unavailable(message),
        SidecarError::Storage(message) => CoreError::Storage(message),
    }
}

/// Convert one wire item, stamping the authoritative scope label (the
/// database file the item was read from) over whatever the sidecar echoed.
pub(crate) fn convert_item(item: WireItem, scope: ScopeRef) -> ishtar_core::MemoryItem {
    ishtar_core::MemoryItem {
        kind: item.kind,
        id: item.id,
        text: item.text,
        score: item.score,
        why: item.why,
        tokens: u64::try_from(item.tokens.max(0)).unwrap_or(0),
        scope: scope.label(),
        statement: item.statement,
        episode_id: item.episode_id,
        subject: item.subject,
        predicate: item.predicate,
        object: item.object,
        salience: item.salience,
        valid_from: item.valid_from,
        valid_to: item.valid_to,
        tx_from: item.tx_from,
        tx_to: item.tx_to,
        contradicts: item.contradicts,
        superseded_by: item.superseded_by,
    }
}

/// Merge bucket: 0 = T0 agent state, 1 = explicit skills, 2 = the rest
/// (facts by native score).
fn merge_bucket(item: &ishtar_core::MemoryItem) -> u8 {
    if item.kind == "skill" {
        1
    } else if item.kind == "agent" || item.why.starts_with("T0") {
        0
    } else {
        2
    }
}

/// Pure MEM-02 merge: dedupe by `(scope, kind, id)` (first occurrence
/// wins), order T0 → skills → facts-by-score, then greedily fit the
/// token budget (skipping items that would overflow).
fn merge_recall(
    global_items: Vec<ishtar_core::MemoryItem>,
    project_items: Vec<ishtar_core::MemoryItem>,
    budget_tokens: u64,
    degraded: bool,
    scopes: Vec<ScopeRef>,
    warnings: Vec<String>,
) -> RecallPacket {
    let mut seen: HashSet<(String, String, i64)> = HashSet::new();
    let mut buckets: [Vec<ishtar_core::MemoryItem>; 3] = [Vec::new(), Vec::new(), Vec::new()];
    for item in global_items.into_iter().chain(project_items) {
        let key = (item.scope.clone(), item.kind.clone(), item.id);
        if !seen.insert(key) {
            continue;
        }
        buckets[merge_bucket(&item) as usize].push(item);
    }
    // Facts (and any other non-T0/non-skill items) keep native scores:
    // highest first, stable for ties.
    buckets[2].sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    let mut items = Vec::new();
    let mut tokens: u64 = 0;
    for item in buckets.into_iter().flatten() {
        if tokens.saturating_add(item.tokens) <= budget_tokens {
            tokens += item.tokens;
            items.push(item);
        }
    }
    RecallPacket {
        items,
        tokens,
        degraded,
        scopes,
        warnings,
    }
}

/// The Mem_Gods read adapter: [`Sidecar`] + [`MemoryRouter`] behind the
/// core [`MemoryPort`]. Cheap to clone.
#[derive(Clone)]
pub struct MemGodsMemoryAdapter {
    sidecar: Sidecar,
    router: MemoryRouter,
}

impl MemGodsMemoryAdapter {
    /// Wire an adapter from a started sidecar supervisor and a router.
    pub fn new(sidecar: Sidecar, router: MemoryRouter) -> Self {
        Self { sidecar, router }
    }

    /// The scope router (path resolution / project onboarding).
    pub fn router(&self) -> &MemoryRouter {
        &self.router
    }

    /// The underlying sidecar supervisor (health/manual retry/shutdown).
    pub fn sidecar(&self) -> &Sidecar {
        &self.sidecar
    }

    /// Ensure a project's scope directory, mirror row, and database
    /// file (schema v1). Returns the database path. Call on project
    /// creation if eager provisioning is wanted; otherwise the first
    /// read for the project does this lazily.
    pub async fn ensure_project(
        &self,
        project_id: Uuid,
    ) -> Result<std::path::PathBuf, ishtar_core::MemoryError> {
        let path = self
            .router
            .ensure_project(project_id)
            .await
            .map_err(map_error)?;
        self.ensure_db_file(&path).await?;
        Ok(path)
    }

    /// Create the scope database file (schema v1) if it does not exist
    /// yet; a no-op when the file is already there.
    async fn ensure_db_file(&self, db_path: &Path) -> Result<(), ishtar_core::MemoryError> {
        if db_path.exists() {
            return Ok(());
        }
        self.sidecar
            .ensure_db(&EnsureDbParams::new(db_path))
            .await
            .map_err(map_error)?;
        Ok(())
    }

    /// Resolve + prepare one scope's database file for reading.
    pub(crate) async fn scoped_db_path(
        &self,
        scope: ScopeRef,
    ) -> Result<std::path::PathBuf, ishtar_core::MemoryError> {
        let path = self.router.path_for(scope).await.map_err(map_error)?;
        self.ensure_db_file(&path).await?;
        Ok(path)
    }

    /// Recall from exactly one scope database. Returns the items plus
    /// the sidecar's own degraded flag.
    async fn scoped_recall(
        &self,
        scope: ScopeRef,
        query: &str,
        budget_tokens: u64,
        include_skills: bool,
    ) -> Result<(Vec<ishtar_core::MemoryItem>, bool), ishtar_core::MemoryError> {
        let db_path = self.scoped_db_path(scope).await?;
        let response = self
            .sidecar
            .recall(&RecallParams {
                db_path: db_path.to_string_lossy().into_owned(),
                scope: scope.label(),
                query: query.to_owned(),
                budget_tokens: Some(budget_tokens),
                include_skills,
            })
            .await
            .map_err(map_error)?;
        Ok((
            response
                .items
                .into_iter()
                .map(|item| convert_item(item, scope))
                .collect(),
            response.degraded,
        ))
    }
}

#[async_trait]
impl MemoryPort for MemGodsMemoryAdapter {
    async fn recall(
        &self,
        request: RecallRequest,
    ) -> Result<RecallPacket, ishtar_core::MemoryError> {
        let budget = request.effective_budget_tokens();
        let global_scope = ScopeRef::Global;
        let project_scope = request.project_id.map(ScopeRef::Project);

        let global_future =
            self.scoped_recall(global_scope, &request.query, budget, request.include_skills);

        let Some(project_scope) = project_scope else {
            let (items, degraded) = global_future.await.map_err(|err| {
                ishtar_core::MemoryError::Unavailable(format!("global recall failed: {err}"))
            })?;
            let mut warnings = Vec::new();
            if degraded {
                warnings.push("global recall reported degraded".to_owned());
            }
            return Ok(merge_recall(
                items,
                Vec::new(),
                budget,
                degraded,
                vec![global_scope],
                warnings,
            ));
        };

        // Project recall never includes skills: they live only in the
        // global database.
        let project_future = self.scoped_recall(project_scope, &request.query, budget, false);
        let (global_result, project_result) = tokio::join!(global_future, project_future);
        let scopes = vec![global_scope, project_scope];

        match (global_result, project_result) {
            (Ok((global_items, global_degraded)), Ok((project_items, project_degraded))) => {
                let mut warnings = Vec::new();
                if global_degraded {
                    warnings.push("global recall reported degraded".to_owned());
                }
                if project_degraded {
                    warnings.push("project recall reported degraded".to_owned());
                }
                Ok(merge_recall(
                    global_items,
                    project_items,
                    budget,
                    global_degraded || project_degraded,
                    scopes,
                    warnings,
                ))
            }
            (Ok((global_items, _)), Err(err)) => Ok(merge_recall(
                global_items,
                Vec::new(),
                budget,
                true,
                scopes,
                vec![format!("project recall failed: {err}")],
            )),
            (Err(err), Ok((project_items, _))) => Ok(merge_recall(
                Vec::new(),
                project_items,
                budget,
                true,
                scopes,
                vec![format!("global recall failed: {err}")],
            )),
            (Err(global_err), Err(project_err)) => {
                Err(ishtar_core::MemoryError::Unavailable(format!(
                    "memory recall failed in all scopes (global: {global_err}; project: {project_err})"
                )))
            }
        }
    }

    async fn search(
        &self,
        scope: ScopeRef,
        query: &str,
        limit: u64,
    ) -> Result<Vec<ishtar_core::MemoryItem>, ishtar_core::MemoryError> {
        let db_path = self.scoped_db_path(scope).await?;
        let response = self
            .sidecar
            .search(&SearchParams::new(&db_path, scope.label(), query, limit))
            .await
            .map_err(map_error)?;
        Ok(response
            .items
            .into_iter()
            .map(|item| convert_item(item, scope))
            .collect())
    }

    async fn get_fact(
        &self,
        scope: ScopeRef,
        id: i64,
    ) -> Result<Option<ishtar_core::MemoryItem>, ishtar_core::MemoryError> {
        let db_path = self.scoped_db_path(scope).await?;
        let response = self
            .sidecar
            .get_fact(&GetFactParams {
                db_path: db_path.to_string_lossy().into_owned(),
                scope: scope.label(),
                id,
            })
            .await
            .map_err(map_error)?;
        Ok(response.item.map(|item| convert_item(item, scope)))
    }

    async fn list_skills(&self) -> Result<Vec<SkillSummary>, ishtar_core::MemoryError> {
        // Skills are read from the global database only (ADR-004):
        // this method takes no scope at all, so a project DB can never
        // be consulted here.
        let db_path = self.scoped_db_path(ScopeRef::Global).await?;
        let response = self
            .sidecar
            .list_skills(&ListSkillsParams {
                db_path: db_path.to_string_lossy().into_owned(),
            })
            .await
            .map_err(map_error)?;
        Ok(response
            .skills
            .into_iter()
            .map(|skill| SkillSummary {
                id: skill.id,
                name: skill.name,
                trigger_keys: skill.trigger_keys,
                version: skill.version,
                retired: skill.retired,
            })
            .collect())
    }

    async fn get_skill(&self, id: i64) -> Result<Option<SkillDetail>, ishtar_core::MemoryError> {
        let db_path = self.scoped_db_path(ScopeRef::Global).await?;
        let response = self
            .sidecar
            .get_skill(&GetSkillParams {
                db_path: db_path.to_string_lossy().into_owned(),
                id,
            })
            .await
            .map_err(map_error)?;
        Ok(response.skill.map(|skill| SkillDetail {
            id: skill.id,
            name: skill.name,
            body: skill.body,
            pattern: skill.pattern,
            confidence_floor: skill.confidence_floor,
            trigger_keys: skill.trigger_keys,
            version: skill.version,
            retired: skill.retired,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(
        kind: &str,
        id: i64,
        score: f64,
        why: &str,
        tokens: u64,
        scope: &str,
    ) -> ishtar_core::MemoryItem {
        ishtar_core::MemoryItem {
            kind: kind.to_owned(),
            id,
            score,
            why: why.to_owned(),
            tokens,
            scope: scope.to_owned(),
            ..Default::default()
        }
    }

    #[test]
    fn merge_orders_dedupes_and_preserves_scores() {
        let project = Uuid::now_v7();
        let project_label = ScopeRef::Project(project).label();
        let global = vec![
            item("fact", 2, 0.95, "T1:ham=9", 10, "global"),
            item("skill", 7, 0.99, "T1:trigger=deploy", 10, "global"),
            item("agent", 1, 0.5, "T0:identity", 10, "global"),
        ];
        let project_items = vec![
            item("fact", 10, 0.2, "T1", 10, &project_label),
            item("fact", 11, 0.9, "T1", 10, &project_label),
            // Duplicate (scope, kind, id) of the first project fact.
            item("fact", 10, 0.2, "T1 duplicate", 10, &project_label),
        ];
        let packet = merge_recall(global, project_items, 4_000, false, vec![], Vec::new());
        let order: Vec<(&str, i64)> = packet
            .items
            .iter()
            .map(|item| (item.kind.as_str(), item.id))
            .collect();
        assert_eq!(
            order,
            vec![
                ("agent", 1), // T0 first
                ("skill", 7), // explicit skills next
                ("fact", 2),  // then facts by score: 0.95 ...
                ("fact", 11), //                 ... 0.9 ...
                ("fact", 10), //                 ... 0.2 (deduped to one)
            ]
        );
        assert_eq!(packet.tokens, 50);
        assert_eq!(packet.items[2].score, 0.95);
    }

    #[test]
    fn merge_budget_skips_oversize_and_keeps_smaller_items() {
        let global = vec![
            item("agent", 1, 1.0, "T0:identity", 10, "global"),
            item("skill", 7, 1.0, "trigger", 10, "global"),
        ];
        let project_items = vec![
            item("fact", 10, 0.99, "T1", 100, "project:x"),
            item("fact", 11, 0.1, "T1", 5, "project:x"),
        ];
        let packet = merge_recall(global, project_items, 25, false, vec![], Vec::new());
        let ids: Vec<i64> = packet.items.iter().map(|item| item.id).collect();
        assert_eq!(ids, vec![1, 7, 11]);
        assert_eq!(packet.tokens, 25);
    }

    #[test]
    fn merge_distinguishes_same_id_in_different_scopes() {
        // Ids are database-local: (global, fact, 1) and (project, fact, 1)
        // are different facts and must both survive.
        let global = vec![item("fact", 1, 0.5, "T1", 5, "global")];
        let project_items = vec![item("fact", 1, 0.6, "T1", 5, "project:x")];
        let packet = merge_recall(global, project_items, 4_000, false, vec![], Vec::new());
        assert_eq!(packet.items.len(), 2);
    }
}
