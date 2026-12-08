//! `FsBlobStore` + slug tests (COR-06): bytes and hash are stored under a
//! generated path, hostile filenames are neutralized, oversize writes are
//! rejected, and reads never escape the data directory.

use std::path::PathBuf;

use ishtar_artifacts::{FsBlobStore, slugify_filename};
use ishtar_core::ports::{BlobError, BlobStore, PutBlobRequest};
use std::io::Cursor;

use tokio::io::AsyncReadExt;
use uuid::Uuid;

fn temp_root() -> PathBuf {
    std::env::temp_dir().join(format!("ishtar-blob-test-{}", Uuid::now_v7()))
}

fn put_request(root_marker: &str, filename: &str, data: &[u8], max_bytes: u64) -> PutBlobRequest {
    let _ = root_marker;
    PutBlobRequest {
        project_id: Some(Uuid::now_v7()),
        artifact_id: Uuid::now_v7(),
        version: 1,
        filename: filename.to_owned(),
        expected_sha256: None,
        max_bytes,
        reader: Box::new(Cursor::new(data.to_vec())),
    }
}

#[test]
fn slugify_neutralizes_traversal_and_special_characters() {
    assert_eq!(slugify_filename("../../etc/passwd"), "passwd");
    assert_eq!(slugify_filename("..\\..\\evil.sh"), "evil.sh");
    assert_eq!(
        slugify_filename("my report (final).csv"),
        "my-report-final-.csv"
    );
    assert_eq!(slugify_filename(""), "file");
    assert_eq!(slugify_filename(".."), "file");
    assert_eq!(slugify_filename(".hidden"), "hidden");
}

#[test]
fn slugify_caps_at_80_chars_and_preserves_extension() {
    let long = format!("{}.{}", "a".repeat(120), "txt");
    let slug = slugify_filename(&long);
    assert_eq!(slug.chars().count(), 80);
    assert!(slug.ends_with(".txt"), "slug was {slug}");
}

#[tokio::test]
async fn put_stores_bytes_and_returns_sha256_under_generated_path() {
    let root = temp_root();
    let store = FsBlobStore::new(root.clone());
    let project_id = Uuid::now_v7();
    let artifact_id = Uuid::now_v7();
    let mut request = put_request("x", "notes.txt", b"hello artifacts", 100);
    request.project_id = Some(project_id);
    request.artifact_id = artifact_id;

    let blob_ref = store.put(request).await.unwrap();

    assert_eq!(
        blob_ref.sha256,
        "fe6ad633adbe0867d26cd0620978e74f605dc53d853cee4ff111b11a54ee4954"
    );
    assert_eq!(blob_ref.size, 15);
    assert_eq!(
        blob_ref.storage_path,
        format!("artifacts/{project_id}/{artifact_id}/v1/notes.txt")
    );

    // The bytes are readable back through the store.
    let mut file = store.open(&blob_ref.storage_path).await.unwrap();
    let mut read_back = Vec::new();
    file.read_to_end(&mut read_back).await.unwrap();
    assert_eq!(read_back, b"hello artifacts");

    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn put_without_project_uses_unfiled_and_neutralizes_filename() {
    // Sandbox the store root two levels deep so the traversal path below
    // resolves inside the sandbox (`sandbox/etc/passwd`), not the host's
    // real `/etc/passwd` — which exists on Linux and proves nothing.
    let sandbox = temp_root();
    let root = sandbox.join("nested").join("root");
    let store = FsBlobStore::new(root.clone());
    let artifact_id = Uuid::now_v7();
    let mut request = put_request("x", "../../etc/passwd", b"secret-ish", 100);
    request.project_id = None;
    request.artifact_id = artifact_id;

    let blob_ref = store.put(request).await.unwrap();

    assert_eq!(
        blob_ref.storage_path,
        format!("artifacts/unfiled/{artifact_id}/v1/passwd")
    );
    assert!(!blob_ref.storage_path.contains(".."));
    // Nothing was written outside the generated directories.
    assert!(!root.join("passwd").exists());
    assert!(
        root.join(format!("artifacts/unfiled/{artifact_id}/v1/passwd"))
            .exists()
    );
    let escape_target = root.join("../../etc/passwd");
    assert!(
        !escape_target.exists(),
        "traversal escaped the store root: {escape_target:?}"
    );

    let _ = std::fs::remove_dir_all(&sandbox);
}

#[tokio::test]
async fn put_rejects_oversize_and_leaves_no_file() {
    let root = temp_root();
    let store = FsBlobStore::new(root.clone());
    let request = put_request("x", "big.bin", b"123456789", 8);

    let error = store.put(request).await.unwrap_err();

    assert!(
        matches!(error, BlobError::TooLarge { .. }),
        "expected TooLarge, got {error:?}"
    );
    // No blob (and no temp file) remains under the store root.
    if root.exists() {
        fn files_under(dir: &std::path::Path, out: &mut Vec<PathBuf>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    files_under(&path, out);
                } else {
                    out.push(path);
                }
            }
        }
        let mut files = Vec::new();
        files_under(&root, &mut files);
        assert!(files.is_empty(), "leftover files: {files:?}");
    }
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn put_verifies_expected_sha256() {
    let root = temp_root();
    let store = FsBlobStore::new(root.clone());
    let mut request = put_request("x", "notes.txt", b"hello artifacts", 100);
    request.expected_sha256 = Some("0".repeat(64));

    let error = store.put(request).await.unwrap_err();

    assert!(
        matches!(error, BlobError::HashMismatch { .. }),
        "expected HashMismatch, got {error:?}"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn resolve_rejects_paths_escaping_the_root() {
    let root = temp_root();
    let store = FsBlobStore::new(root.clone());
    let request = put_request("x", "notes.txt", b"data", 100);
    let blob_ref = store.put(request).await.unwrap();

    // Traversal and absolute paths are rejected before canonicalisation.
    assert!(store.open("../notes.txt").await.is_err());
    assert!(store.open("../../etc/passwd").await.is_err());
    assert!(store.resolve("/etc/passwd").await.is_err());

    // A symlink inside the root pointing outside must not be followed.
    let outside = temp_root().join("outside.txt");
    std::fs::create_dir_all(outside.parent().unwrap()).unwrap();
    std::fs::write(&outside, b"outside").unwrap();
    let link = root.join("artifacts").join("unfiled").join("escape-link");
    std::fs::create_dir_all(link.parent().unwrap()).unwrap();
    // Creating a symlink needs a privilege Windows only grants in Developer
    // Mode; where it is unavailable the symlink assertion is skipped (the
    // `..` rejections above still run) instead of failing the suite.
    #[cfg(unix)]
    let linked = std::os::unix::fs::symlink(&outside, &link).is_ok();
    #[cfg(windows)]
    let linked = std::os::windows::fs::symlink_file(&outside, &link).is_ok();
    #[cfg(not(any(unix, windows)))]
    let linked = false;
    if linked {
        assert!(
            store.open("artifacts/unfiled/escape-link").await.is_err(),
            "symlink escaping the root must be rejected"
        );
    }

    // The real blob still resolves inside the root.
    let resolved = store.resolve(&blob_ref.storage_path).await.unwrap();
    assert!(resolved.is_file());

    let _ = std::fs::remove_file(&outside);
    let _ = std::fs::remove_dir_all(&root);
}
