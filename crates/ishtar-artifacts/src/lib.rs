//! ISHTAR filesystem artifact store and metadata service (COR-06).
//!
//! `FsBlobStore` implements the core `BlobStore` port on the local
//! filesystem; `ArtifactService` orchestrates uploads and versions over the
//! artifact/project repository ports and the blob port.

pub mod blob_store;
pub mod fs_store;
pub mod service;

pub use blob_store::{basename, slugify_filename};
pub use fs_store::FsBlobStore;
pub use service::{
    ArtifactService, ArtifactServiceError, OpenedArtifact, UploadInput, display_name,
    is_preview_allowed, normalize_mime,
};
