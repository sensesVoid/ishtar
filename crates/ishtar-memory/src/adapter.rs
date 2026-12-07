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

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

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
use crate::sidecar::{Sidecar, SidecarStatus};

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

/// Normalise a path for health-report matching (Windows separators and
/// drive-letter case differ between what we send and what the sidecar
/// echoes back).
fn normalize_path(path: &Path) -> String {
    normalize_path_str(&path.to_string_lossy())
}

fn normalize_path_str(path: &str) -> String {
    path.replace('\\', "/").to_lowercase()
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

    /// Scope-aware memory readiness (MEM-06): the supervisor state plus a
    /// `health` probe of every scope database that exists on disk.
    ///
    /// Semantics:
    ///
    /// - Supervisor `Unavailable`/`Stopped` → [`MemoryReadiness::Unavailable`];
    ///   `Starting`/`Degraded` (restart in flight) → `Degraded`.
    /// - Healthy supervisor: probe the global DB plus every project scope
    ///   mirrored in Postgres. A scope whose file does not exist yet is
    ///   not a failure — recall creates it lazily (MEM-02) — so only
    ///   existing files are probed. Any failing existing scope with at
    ///   least one answering scope (existing-and-ok, or not-yet-created)
    ///   is `Degraded`; every existing scope failing (with nothing left
    ///   that could be created fresh) is `Unavailable`.
    /// - A failed health RPC (e.g. the child died between the status
    ///   check and the call) is `Degraded`, not `Unavailable`: the next
    ///   probe observes the supervisor's restarted/exhausted state.
    ///
    /// Failure detail names scope labels (`global`, `project:<uuid>`),
    /// never filesystem paths.
    pub async fn memory_readiness(&self) -> ishtar_core::MemoryReadiness {
        use ishtar_core::MemoryReadiness;
        match self.sidecar.status().await {
            SidecarStatus::Healthy => {}
            SidecarStatus::Starting => {
                return MemoryReadiness::Degraded("sidecar is starting".to_owned());
            }
            SidecarStatus::Degraded(message) => return MemoryReadiness::Degraded(message),
            SidecarStatus::Unavailable(message) => {
                return MemoryReadiness::Unavailable(message);
            }
            SidecarStatus::ShuttingDown | SidecarStatus::Stopped => {
                return MemoryReadiness::Unavailable("sidecar is shut down".to_owned());
            }
        }

        let mut candidates: Vec<(ScopeRef, PathBuf)> =
            vec![(ScopeRef::Global, self.router.global_path())];
        match self.router.list_scopes().await {
            Ok(scopes) => {
                for scope in scopes {
                    if scope.scope != ScopeRef::Global {
                        candidates.push((scope.scope, PathBuf::from(scope.db_path)));
                    }
                }
            }
            Err(err) => {
                return MemoryReadiness::Degraded(format!("memory scope list failed: {err}"));
            }
        }

        let total_count = candidates.len();
        let existing: Vec<(ScopeRef, PathBuf)> = candidates
            .into_iter()
            .filter(|(_, path)| path.exists())
            .collect();
        if existing.is_empty() {
            return MemoryReadiness::Healthy;
        }
        // Scopes whose files do not exist yet can still be created fresh by
        // recall, so they count as "would answer" for the degraded vs
        // unavailable distinction below.
        let missing_count = total_count - existing.len();
        let labels: HashMap<String, String> = existing
            .iter()
            .map(|(scope, path)| (normalize_path(path), scope.label()))
            .collect();
        let paths: Vec<PathBuf> = existing.iter().map(|(_, path)| path.clone()).collect();
        match self.sidecar.health(&paths).await {
            Err(err) => MemoryReadiness::Degraded(format!("memory health check failed: {err}")),
            Ok(report) => {
                let mut failures: Vec<String> = Vec::new();
                let mut ok_count = 0usize;
                for db in &report.dbs {
                    if db.ok {
                        ok_count += 1;
                    } else {
                        let label = labels
                            .get(&normalize_path_str(&db.path))
                            .cloned()
                            .unwrap_or_else(|| "unknown scope".to_owned());
                        match &db.error {
                            Some(error) => failures.push(format!("{label} ({error})")),
                            None => failures.push(label),
                        }
                    }
                }
                if failures.is_empty() && report.ok {
                    MemoryReadiness::Healthy
                } else if failures.is_empty() {
                    MemoryReadiness::Degraded("memory health check reported degraded".to_owned())
                } else if ok_count > 0 || missing_count > 0 {
                    MemoryReadiness::Degraded(format!(
                        "memory scopes failing: {}",
                        failures.join(", ")
                    ))
                } else {
                    MemoryReadiness::Unavailable(format!(
                        "all existing memory scopes failing: {}",
                        failures.join(", ")
                    ))
                }
            }
        }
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

/// Readiness for composition roots that wire the adapter directly
/// (MEM-06): `check` stays healthy-only (back-compat with the sidecar's
/// own `Readiness` impl), while `memory_status` carries the nuanced
/// scope-aware probe. The `/ready` route's composite uses only
/// `memory_status` from this impl — memory alone never gates readiness.
#[async_trait]
impl ishtar_core::Readiness for MemGodsMemoryAdapter {
    async fn check(&self) -> Result<(), String> {
        match self.memory_readiness().await {
            ishtar_core::MemoryReadiness::Healthy => Ok(()),
            other => Err(format!("memory is {}: {}", other.label(), other.detail())),
        }
    }

    async fn memory_status(&self) -> Option<ishtar_core::MemoryReadiness> {
        Some(self.memory_readiness().await)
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
