//! Scope router (MEM-02, ADR-004): maps an ISHTAR [`ScopeRef`] to the
//! one SQLite file that *is* that scope in Mem_Gods.
//!
//! Mem_Gods schema v1 has no `scope` column on `fact`, so routing is a
//! filesystem decision, never a query filter:
//!
//! - global:  `<MEM_GODS_DB_ROOT>/global/memory.db` (also the skill catalog)
//! - project: `<MEM_GODS_DB_ROOT>/projects/<project_id>/memory.db`
//!
//! The router creates scope directories on demand (owner-only where the
//! OS supports it) and records/refreshes the matching `memory_scopes`
//! Postgres mirror row. It deliberately does **not** create the SQLite
//! file: the sidecar creates schema v1 on first open (the adapter's
//! `ensure_db` step), so schema creation stays Mem_Gods-owned.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use ishtar_core::ports::{MemoryScope, MemoryScopeRepository, RepoError, ScopeRef};
use uuid::Uuid;

use crate::error::MemoryError;

/// Routes [`ScopeRef`]s to their Mem_Gods database files under one root
/// (`MEM_GODS_DB_ROOT`) and mirrors each scope into Postgres.
#[derive(Clone)]
pub struct MemoryRouter {
    root: PathBuf,
    scopes: Arc<dyn MemoryScopeRepository>,
}

impl MemoryRouter {
    /// Create a router over `root` (the `MEM_GODS_DB_ROOT` directory)
    /// backed by the `memory_scopes` repository.
    pub fn new(root: impl Into<PathBuf>, scopes: Arc<dyn MemoryScopeRepository>) -> Self {
        Self {
            root: root.into(),
            scopes,
        }
    }

    /// The database root this router serves.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Deterministic global database path (no filesystem or DB access).
    pub fn global_path(&self) -> PathBuf {
        self.root.join("global").join("memory.db")
    }

    /// Deterministic project database path (no filesystem or DB access).
    pub fn project_path(&self, project_id: Uuid) -> PathBuf {
        self.root
            .join("projects")
            .join(project_id.to_string())
            .join("memory.db")
    }

    /// Deterministic database path for any scope (no side effects).
    pub fn scope_path(&self, scope: ScopeRef) -> PathBuf {
        match scope {
            ScopeRef::Global => self.global_path(),
            ScopeRef::Project(project_id) => self.project_path(project_id),
        }
    }

    /// Resolve a scope to its database file, creating the scope
    /// directory on demand and recording the `memory_scopes` mirror row.
    /// For a project scope the mirror row's foreign key requires the
    /// ISHTAR project to exist; an unknown project id fails with
    /// [`MemoryError::Storage`] rather than silently inventing a scope.
    pub async fn path_for(&self, scope: ScopeRef) -> Result<PathBuf, MemoryError> {
        let db_path = self.scope_path(scope);
        let dir = db_path
            .parent()
            .expect("scope path is <root>/.../memory.db, always has a parent");
        ensure_dir_owner_only(dir).await?;
        self.scopes
            .ensure(scope, &db_path)
            .await
            .map_err(map_repo_error)?;
        Ok(db_path)
    }

    /// Ensure the global scope directory + mirror row; returns its path.
    pub async fn ensure_global(&self) -> Result<PathBuf, MemoryError> {
        self.path_for(ScopeRef::Global).await
    }

    /// Ensure a project's scope directory + mirror row; returns its
    /// database path. This is also the backfill path for projects that
    /// predate `memory_scopes`: the first memory access for a project
    /// records its row (the SQL migration cannot know `MEM_GODS_DB_ROOT`,
    /// so it cannot fabricate `db_path`s).
    pub async fn ensure_project(&self, project_id: Uuid) -> Result<PathBuf, MemoryError> {
        self.path_for(ScopeRef::Project(project_id)).await
    }

    /// Every scope mirrored in Postgres (MEM-06 readiness probing: the
    /// adapter health-checks these scopes' files plus the global one).
    pub async fn list_scopes(&self) -> Result<Vec<MemoryScope>, MemoryError> {
        self.scopes.list().await.map_err(map_repo_error)
    }
}

