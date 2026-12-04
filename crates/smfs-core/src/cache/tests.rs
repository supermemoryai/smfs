//! Conformance tests for SupermemoryFs — mirrors the MemFs tests in vfs/mem.rs.
//!
//! Each test creates a fresh in-memory SQLite database, constructs a
//! SupermemoryFs, and exercises the same operations as the MemFs conformance
//! suite. If these tests pass, SupermemoryFs is a drop-in replacement.

use std::sync::Arc;

use super::db::Db;
use super::fs::SupermemoryFs;
use crate::vfs::mode::{S_IFDIR, S_IFMT, S_IFREG};
use crate::vfs::traits::FileSystem;
use crate::vfs::types::{SetAttr, TimeOrNow, Timestamp};
use crate::vfs::VfsError;

const UID: u32 = 1000;
const GID: u32 = 1000;
const ROOT: u64 = 1;

fn fs() -> SupermemoryFs {
    let db = Arc::new(Db::open_in_memory().unwrap());
    SupermemoryFs::new(db)
}

// ─── Root and sanity ────────────────────────────────────────────────

#[tokio::test]
async fn test_root_exists() {
    let fs = fs();
    let attr = fs.getattr(ROOT).await.unwrap().expect("root must exist");
    assert!(attr.is_directory());
    assert_eq!(attr.ino, ROOT);
}

#[tokio::test]
async fn test_root_readdir_empty() {
    let fs = fs();
    let names = fs.readdir(ROOT).await.unwrap().unwrap();
    assert!(names.is_empty());
}

#[tokio::test]
async fn test_getattr_nonexistent_returns_none() {
    let fs = fs();
    assert!(fs.getattr(999).await.unwrap().is_none());
}

#[tokio::test]
async fn test_lookup_in_empty_root_returns_none() {
    let fs = fs();
    assert!(fs.lookup(ROOT, "nope").await.unwrap().is_none());
}

// ─── Directory creation and removal ─────────────────────────────────

#[tokio::test]
async fn test_mkdir_creates_entry() {
    let fs = fs();
    let dir = fs.mkdir(ROOT, "foo", 0o755, UID, GID).await.unwrap();
    assert!(dir.is_directory());

    let names = fs.readdir(ROOT).await.unwrap().unwrap();
    assert_eq!(names, vec!["foo".to_string()]);
}

#[tokio::test]
async fn test_mkdir_returns_correct_attr() {
    let fs = fs();
    let dir = fs.mkdir(ROOT, "foo", 0o755, UID, GID).await.unwrap();
    assert_eq!(dir.mode & S_IFMT, S_IFDIR);
    assert_eq!(dir.mode & 0o777, 0o755);
    assert_eq!(dir.uid, UID);
    assert_eq!(dir.gid, GID);
    assert_eq!(dir.nlink, 2);
}

#[tokio::test]
async fn test_mkdir_same_name_twice_fails() {
    let fs = fs();
    fs.mkdir(ROOT, "foo", 0o755, UID, GID).await.unwrap();
    let err = fs.mkdir(ROOT, "foo", 0o755, UID, GID).await.unwrap_err();
    assert!(matches!(err, VfsError::AlreadyExists));
}

#[tokio::test]
async fn test_rmdir_empty_works() {
    let fs = fs();
    fs.mkdir(ROOT, "tmp", 0o755, UID, GID).await.unwrap();
    fs.rmdir(ROOT, "tmp").await.unwrap();
    assert!(fs.lookup(ROOT, "tmp").await.unwrap().is_none());
}

#[tokio::test]
async fn test_rmdir_nonempty_returns_not_empty() {
    let fs = fs();
    let dir = fs.mkdir(ROOT, "d", 0o755, UID, GID).await.unwrap();
    fs.create_file(dir.ino, "inside", 0o644, UID, GID)
        .await
        .unwrap();
    let err = fs.rmdir(ROOT, "d").await.unwrap_err();
    assert!(matches!(err, VfsError::NotEmpty));
}

#[tokio::test]
async fn test_rmdir_nonexistent_returns_not_found() {
    let fs = fs();
    let err = fs.rmdir(ROOT, "nope").await.unwrap_err();
    assert!(matches!(err, VfsError::NotFound));
}

// ─── Regular files ──────────────────────────────────────────────────

#[tokio::test]
async fn test_create_file_returns_handle_and_attr() {
    let fs = fs();
    let (attr, handle) = fs
        .create_file(ROOT, "a.txt", 0o644, UID, GID)
        .await
        .unwrap();
    assert!(attr.is_file());
    assert_eq!(attr.mode & 0o777, 0o644);
    assert_eq!(attr.size, 0);
    let empty = handle.read(0, 100).await.unwrap();
    assert!(empty.is_empty());
}

#[tokio::test]
async fn test_write_then_read_round_trip() {
    let fs = fs();
    let (_, handle) = fs
        .create_file(ROOT, "a.txt", 0o644, UID, GID)
        .await
        .unwrap();
    let n = handle.write(0, b"hello world").await.unwrap();
    assert_eq!(n, 11);
    let data = handle.read(0, 100).await.unwrap();
    assert_eq!(data, b"hello world");
}

#[tokio::test]
async fn test_write_at_offset_extends_file() {
    let fs = fs();
    let (_, handle) = fs
        .create_file(ROOT, "a.txt", 0o644, UID, GID)
        .await
        .unwrap();
    handle.write(10, b"hi").await.unwrap();
    let attr = handle.getattr().await.unwrap();
    assert_eq!(attr.size, 12);
    let data = handle.read(0, 100).await.unwrap();
    assert_eq!(&data[10..12], b"hi");
    assert_eq!(&data[0..10], &[0; 10]);
}

#[tokio::test]
async fn test_read_past_eof_returns_empty() {
    let fs = fs();
    let (_, handle) = fs
        .create_file(ROOT, "a.txt", 0o644, UID, GID)
        .await
        .unwrap();
    handle.write(0, b"abc").await.unwrap();
    let data = handle.read(100, 10).await.unwrap();
    assert!(data.is_empty());
}

#[tokio::test]
async fn test_read_empty_file_returns_empty() {
    let fs = fs();
    let (_, handle) = fs
        .create_file(ROOT, "a.txt", 0o644, UID, GID)
        .await
        .unwrap();
    let data = handle.read(0, 100).await.unwrap();
    assert!(data.is_empty());
}

#[tokio::test]
async fn test_create_file_same_name_twice_fails() {
    let fs = fs();
    fs.create_file(ROOT, "a.txt", 0o644, UID, GID)
        .await
        .unwrap();
    let err = fs
        .create_file(ROOT, "a.txt", 0o644, UID, GID)
        .await
        .unwrap_err();
    assert!(matches!(err, VfsError::AlreadyExists));
}

#[tokio::test]
async fn test_unlink_removes_entry() {
    let fs = fs();
    fs.create_file(ROOT, "a.txt", 0o644, UID, GID)
        .await
        .unwrap();
    fs.unlink(ROOT, "a.txt").await.unwrap();
    assert!(fs.lookup(ROOT, "a.txt").await.unwrap().is_none());
}

