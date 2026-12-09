//! Artifact garbage collection (AUT-04): reconcile the filesystem
//! blob store against the `artifact_versions` rows.
//!
//! The report names both problem classes — files with no DB row
//! (orphans, safe to delete) and rows with no file (missing, reported
//! only). A version referenced by the DB is never deleted. Retention
//! purge of soft-deleted artifacts runs first, so purged blobs become
//! orphans in the same pass and are removed by the orphan sweep.
//!
//! Wiring: [`spawn_gc_loop`] runs one pass on startup and then daily;
//! `POST /api/v1/artifacts/gc` runs one pass on demand and
//! `GET /api/v1/artifacts/gc/report` is a dry run.

use std::collections::HashSet;
use std::time::Duration;

use serde::Serialize;

use crate::service::{ArtifactService, ArtifactServiceError};

/// Outcome of one GC reconciliation pass.
#[derive(Clone, Debug, Default, Serialize)]
pub struct GcReport {
    /// Files on disk with no `artifact_versions` row.
    pub orphan_files: Vec<String>,
    /// `artifact_versions.storage_path` values whose file is gone.
    pub missing_files: Vec<String>,
    /// Orphan files actually removed (0 on a dry run).
    pub orphans_removed: usize,
    /// Soft-deleted artifacts past retention purged in this pass.
    pub purged_artifacts: usize,
}

/// Dry-run reconciliation: classify every discrepancy, delete nothing.
pub async fn collect_report(service: &ArtifactService) -> Result<GcReport, ArtifactServiceError> {
    let referenced: HashSet<String> = service
        .referenced_version_paths()
        .await?
        .into_iter()
        .collect();
    let on_disk: HashSet<String> = service.stored_blob_paths().await?.into_iter().collect();

    let mut orphan_files: Vec<String> = on_disk.difference(&referenced).cloned().collect();
    let mut missing_files: Vec<String> = referenced.difference(&on_disk).cloned().collect();
    orphan_files.sort();
    missing_files.sort();
    Ok(GcReport {
        orphan_files,
        missing_files,
        orphans_removed: 0,
        purged_artifacts: 0,
    })
}

/// Full pass: purge expired soft-deletes, then delete orphan files.
/// Referenced versions are never touched.
pub async fn run_gc(service: &ArtifactService) -> Result<GcReport, ArtifactServiceError> {
    let purged = service.purge_expired().await?;
    let purged_artifacts = purged.len();
    for purged_artifact in &purged {
        for path in &purged_artifact.storage_paths {
            service.delete_blob_quietly(path).await;
        }
    }

    let mut report = collect_report(service).await?;
    report.purged_artifacts = purged_artifacts;
    // AUT-06 concurrent safety: re-read the referenced set right
    // before deleting, so a version that became referenced after
    // the snapshot (concurrent upload/GC) is never removed, and
    // two GC passes racing over the same orphan are idempotent
    // (`delete_blob_quietly` tolerates the loser seeing it gone).
    let referenced_now: HashSet<String> = service
        .referenced_version_paths()
        .await?
        .into_iter()
        .collect();
    let mut removed = 0;
    for orphan in &report.orphan_files {
        if referenced_now.contains(orphan) {
            continue;
        }
        service.delete_blob_quietly(orphan).await;
        removed += 1;
    }
    report.orphans_removed = removed;
    if removed > 0 || report.purged_artifacts > 0 || !report.missing_files.is_empty() {
        tracing::info!(
            orphans_removed = removed,
            purged_artifacts = report.purged_artifacts,
            missing_files = report.missing_files.len(),
            "artifact GC pass complete"
        );
    }
    Ok(report)
}

/// Run GC now and then once a day, forever. Intended to be spawned by
/// the composition root at startup; failures are logged, never fatal.
pub fn spawn_gc_loop(service: std::sync::Arc<ArtifactService>) {
    tokio::spawn(async move {
        loop {
            match run_gc(&service).await {
                Ok(_) => {}
                Err(error) => {
                    tracing::warn!(error = %error, "artifact GC pass failed");
                }
            }
            tokio::time::sleep(Duration::from_secs(24 * 60 * 60)).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_serializes_flat_shape() {
        let report = GcReport {
            orphan_files: vec!["artifacts/unfiled/x/v1/a.txt".to_owned()],
            missing_files: Vec::new(),
            orphans_removed: 1,
            purged_artifacts: 2,
        };
        let value = serde_json::to_value(&report).unwrap();
        assert_eq!(value["orphans_removed"], 1);
        assert_eq!(value["purged_artifacts"], 2);
        assert_eq!(value["orphan_files"][0], "artifacts/unfiled/x/v1/a.txt");
    }
}