/// Map a scope-repository failure into the sidecar crate's error type.
fn map_repo_error(error: RepoError) -> MemoryError {
    match error {
        RepoError::NotFound => MemoryError::NotFound("memory scope not found".to_owned()),
        RepoError::Validation(message) => MemoryError::InvalidParams(message),
        RepoError::Conflict(message) | RepoError::Database(message) => {
            MemoryError::Storage(message)
        }
        RepoError::VersionConflict { expected, current } => MemoryError::Storage(format!(
            "version conflict: expected {expected}, current {current}"
        )),
    }
}

/// Create `dir` (and parents) if needed; tighten to owner-only
/// permissions where the OS supports it (Unix `0o700`; Windows keeps
/// ACL defaults).
async fn ensure_dir_owner_only(dir: &Path) -> Result<(), MemoryError> {
    tokio::fs::create_dir_all(dir).await.map_err(|err| {
        MemoryError::Io(format!(
            "failed to create memory scope directory {}: {err}",
            dir.display()
        ))
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // Best-effort hardening only; a failure here never blocks routing.
        let _ = tokio::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).await;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;

    use async_trait::async_trait;
    use chrono::{DateTime, Utc};
    use ishtar_core::ports::{MemoryScope, RepoError};
    use tokio::sync::Mutex;

    use super::*;

    /// In-memory `memory_scopes` stand-in for router unit tests.
    #[derive(Default)]
    struct Memories {
        rows: Mutex<HashMap<ScopeRef, MemoryScope>>,
    }

    #[async_trait]
    impl MemoryScopeRepository for Memories {
        async fn get(&self, scope: ScopeRef) -> Result<Option<MemoryScope>, RepoError> {
            Ok(self.rows.lock().await.get(&scope).cloned())
        }

        async fn ensure(&self, scope: ScopeRef, db_path: &Path) -> Result<MemoryScope, RepoError> {
            let mut rows = self.rows.lock().await;
            let entry = rows.entry(scope).or_insert_with(|| MemoryScope {
                id: Uuid::now_v7(),
                scope,
                db_path: db_path.to_string_lossy().into_owned(),
                created_at: DateTime::<Utc>::from_timestamp(0, 0).expect("epoch"),
            });
            entry.db_path = db_path.to_string_lossy().into_owned();
            Ok(entry.clone())
        }

        async fn list(&self) -> Result<Vec<MemoryScope>, RepoError> {
            Ok(self.rows.lock().await.values().cloned().collect())
        }
    }

    fn temp_root(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "ishtar-mem02-router-{tag}-{}-{}",
            std::process::id(),
            Uuid::now_v7()
        ));
        let _ = std::fs::remove_dir_all(&root);
        root
    }

    #[tokio::test]
    async fn deterministic_paths_are_distinct_and_on_demand() {
        let root = temp_root("paths");
        let scopes: Arc<dyn MemoryScopeRepository> = Arc::new(Memories::default());
        let router = MemoryRouter::new(&root, scopes);
        let project = Uuid::now_v7();

        let global = router.global_path();
        let project_path = router.project_path(project);
        assert_eq!(global, root.join("global").join("memory.db"));
        assert_eq!(
            project_path,
            root.join("projects")
                .join(project.to_string())
                .join("memory.db")
        );
        assert_ne!(global, project_path);

        let ensured_global = router
            .path_for(ScopeRef::Global)
            .await
            .expect("global path");
        assert_eq!(ensured_global, global);
        assert!(global.parent().expect("parent").is_dir());

        let ensured_project = router.ensure_project(project).await.expect("project path");
        assert_eq!(ensured_project, project_path);
        assert!(project_path.parent().expect("parent").is_dir());

        // Idempotent: a second ensure returns the same paths.
        assert_eq!(
            router.path_for(ScopeRef::Global).await.expect("again"),
            global
        );
        assert_eq!(
            router.ensure_project(project).await.expect("again"),
            project_path
        );

        let _ = std::fs::remove_dir_all(&root);
    }
}