#[tokio::test]
async fn test_unlink_nonexistent_returns_not_found() {
    let fs = fs();
    let err = fs.unlink(ROOT, "nope").await.unwrap_err();
    assert!(matches!(err, VfsError::NotFound));
}

#[tokio::test]
async fn test_unlink_directory_returns_is_a_directory() {
    let fs = fs();
    fs.mkdir(ROOT, "d", 0o755, UID, GID).await.unwrap();
    let err = fs.unlink(ROOT, "d").await.unwrap_err();
    assert!(matches!(err, VfsError::IsADirectory));
}

// ─── Readdir variants ───────────────────────────────────────────────

#[tokio::test]
async fn test_readdir_lists_all_children_sorted() {
    let fs = fs();
    fs.create_file(ROOT, "b.txt", 0o644, UID, GID)
        .await
        .unwrap();
    fs.create_file(ROOT, "a.txt", 0o644, UID, GID)
        .await
        .unwrap();
    fs.mkdir(ROOT, "c", 0o755, UID, GID).await.unwrap();

    let names = fs.readdir(ROOT).await.unwrap().unwrap();
    assert_eq!(names, vec!["a.txt", "b.txt", "c"]);
}

#[tokio::test]
async fn test_readdir_on_file_returns_none() {
    let fs = fs();
    let (attr, _) = fs
        .create_file(ROOT, "a.txt", 0o644, UID, GID)
        .await
        .unwrap();
    assert!(fs.readdir(attr.ino).await.unwrap().is_none());
}

#[tokio::test]
async fn test_readdir_plus_includes_attrs() {
    let fs = fs();
    let (file_attr, _) = fs
        .create_file(ROOT, "a.txt", 0o644, UID, GID)
        .await
        .unwrap();
    let entries = fs.readdir_plus(ROOT).await.unwrap().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].name, "a.txt");
    assert_eq!(entries[0].attr.ino, file_attr.ino);
}

// ─── Rename ─────────────────────────────────────────────────────────

#[tokio::test]
async fn test_rename_within_same_directory() {
    let fs = fs();
    let (_, handle) = fs
        .create_file(ROOT, "old.txt", 0o644, UID, GID)
        .await
        .unwrap();
    handle.write(0, b"hi").await.unwrap();

    fs.rename(ROOT, "old.txt", ROOT, "new.txt").await.unwrap();
    assert!(fs.lookup(ROOT, "old.txt").await.unwrap().is_none());
    let moved = fs.lookup(ROOT, "new.txt").await.unwrap().unwrap();
    assert_eq!(moved.size, 2);
}

#[tokio::test]
async fn test_rename_across_directories() {
    let fs = fs();
    let src_dir = fs.mkdir(ROOT, "src", 0o755, UID, GID).await.unwrap();
    let dst_dir = fs.mkdir(ROOT, "dst", 0o755, UID, GID).await.unwrap();
    fs.create_file(src_dir.ino, "f", 0o644, UID, GID)
        .await
        .unwrap();

    fs.rename(src_dir.ino, "f", dst_dir.ino, "f").await.unwrap();
    assert!(fs.lookup(src_dir.ino, "f").await.unwrap().is_none());
    assert!(fs.lookup(dst_dir.ino, "f").await.unwrap().is_some());
}

#[tokio::test]
async fn test_rename_nonexistent_returns_not_found() {
    let fs = fs();
    let err = fs.rename(ROOT, "nope", ROOT, "whatever").await.unwrap_err();
    assert!(matches!(err, VfsError::NotFound));
}

#[tokio::test]
async fn test_rename_over_existing_file_replaces() {
    let fs = fs();
    let (_, src_handle) = fs.create_file(ROOT, "src", 0o644, UID, GID).await.unwrap();
    src_handle.write(0, b"new").await.unwrap();
    fs.create_file(ROOT, "dst", 0o644, UID, GID).await.unwrap();

    fs.rename(ROOT, "src", ROOT, "dst").await.unwrap();
    assert!(fs.lookup(ROOT, "src").await.unwrap().is_none());
    let dst = fs.lookup(ROOT, "dst").await.unwrap().unwrap();
    assert_eq!(dst.size, 3);
}

// ─── Setattr ────────────────────────────────────────────────────────

