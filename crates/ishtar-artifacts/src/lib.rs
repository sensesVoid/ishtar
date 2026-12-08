//! ISHTAR filesystem artifact store and metadata service (COR-06, AUT-04).
//!
//! `FsBlobStore` implements the core `BlobStore` port on the local
//! filesystem; `ArtifactService` orchestrates uploads and versions over the
//! artifact/project repository ports and the blob port, plus search,
//! tags, provenance, quota, soft-delete/restore/purge, structured
//! previews (`preview`), and store reconciliation (`gc`).

pub mod blob_store;
pub mod fs_store;
pub mod gc;
pub mod preview;
pub mod quota;
pub mod service;

pub use blob_store::{basename, slugify_filename};
pub use fs_store::FsBlobStore;
pub use gc::{GcReport, collect_report, run_gc, spawn_gc_loop};
pub use preview::{PreviewData, PreviewKind, build_preview, escape_html};
pub use quota::{
    DEFAULT_PROJECT_QUOTA_BYTES, QuotaExceeded, check_quota, quota_bytes_from, quota_bytes_from_env,
};
pub use service::{
    ArtifactSearchParams, ArtifactService, ArtifactServiceError, OpenedArtifact, UploadInput,
    display_name, is_preview_allowed, normalize_description, normalize_mime, normalize_tags,
    retention_days_from_env,
};