#[tokio::test]
async fn test_setattr_truncate_via_size() {
    let fs = fs();
    let (attr, handle) = fs
        .create_file(ROOT, "a.txt", 0o644, UID, GID)
        .await
        .unwrap();
    handle.write(0, b"hello world").await.unwrap();
    let updated = fs
        .setattr(
            attr.ino,
            SetAttr {
                size: Some(5),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(updated.size, 5);
    let data = handle.read(0, 100).await.unwrap();
    assert_eq!(data, b"hello");
}

#[tokio::test]
async fn test_setattr_chmod_via_mode() {
    let fs = fs();
    let (attr, _) = fs
        .create_file(ROOT, "a.txt", 0o644, UID, GID)
        .await
        .unwrap();
    let updated = fs
        .setattr(
            attr.ino,
            SetAttr {
                mode: Some(0o600),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(updated.mode & 0o777, 0o600);
    assert_eq!(updated.mode & S_IFMT, S_IFREG);
}

#[tokio::test]
async fn test_setattr_chown_via_uid_gid() {
    let fs = fs();
    let (attr, _) = fs
        .create_file(ROOT, "a.txt", 0o644, UID, GID)
        .await
        .unwrap();
    let updated = fs
        .setattr(
            attr.ino,
            SetAttr {
                uid: Some(42),
                gid: Some(99),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(updated.uid, 42);
    assert_eq!(updated.gid, 99);
}

#[tokio::test]
async fn test_setattr_utimens_via_mtime() {
    let fs = fs();
    let (attr, _) = fs
        .create_file(ROOT, "a.txt", 0o644, UID, GID)
        .await
        .unwrap();
    let target = Timestamp {
        sec: 1_700_000_000,
        nsec: 500,
    };
    let updated = fs
        .setattr(
            attr.ino,
            SetAttr {
                mtime: Some(TimeOrNow::Time(target)),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(updated.mtime, target);
}

// ─── Symlinks ───────────────────────────────────────────────────────

#[tokio::test]
async fn test_symlink_create_and_readlink() {
    let fs = fs();
    let attr = fs
        .symlink(ROOT, "link", "/some/target", UID, GID)
        .await
        .unwrap();
    assert!(attr.is_symlink());
    assert_eq!(attr.size, "/some/target".len() as u64);
    let target = fs.readlink(attr.ino).await.unwrap().unwrap();
    assert_eq!(target, "/some/target");
}

#[tokio::test]
async fn test_readlink_on_regular_file_returns_error() {
    let fs = fs();
    let (attr, _) = fs
        .create_file(ROOT, "a.txt", 0o644, UID, GID)
        .await
        .unwrap();
    let err = fs.readlink(attr.ino).await.unwrap_err();
    assert!(matches!(err, VfsError::NotASymlink));
}

// ─── Hard links ─────────────────────────────────────────────────────

#[tokio::test]
async fn test_link_creates_second_name() {
    let fs = fs();
    let (attr, handle) = fs
        .create_file(ROOT, "a.txt", 0o644, UID, GID)
        .await
        .unwrap();
    handle.write(0, b"data").await.unwrap();

    let linked = fs.link(attr.ino, ROOT, "b.txt").await.unwrap();
    assert_eq!(linked.nlink, 2);

    let via_a = fs.lookup(ROOT, "a.txt").await.unwrap().unwrap();
    let via_b = fs.lookup(ROOT, "b.txt").await.unwrap().unwrap();
    assert_eq!(via_a.ino, via_b.ino);
}

#[tokio::test]
async fn test_unlink_one_name_keeps_other() {
    let fs = fs();
    let (attr, handle) = fs
        .create_file(ROOT, "a.txt", 0o644, UID, GID)
        .await
        .unwrap();
    handle.write(0, b"shared").await.unwrap();
    fs.link(attr.ino, ROOT, "b.txt").await.unwrap();

    fs.unlink(ROOT, "a.txt").await.unwrap();
    assert!(fs.lookup(ROOT, "a.txt").await.unwrap().is_none());

    let remaining = fs.lookup(ROOT, "b.txt").await.unwrap().unwrap();
    assert_eq!(remaining.size, 6);
    assert_eq!(remaining.nlink, 1);
}

// ─── statfs ─────────────────────────────────────────────────────────

#[tokio::test]
async fn test_statfs_counts_inodes_and_bytes() {
    let fs = fs();
    let (_, handle) = fs
        .create_file(ROOT, "a.txt", 0o644, UID, GID)
        .await
        .unwrap();
    handle.write(0, b"12345").await.unwrap();

    let stats = fs.statfs().await.unwrap();
    assert!(stats.inodes >= 2);
    assert_eq!(stats.bytes_used, 5);
}

// ─── Binary upload + sibling transcripts + poison-job ───────────────

use crate::api::Document;
use crate::cache::db::PushOp;

fn doc_with(id: &str, filepath: &str, type_: &str, content: &str, status: &str) -> Document {
    Document {
        id: id.to_string(),
        filepath: Some(filepath.to_string()),
        title: None,
        summary: None,
        content: Some(content.to_string()),
        status: status.to_string(),
        created_at: "2026-01-01T00:00:00.000Z".to_string(),
        updated_at: "2026-01-01T00:00:00.000Z".to_string(),
        metadata: None,
        type_: Some(type_.to_string()),
        url: None,
    }
}

#[tokio::test]
async fn test_reconcile_image_synthesizes_transcription_sibling() {
    let fs = fs();
    let doc = doc_with("d1", "/cat.png", "image", "a cat on a couch", "done");
    fs.reconcile_one(&doc).unwrap();
    let attr = fs
        .lookup(ROOT, "cat.png.image-transcription.md")
        .await
        .unwrap()
        .expect("transcription sibling must exist");
    assert_eq!(attr.mode & 0o777, 0o444);
    assert!(fs.db().is_derived(attr.ino));
    assert_eq!(attr.size as usize, "a cat on a couch".len());
}

#[tokio::test]
async fn test_reconcile_pdf_synthesizes_pdf_transcription_sibling() {
    let fs = fs();
    let doc = doc_with("d2", "/notes.pdf", "pdf", "extracted page text", "done");
    fs.reconcile_one(&doc).unwrap();
    assert!(fs
        .lookup(ROOT, "notes.pdf.pdf-transcription.md")
        .await
        .unwrap()
        .is_some());
}

#[tokio::test]
async fn test_reconcile_text_creates_no_sibling() {
    let fs = fs();
    let doc = doc_with("d3", "/plain.md", "text", "hello", "done");
    fs.reconcile_one(&doc).unwrap();
    // No sibling suffixed file should exist.
    for suffix in &[
        ".image-transcription.md",
        ".pdf-transcription.md",
        ".video-transcription.md",
        ".audio-transcription.md",
        ".webpage-transcription.md",
    ] {
        let name = format!("plain.md{}", suffix);
        assert!(
            fs.lookup(ROOT, &name).await.unwrap().is_none(),
            "unexpected sibling {name}"
        );
    }
}

#[tokio::test]
async fn test_derived_inode_never_enters_push_queue() {
    let fs = fs();
    let doc = doc_with("d4", "/cat.png", "image", "description", "done");
    fs.reconcile_one(&doc).unwrap();
    let sibling = fs
        .lookup(ROOT, "cat.png.image-transcription.md")
        .await
        .unwrap()
        .unwrap();
    // Even if we were to mark it dirty, claim_next should not see it because
    // we never enqueue derived inodes; verify by checking push_queue is empty.
    fs.db().set_dirty_since(sibling.ino, Some(1));
    let now = 10_000_000_000;
    assert!(
        fs.db().push_queue_claim_next(now).is_none(),
        "derived inode must not be claimed by push worker"
    );
}

#[tokio::test]
async fn test_poison_skips_claim_next() {
    let fs = fs();
    let (attr, _) = fs
        .create_file(ROOT, "bad.xyz", 0o644, UID, GID)
        .await
        .unwrap();
    fs.db()
        .push_queue_upsert("/bad.xyz", PushOp::Create, Some(attr.ino), None, None, 1);
    fs.db().push_queue_poison("/bad.xyz", 415, "unsupported", 2);
    assert!(
        fs.db().push_queue_claim_next(10).is_none(),
        "poisoned row must not be claimed"
    );
}

#[tokio::test]
async fn test_create_derived_sibling_writes_readonly_file() {
    let fs = fs();
    let _ino = fs
        .create_derived_sibling("/orphan.smfs-error.txt", "server said: unsupported")
        .unwrap();
    let attr = fs
        .lookup(ROOT, "orphan.smfs-error.txt")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(attr.mode & 0o777, 0o444);
    assert!(fs.db().is_derived(attr.ino));
    assert_eq!(attr.size as usize, "server said: unsupported".len());
}

#[tokio::test]
async fn test_unlink_cascade_removes_transcription_sibling() {
    let fs = fs();
    // User writes a raw file locally.
    fs.create_file(ROOT, "cat.png", 0o644, UID, GID)
        .await
        .unwrap();
    // Server-derived transcript sibling is materialized.
    fs.create_derived_sibling("/cat.png.image-transcription.md", "cat photo")
        .unwrap();
    assert!(fs
        .lookup(ROOT, "cat.png.image-transcription.md")
        .await
        .unwrap()
        .is_some());
    fs.unlink(ROOT, "cat.png").await.unwrap();
    assert!(fs.lookup(ROOT, "cat.png").await.unwrap().is_none());
    assert!(
        fs.lookup(ROOT, "cat.png.image-transcription.md")
            .await
            .unwrap()
            .is_none(),
        "sibling transcript must be cascade-removed"
    );
}

#[tokio::test]
async fn test_rename_cascade_moves_transcription_sibling() {
    let fs = fs();
    fs.create_file(ROOT, "cat.png", 0o644, UID, GID)
        .await
        .unwrap();
    fs.create_derived_sibling("/cat.png.image-transcription.md", "content")
        .unwrap();
    fs.rename(ROOT, "cat.png", ROOT, "kitty.png").await.unwrap();
    assert!(fs
        .lookup(ROOT, "cat.png.image-transcription.md")
        .await
        .unwrap()
        .is_none());
    assert!(fs
        .lookup(ROOT, "kitty.png.image-transcription.md")
        .await
        .unwrap()
        .is_some());
}

#[tokio::test]
async fn test_binary_content_detection_nonutf8() {
    // JPEG magic bytes: FF D8 FF — definitely not valid UTF-8. Build at
    // runtime so clippy doesn't try to const-evaluate the slice.
    let bytes: Vec<u8> = vec![0xFF, 0xD8, 0xFF];
    assert!(std::str::from_utf8(&bytes).is_err());
    // Plain ASCII is valid UTF-8.
    assert!(std::str::from_utf8(b"hello world").is_ok());
}

#[tokio::test]
async fn test_file_size_cap_enforced() {
    let fs = fs();
    let (_, handle) = fs
        .create_file(ROOT, "big.bin", 0o644, UID, GID)
        .await
        .unwrap();
    // Writing at offset > 100MB must fail.
    let err = handle
        .write(101 * 1024 * 1024, b"x")
        .await
        .expect_err("write past cap must fail");
    assert!(matches!(err, VfsError::InvalidPath(_)));
}

#[tokio::test]
async fn test_reconcile_attach_by_path_skips_when_dirty() {
    use crate::cache::fs::ReconcileOutcome;

    let fs = fs();
    let (attr, handle) = fs
        .create_file(ROOT, "local.md", 0o644, UID, GID)
        .await
        .unwrap();
    handle.write(0, b"local edits").await.unwrap();
    handle.flush().await.unwrap();
    fs.db()
        .push_queue_upsert("/local.md", PushOp::Create, Some(attr.ino), None, None, 1);
    fs.db().set_dirty_since(attr.ino, Some(9_999_999_999_999));

    let doc = doc_with("rid-1", "/local.md", "text", "remote stale", "done");
    let outcome = fs.reconcile_one(&doc).expect("reconcile_one ok");

    assert!(
        matches!(outcome, ReconcileOutcome::SkippedDirty),
        "expected SkippedDirty, got {outcome:?}"
    );
    let bytes = fs.db().read_all_content(attr.ino);
    assert_eq!(&bytes, b"local edits", "local content was clobbered");
    assert_eq!(fs.db().get_remote_id(attr.ino).as_deref(), Some("rid-1"));
    let snap = fs
        .push_queue_inspect("/local.md")
        .expect("push_queue row should exist");
    assert_eq!(snap.remote_id.as_deref(), Some("rid-1"));
}

// ─── Hot-path locality ──────────────────────────────────────────────
//
// API client points at an unbindable port: any synchronous network I/O
// in lookup/readdir would either time out or fail-fast and the wall-time
// assertion would catch it.

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_lookup_burst_does_not_block_on_api() {
    let api = Arc::new(crate::api::ApiClient::new(
        "http://127.0.0.1:1",
        "test-key",
        "test-namespace",
    ));
    let db = Arc::new(super::db::Db::open_in_memory().unwrap());
    let fs = Arc::new(SupermemoryFs::with_api(db, api));

    fs.mkdir(ROOT, "docs", 0o755, UID, GID).await.unwrap();
    let docs_attr = fs.lookup(ROOT, "docs").await.unwrap().unwrap();

    let start = std::time::Instant::now();
    let mut joins = Vec::with_capacity(120);
    for i in 0..120 {
        let fs_c = fs.clone();
        let docs_ino = docs_attr.ino;
        joins.push(tokio::spawn(async move {
            let name_a = format!("api-reference-{i}");
            let _ = fs_c.lookup(docs_ino, &name_a).await.unwrap();
            let _ = fs_c.lookup(ROOT, &format!("missing-{i}")).await.unwrap();
        }));
    }
    for j in joins {
        j.await.unwrap();
    }
    let elapsed = start.elapsed();

    // Generous bound vs the NFS soft-mount timeout (~3s) so this stays
    // stable on slow CI; the signal is "not seconds per call".
    assert!(
        elapsed < std::time::Duration::from_millis(500),
        "lookup burst took {elapsed:?}; hot path may be blocking on API"
    );
    let q = fs.hydration().pending_len() + fs.hydration().inflight_len();
    assert!(q >= 1, "expected ≥1 hydration request; got {q}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_readdir_on_empty_dir_does_not_block_on_api() {
    let api = Arc::new(crate::api::ApiClient::new(
        "http://127.0.0.1:1",
        "test-key",
        "test-namespace",
    ));
    let db = Arc::new(super::db::Db::open_in_memory().unwrap());
    let fs = Arc::new(SupermemoryFs::with_api(db, api));

    let mut dir_inos = Vec::new();
    for i in 0..30 {
        let attr = fs
            .mkdir(ROOT, &format!("d{i}"), 0o755, UID, GID)
            .await
            .unwrap();
        dir_inos.push(attr.ino);
    }

    let start = std::time::Instant::now();
    let mut joins = Vec::new();
    for ino in dir_inos {
        let fs_c = fs.clone();
        joins.push(tokio::spawn(async move {
            let names = fs_c.readdir(ino).await.unwrap().unwrap();
            assert!(names.is_empty());
        }));
    }
    for j in joins {
        j.await.unwrap();
    }
    let elapsed = start.elapsed();
    assert!(
        elapsed < std::time::Duration::from_millis(500),
        "readdir burst took {elapsed:?}; empty-dir hot path may be blocking on API"
    );
}

// ─── API v5 identity and sync-state regressions ─────────────────────

fn pathless_doc(id: &str, content: &str) -> Document {
    let mut doc = doc_with(id, "", "text", content, "done");
    doc.filepath = None;
    doc
}

async fn read_file(fs: &SupermemoryFs, name: &str) -> Option<Vec<u8>> {
    let attr = fs.lookup(ROOT, name).await.unwrap()?;
    Some(fs.db().read_all_content(attr.ino))
}

fn online_fs() -> Arc<SupermemoryFs> {
    let api = Arc::new(crate::api::ApiClient::new(
        "http://127.0.0.1:1",
        "test-key",
        "test-namespace",
    ));
    let db = Arc::new(super::db::Db::open_in_memory().unwrap());
    Arc::new(SupermemoryFs::with_api(db, api))
}

// A document without a filepath is shown as `<id>.md`. Under v5 that ID is
// caller-chosen, so it can equal a real file's name.
#[tokio::test]
async fn test_pathless_doc_does_not_take_over_explicit_file() {
    let fs = fs();
    fs.reconcile_one(&doc_with("doc-a", "/report.md", "text", "explicit", "done"))
        .unwrap();
    fs.reconcile_one(&pathless_doc("report", "pathless"))
        .unwrap();

    assert_eq!(
        read_file(&fs, "report.md").await.as_deref(),
        Some(&b"explicit"[..])
    );
    let explicit_ino = fs.lookup(ROOT, "report.md").await.unwrap().unwrap().ino;
    assert_eq!(
        fs.db().get_remote_id(explicit_ino).as_deref(),
        Some("doc-a")
    );

    let pathless_ino = fs
        .db()
        .ino_by_remote_id("report")
        .expect("pathless doc kept");
    assert_ne!(pathless_ino, explicit_ino);
    assert_eq!(fs.db().read_all_content(pathless_ino), b"pathless");
}

#[tokio::test]
async fn test_explicit_file_does_not_take_over_pathless_doc() {
    let fs = fs();
    fs.reconcile_one(&pathless_doc("report", "pathless"))
        .unwrap();
    fs.reconcile_one(&doc_with("doc-a", "/report.md", "text", "explicit", "done"))
        .unwrap();

    assert_eq!(
        read_file(&fs, "report.md").await.as_deref(),
        Some(&b"explicit"[..])
    );
    let explicit_ino = fs.lookup(ROOT, "report.md").await.unwrap().unwrap().ino;
    assert_eq!(
        fs.db().get_remote_id(explicit_ino).as_deref(),
        Some("doc-a")
    );

    let pathless_ino = fs
        .db()
        .ino_by_remote_id("report")
        .expect("pathless doc kept");
    assert_ne!(pathless_ino, explicit_ino);
    assert_eq!(fs.db().read_all_content(pathless_ino), b"pathless");
}

#[tokio::test]
async fn test_pathless_doc_keeps_its_name_across_passes() {
    let fs = fs();
    fs.reconcile_one(&doc_with("doc-a", "/report.md", "text", "explicit", "done"))
        .unwrap();
    fs.reconcile_one(&pathless_doc("report", "first")).unwrap();
    let ino = fs.db().ino_by_remote_id("report").unwrap();

    let mut newer = pathless_doc("report", "second");
    newer.updated_at = "2026-01-02T00:00:00.000Z".to_string();
    fs.reconcile_one(&newer).unwrap();

    assert_eq!(fs.db().ino_by_remote_id("report"), Some(ino));
    assert_eq!(fs.db().read_all_content(ino), b"second");
    assert_eq!(
        read_file(&fs, "report.md").await.as_deref(),
        Some(&b"explicit"[..])
    );
}

#[tokio::test]
async fn test_pathless_doc_with_unsafe_id_gets_one_root_file() {
    let fs = fs();
    for id in ["../escape", "a/b/c", "..", &"x".repeat(255)] {
        fs.reconcile_one(&pathless_doc(id, "body")).unwrap();
        assert!(
            fs.db().ino_by_remote_id(id).is_some(),
            "no file for id {id:?}"
        );
    }
    let names = fs.readdir(ROOT).await.unwrap().unwrap();
    assert_eq!(names.len(), 4, "expected four root files, got {names:?}");
    for name in &names {
        assert!(
            name.len() <= 255 && name.ends_with(".md"),
            "bad name {name:?}"
        );
        assert!(!name.starts_with('.'), "hidden or dot name {name:?}");
    }
}

#[tokio::test]
async fn test_plain_ids_keep_the_plain_name() {
    let fs = fs();
    fs.reconcile_one(&pathless_doc("zL6uf4sYb1S3no9xt4foui", "body"))
        .unwrap();
    assert!(fs
        .lookup(ROOT, "zL6uf4sYb1S3no9xt4foui.md")
        .await
        .unwrap()
        .is_some());
}

// The status poller applies an answer that may be older than a local
// unlink. It must refresh mapped files only, never bring one back.
#[tokio::test]
async fn test_inflight_reconcile_never_recreates_an_unlinked_file() {
    use crate::cache::fs::ReconcileOutcome;

    let fs = fs();
    let doc = doc_with("doc-a", "/gone.md", "text", "body", "done");
    fs.reconcile_one(&doc).unwrap();
    fs.unlink(ROOT, "gone.md").await.unwrap();

    let outcome = fs.reconcile_inflight_document(&doc).unwrap();
    assert_eq!(outcome, ReconcileOutcome::Unchanged);
    assert!(fs.lookup(ROOT, "gone.md").await.unwrap().is_none());
    assert!(fs.db().ino_by_remote_id("doc-a").is_none());
}

#[tokio::test]
async fn test_inflight_reconcile_does_not_undo_a_local_rename() {
    use crate::cache::fs::ReconcileOutcome;

    let fs = fs();
    let doc = doc_with("doc-a", "/old.md", "text", "body", "done");
    fs.reconcile_one(&doc).unwrap();
    fs.rename(ROOT, "old.md", ROOT, "new.md").await.unwrap();

    let mut newer = doc.clone();
    newer.updated_at = "2026-01-02T00:00:00.000Z".to_string();
    let outcome = fs.reconcile_inflight_document(&newer).unwrap();
    assert_eq!(outcome, ReconcileOutcome::DeferredProcessing);
    assert!(fs.lookup(ROOT, "new.md").await.unwrap().is_some());
    assert!(fs.lookup(ROOT, "old.md").await.unwrap().is_none());
}

// The push worker clears the dirty mark with the value it saw before it read
// the content. A write that landed during the upload must stay dirty, or its
// close would enqueue nothing and a pull could overwrite it.
#[tokio::test]
async fn test_upload_ack_keeps_a_newer_write_dirty() {
    let fs = online_fs();
    let (attr, handle) = fs
        .create_file(ROOT, "note.md", 0o644, UID, GID)
        .await
        .unwrap();
    handle.write(0, b"one").await.unwrap();
    let seen_by_worker = fs.dirty_since_of(attr.ino);
    assert!(seen_by_worker.is_some());

    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    handle.write(0, b"two").await.unwrap();
    fs.db().clear_dirty_if_unchanged(attr.ino, seen_by_worker);
    assert!(
        fs.dirty_since_of(attr.ino).is_some(),
        "newer write lost its dirty mark"
    );

    handle.flush().await.unwrap();
    assert!(
        fs.push_queue_inspect("/note.md").is_some(),
        "newer write was never queued"
    );

    let current = fs.dirty_since_of(attr.ino);
    fs.db().clear_dirty_if_unchanged(attr.ino, current);
    assert!(fs.dirty_since_of(attr.ino).is_none());
}

#[tokio::test]
async fn test_read_only_close_enqueues_nothing() {
    let fs = online_fs();
    fs.reconcile_one(&doc_with("doc-a", "/note.md", "text", "body", "done"))
        .unwrap();
    let attr = fs.lookup(ROOT, "note.md").await.unwrap().unwrap();
    let handle = fs.open(attr.ino, libc::O_RDONLY).await.unwrap();
    handle.read(0, 4).await.unwrap();
    handle.flush().await.unwrap();
    assert_eq!(fs.push_queue_len(), 0);
}

// Shortening a file arrives as SETATTR with no write or close after it.
#[tokio::test]
async fn test_truncate_enqueues_an_update() {
    let fs = online_fs();
    fs.reconcile_one(&doc_with(
        "doc-a",
        "/note.md",
        "text",
        "fifteen bytes!!",
        "done",
    ))
    .unwrap();
    let attr = fs.lookup(ROOT, "note.md").await.unwrap().unwrap();

    let shrink = SetAttr {
        size: Some(7),
        ..Default::default()
    };
    fs.setattr(attr.ino, shrink).await.unwrap();

    assert_eq!(fs.db().read_all_content(attr.ino), b"fifteen");
    let row = fs
        .push_queue_inspect("/note.md")
        .expect("truncate must queue an upload");
    assert_eq!(row.op, "update");
    assert_eq!(row.remote_id.as_deref(), Some("doc-a"));
}

#[tokio::test]
async fn test_setattr_with_unchanged_size_is_not_an_edit() {
    let fs = online_fs();
    fs.reconcile_one(&doc_with("doc-a", "/note.md", "text", "body", "done"))
        .unwrap();
    let attr = fs.lookup(ROOT, "note.md").await.unwrap().unwrap();

    let same = SetAttr {
        size: Some(4),
        ..Default::default()
    };
    fs.setattr(attr.ino, same).await.unwrap();

    assert!(fs.dirty_since_of(attr.ino).is_none());
    assert_eq!(fs.push_queue_len(), 0);
}

#[tokio::test]
async fn test_unlink_queues_delete_for_the_mapped_document() {
    let fs = online_fs();
    fs.reconcile_one(&doc_with("doc-a", "/note.md", "text", "body", "done"))
        .unwrap();
    fs.unlink(ROOT, "note.md").await.unwrap();

    let row = fs.push_queue_inspect("/note.md").expect("delete queued");
    assert_eq!(row.op, "delete");
    assert_eq!(row.remote_id.as_deref(), Some("doc-a"));
}

// A daemon killed mid-request leaves its row marked inflight; nothing would
// ever claim it again.
#[test]
fn test_stale_inflight_rows_are_released() {
    let db = Db::open_in_memory().unwrap();
    db.push_queue_upsert("/a.md", PushOp::Create, Some(2), None, None, 1);
    assert!(db.push_queue_claim_next(10).is_some());
    assert!(db.push_queue_claim_next(10).is_none());

    assert_eq!(db.push_queue_release_inflight(), 1);
    assert!(db.push_queue_claim_next(10).is_some());
}

#[test]
fn test_create_attempt_marker_round_trips() {
    let db = Db::open_in_memory().unwrap();
    assert!(!db.create_attempted(7));
    db.set_create_attempted(7, true);
    assert!(db.create_attempted(7));
    assert!(!db.create_attempted(8));
    db.set_create_attempted(7, false);
    assert!(!db.create_attempted(7));
}

// A rejected upload is parked. The error file tells the user to copy the
// source again, so a real write, a delete, or a rename has to un-park it;
// merely closing the file must not.
#[tokio::test]
async fn test_rejected_upload_is_retried_after_a_new_write() {
    let fs = online_fs();
    let (attr, handle) = fs
        .create_file(ROOT, "doc.pdf", 0o644, UID, GID)
        .await
        .unwrap();
    handle.write(0, b"first").await.unwrap();
    handle.flush().await.unwrap();
    let rejected_at = fs.dirty_since_of(attr.ino).unwrap() + 1_000;
    fs.db()
        .push_queue_poison("/doc.pdf", 409, "rejected", rejected_at);
    assert!(fs.db().push_queue_claim_next(i64::MAX).is_none());

    // Closing without a newer write leaves the row parked.
    handle.flush().await.unwrap();
    assert!(fs.db().push_queue_claim_next(i64::MAX).is_none());

    fs.db().set_dirty_since(attr.ino, Some(rejected_at + 1));
    handle.flush().await.unwrap();
    let job = fs
        .db()
        .push_queue_claim_next(i64::MAX)
        .expect("a write after the rejection must be sent");
    assert_eq!(job.filepath, "/doc.pdf");
}

#[tokio::test]
async fn test_rejected_upload_is_retried_after_rename_or_delete() {
    let fs = online_fs();
    let (_, handle) = fs
        .create_file(ROOT, "README", 0o644, UID, GID)
        .await
        .unwrap();
    handle.write(0, b"no extension").await.unwrap();
    handle.flush().await.unwrap();
    fs.db()
        .push_queue_poison("/README", 400, "invalid filepath", i64::MAX / 2);

    fs.rename(ROOT, "README", ROOT, "README.md").await.unwrap();
    let job = fs
        .db()
        .push_queue_claim_next(i64::MAX)
        .expect("renaming to a valid name must retry the upload");
    assert_eq!(job.filepath, "/README.md");
    assert_eq!(job.op, PushOp::Create);
    fs.db()
        .push_queue_finalize_failure("/README.md", "retry", 0, 0);

    fs.db()
        .push_queue_poison("/README.md", 400, "rejected again", i64::MAX / 2);
    fs.unlink(ROOT, "README.md").await.unwrap();
    let job = fs
        .db()
        .push_queue_claim_next(i64::MAX)
        .expect("deleting a parked file must still be sent");
    assert_eq!(job.op, PushOp::Delete);
}

// The server stores trimmed text. Its copy of what we just uploaded must not
// replace the bytes the user wrote.
#[tokio::test]
async fn test_server_trimmed_echo_keeps_local_bytes() {
    let fs = fs();
    fs.reconcile_one(&doc_with("doc-a", "/note.md", "text", "hello", "done"))
        .unwrap();
    let attr = fs.lookup(ROOT, "note.md").await.unwrap().unwrap();
    let handle = fs.open(attr.ino, libc::O_RDWR).await.unwrap();
    handle.write(0, b"hello world\n").await.unwrap();
    fs.db().set_dirty_since(attr.ino, None);

    let mut echo = doc_with("doc-a", "/note.md", "text", "hello world", "done");
    echo.updated_at = "2026-01-02T00:00:00.000Z".to_string();
    fs.reconcile_one(&echo).unwrap();
    assert_eq!(fs.db().read_all_content(attr.ino), b"hello world\n");

    let mut edited = echo.clone();
    edited.content = Some("hello there".to_string());
    edited.updated_at = "2026-01-03T00:00:00.000Z".to_string();
    fs.reconcile_one(&edited).unwrap();
    assert_eq!(fs.db().read_all_content(attr.ino), b"hello there");
}

// Our previous upload finishes processing after a newer local edit was made.
// Its `updatedAt` is later than that edit, but it must not overwrite it.
#[tokio::test]
async fn test_echo_of_previous_upload_does_not_overwrite_a_pending_edit() {
    use crate::cache::fs::ReconcileOutcome;

    let fs = online_fs();
    fs.reconcile_one(&doc_with("doc-a", "/note.md", "text", "one", "done"))
        .unwrap();
    let attr = fs.lookup(ROOT, "note.md").await.unwrap().unwrap();
    let handle = fs.open(attr.ino, libc::O_RDWR).await.unwrap();
    handle.write(0, b"two").await.unwrap();
    handle.flush().await.unwrap();

    let mut echo = doc_with("doc-a", "/note.md", "text", "one", "done");
    echo.updated_at = "2999-01-01T00:00:00.000Z".to_string();
    for outcome in [
        fs.reconcile_inflight_document(&echo).unwrap(),
        fs.reconcile_one(&echo).unwrap(),
    ] {
        assert_eq!(outcome, ReconcileOutcome::SkippedDirty);
    }
    assert_eq!(fs.db().read_all_content(attr.ino), b"two");
}

// `profile.md` at the root is the virtual profile. A document whose ID is
// `profile` must not be given that name, or its content could never be read.
#[tokio::test]
async fn test_pathless_doc_named_profile_does_not_hide_behind_the_virtual_file() {
    let fs = fs();
    fs.reconcile_one(&pathless_doc("profile", "a real document"))
        .unwrap();
    let ino = fs.db().ino_by_remote_id("profile").expect("file created");
    let names = fs.readdir(ROOT).await.unwrap().unwrap();
    assert_eq!(names.len(), 1, "{names:?}");
    assert_ne!(names[0], "profile.md");
    assert_eq!(fs.lookup(ROOT, &names[0]).await.unwrap().unwrap().ino, ino);
    assert_eq!(fs.db().read_all_content(ino), b"a real document");
}

// A failed document is final until someone writes to it again; polling it
// every second for the life of the mount achieves nothing.
#[test]
fn test_failed_documents_are_not_polled() {
    let db = Db::open_in_memory().unwrap();
    for (ino, status) in [
        (10, None),
        (11, Some("queued")),
        (12, Some("failed")),
        (13, Some("done")),
    ] {
        db.set_remote_id(ino, &format!("doc-{ino}"));
        db.set_mirrored_state(ino, None, status, Some(1));
    }
    let mut waiting: Vec<u64> = db.inodes_awaiting_done().iter().map(|r| r.ino).collect();
    waiting.sort_unstable();
    assert_eq!(waiting, vec![10, 11]);
}

// ─── Second review: names, renames, and replaced binaries ───────────

/// The name a document without a filepath falls back to when its plain
/// `<id>.md` name is unavailable, discovered on a scratch filesystem.
async fn fallback_name_for(id: &str, plain_holder: Option<&str>) -> String {
    let scratch = fs();
    if let Some(holder) = plain_holder {
        scratch
            .reconcile_one(&doc_with(holder, &format!("/{id}.md"), "text", "x", "done"))
            .unwrap();
    }
    scratch.reconcile_one(&pathless_doc(id, "x")).unwrap();
    let ino = scratch.db().ino_by_remote_id(id).unwrap();
    let path = scratch.resolve_filepath(ino).unwrap();
    path.trim_start_matches('/').to_string()
}

// The fallback name is a hash of the ID, and a real file can carry exactly
// that name. It has to be checked like the plain name is, or the pathless
// document is mapped onto the real file and overwrites it.
#[tokio::test]
async fn test_pathless_doc_does_not_take_over_a_file_holding_its_fallback_name() {
    let fallback = fallback_name_for("profile", None).await;
    assert_ne!(fallback, "profile.md");

    let fs = fs();
    fs.reconcile_one(&doc_with(
        "doc-real",
        &format!("/{fallback}"),
        "text",
        "a real file",
        "done",
    ))
    .unwrap();
    let real_ino = fs.lookup(ROOT, &fallback).await.unwrap().unwrap().ino;

    fs.reconcile_one(&pathless_doc("profile", "the pathless document"))
        .unwrap();

    assert_eq!(fs.db().get_remote_id(real_ino).as_deref(), Some("doc-real"));
    assert_eq!(fs.db().read_all_content(real_ino), b"a real file");
    let pathless_ino = fs
        .db()
        .ino_by_remote_id("profile")
        .expect("pathless document still gets a file");
    assert_ne!(pathless_ino, real_ino);
    assert_eq!(
        fs.db().read_all_content(pathless_ino),
        b"the pathless document"
    );
    let names = fs.readdir(ROOT).await.unwrap().unwrap();
    assert_eq!(names.len(), 2, "{names:?}");
    assert!(!names.iter().any(|name| name == "profile.md"), "{names:?}");
}

// Same check when a stand-in is moved off its plain name to make room for
// the document that really lives there: the name it moves to may be taken.
#[tokio::test]
async fn test_stand_in_moves_aside_to_a_free_name() {
    let fallback = fallback_name_for("report", Some("holder")).await;

    let fs = fs();
    fs.reconcile_one(&pathless_doc("report", "pathless"))
        .unwrap();
    fs.reconcile_one(&doc_with(
        "doc-hash",
        &format!("/{fallback}"),
        "text",
        "holds the fallback name",
        "done",
    ))
    .unwrap();
    fs.reconcile_one(&doc_with("doc-a", "/report.md", "text", "explicit", "done"))
        .unwrap();

    let by_id = |id: &str| {
        let ino = fs
            .db()
            .ino_by_remote_id(id)
            .expect("document kept its file");
        fs.db().read_all_content(ino)
    };
    assert_eq!(by_id("report"), b"pathless");
    assert_eq!(by_id("doc-hash"), b"holds the fallback name");
    assert_eq!(by_id("doc-a"), b"explicit");
    assert_eq!(
        read_file(&fs, "report.md").await.as_deref(),
        Some(&b"explicit"[..])
    );
    assert_eq!(fs.readdir(ROOT).await.unwrap().unwrap().len(), 3);
}

// Saving a file and renaming it before the upload goes out used to leave
// only the rename in the queue. The rename now keeps hold of the inode, so
// the edit is still owed to the server and a pull cannot overwrite it.
#[tokio::test]
async fn test_rename_keeps_hold_of_an_unsent_edit() {
    use crate::cache::fs::ReconcileOutcome;

    let fs = online_fs();
    fs.reconcile_one(&doc_with("doc-a", "/old.md", "text", "one", "done"))
        .unwrap();
    let attr = fs.lookup(ROOT, "old.md").await.unwrap().unwrap();
    let handle = fs.open(attr.ino, libc::O_RDWR).await.unwrap();
    handle.write(0, b"two").await.unwrap();
    handle.flush().await.unwrap();

    fs.rename(ROOT, "old.md", ROOT, "new.md").await.unwrap();

    let job = fs
        .db()
        .push_queue_claim_next(i64::MAX)
        .expect("the rename is queued");
    assert_eq!(job.op, PushOp::Rename);
    assert_eq!(job.rename_to.as_deref(), Some("/new.md"));
    assert_eq!(
        job.content_ino,
        Some(attr.ino),
        "the rename must carry the unsent edit"
    );
    assert!(fs.db().has_pending_push(attr.ino));

    // The rename bumps the document's timestamp on the server. The copy it
    // sends back still has the old content and must not replace the edit.
    let mut echo = doc_with("doc-a", "/new.md", "text", "one", "done");
    echo.updated_at = "2999-01-01T00:00:00.000Z".to_string();
    assert_eq!(
        fs.reconcile_one(&echo).unwrap(),
        ReconcileOutcome::SkippedDirty
    );
    assert_eq!(fs.db().read_all_content(attr.ino), b"two");
}

// A file with nothing unsent renames exactly as before.
#[tokio::test]
async fn test_rename_of_a_clean_file_carries_no_content() {
    let fs = online_fs();
    fs.reconcile_one(&doc_with("doc-a", "/old.md", "text", "one", "done"))
        .unwrap();
    fs.rename(ROOT, "old.md", ROOT, "new.md").await.unwrap();

    let job = fs.db().push_queue_claim_next(i64::MAX).unwrap();
    assert_eq!(job.op, PushOp::Rename);
    assert_eq!(job.content_ino, None);
}

fn pdf_doc(url: &str, updated_at: &str) -> Document {
    let mut doc = doc_with("doc-pdf", "/paper.pdf", "pdf", "extracted text", "done");
    doc.url = Some(url.to_string());
    doc.updated_at = updated_at.to_string();
    doc
}

/// A mounted PDF whose bytes were downloaded from `url`.
async fn mounted_pdf(fs: &SupermemoryFs, url: &str) -> u64 {
    use crate::cache::fs::ReconcileOutcome;

    let first = pdf_doc(url, "2026-01-01T00:00:00.000Z");
    assert_eq!(
        fs.reconcile_one(&first).unwrap(),
        ReconcileOutcome::NeedsRehydrate
    );
    let ino = fs.db().ino_by_remote_id("doc-pdf").unwrap();
    assert!(fs.rehydrate_raw_bytes(ino, b"%PDF old", None).unwrap());
    fs.record_raw_source(ino, url);
    ino
}

// Another writer replaced the PDF. The server stores every upload under a
// new key, so the download link points somewhere new and the bytes have to
// be fetched again. They used to be fetched only when the file first
// appeared.
#[tokio::test]
async fn test_replaced_binary_is_downloaded_again() {
    use crate::cache::fs::ReconcileOutcome;

    let fs = fs();
    let ino = mounted_pdf(&fs, "https://files.test/key-1.pdf?sig=aaa").await;

    let replaced = pdf_doc(
        "https://files.test/key-2.pdf?sig=bbb",
        "2026-01-02T00:00:00.000Z",
    );
    assert_eq!(
        fs.reconcile_one(&replaced).unwrap(),
        ReconcileOutcome::NeedsRehydrate
    );
    assert!(fs.rehydrate_raw_bytes(ino, b"%PDF new", None).unwrap());
    fs.record_raw_source(ino, replaced.url.as_deref().unwrap());
    assert_eq!(fs.db().read_all_content(ino), b"%PDF new");

    // Seen again with nothing replaced: no further download.
    assert_ne!(
        fs.reconcile_one(&replaced).unwrap(),
        ReconcileOutcome::NeedsRehydrate
    );
}

// The link is signed afresh on every listing. A new signature on the same
// stored file is not a replacement.
#[tokio::test]
async fn test_resigned_link_to_the_same_file_is_not_a_replacement() {
    use crate::cache::fs::ReconcileOutcome;

    let fs = fs();
    mounted_pdf(&fs, "https://files.test/key-1.pdf?sig=aaa").await;

    let resigned = pdf_doc(
        "https://files.test/key-1.pdf?sig=zzz",
        "2026-01-02T00:00:00.000Z",
    );
    assert_ne!(
        fs.reconcile_one(&resigned).unwrap(),
        ReconcileOutcome::NeedsRehydrate
    );
}

// The status poller reads single documents, which carry no download link.
// It can mirror the new timestamp before the pull loop sees the document,
// and that must not hide the replacement from the pull.
#[tokio::test]
async fn test_replacement_is_noticed_after_the_poller_mirrored_the_timestamp() {
    use crate::cache::fs::ReconcileOutcome;

    let fs = fs();
    mounted_pdf(&fs, "https://files.test/key-1.pdf?sig=aaa").await;

    let replaced = pdf_doc(
        "https://files.test/key-2.pdf?sig=bbb",
        "2026-01-02T00:00:00.000Z",
    );
    let mut as_polled = replaced.clone();
    as_polled.url = None;
    assert_ne!(
        fs.reconcile_inflight_document(&as_polled).unwrap(),
        ReconcileOutcome::NeedsRehydrate
    );
    assert_eq!(
        fs.reconcile_one(&replaced).unwrap(),
        ReconcileOutcome::NeedsRehydrate
    );
}

// An edit that is still waiting to be uploaded wins over the replacement,
// both when the download is being decided and when it lands.
#[tokio::test]
async fn test_replaced_binary_does_not_overwrite_an_unsent_edit() {
    use crate::cache::fs::ReconcileOutcome;

    let fs = online_fs();
    let ino = mounted_pdf(&fs, "https://files.test/key-1.pdf?sig=aaa").await;
    let replaced = pdf_doc(
        "https://files.test/key-2.pdf?sig=bbb",
        "2026-01-02T00:00:00.000Z",
    );

    // The write lands while the download is in flight.
    let dirty_before = fs.dirty_since_of(ino);
    let handle = fs.open(ino, libc::O_RDWR).await.unwrap();
    handle.write(0, b"%PDF mine").await.unwrap();
    assert!(!fs
        .rehydrate_raw_bytes(ino, b"%PDF theirs", dirty_before)
        .unwrap());
    assert_eq!(fs.db().read_all_content(ino), b"%PDF mine");

    // Once it is queued, the pull does not ask for the download at all.
    handle.flush().await.unwrap();
    assert_eq!(
        fs.reconcile_one(&replaced).unwrap(),
        ReconcileOutcome::SkippedDirty
    );
}

// A download that matches what the file already holds is accepted without
// rewriting it, so the file's modification time does not move.
#[tokio::test]
async fn test_identical_download_leaves_the_file_untouched() {
    let fs = fs();
    let ino = mounted_pdf(&fs, "https://files.test/key-1.pdf?sig=aaa").await;
    let before = fs.getattr(ino).await.unwrap().unwrap().mtime;
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;

    assert!(fs.rehydrate_raw_bytes(ino, b"%PDF old", None).unwrap());
    assert_eq!(fs.getattr(ino).await.unwrap().unwrap().mtime, before);
}
