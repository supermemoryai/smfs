//! SQLite database wrapper for the local filesystem cache.

use std::path::Path;
use std::sync::Arc;

use parking_lot::Mutex;
use rusqlite::Connection;
use tokio::sync::Notify;

use crate::vfs::{FileAttr, Timestamp, DEFAULT_DIR_MODE, PREFERRED_BLOCK_SIZE};

/// Default chunk size for file data storage (bytes).
pub const DEFAULT_CHUNK_SIZE: usize = 4096;

/// Root inode number. Always 1, matching POSIX convention.
pub const ROOT_INO: u64 = 1;

/// Maximum dentry cache entries.
pub const DENTRY_CACHE_MAX: usize = 10_000;

/// SQLite-backed persistent store for filesystem metadata and content.
///
/// Wraps a single `rusqlite::Connection` behind a `Mutex` for safe
/// concurrent access from async trait methods. SQLite doesn't benefit
/// from connection pooling, so a single serialized connection is the
/// correct approach.
pub struct Db {
    pub(crate) conn: Mutex<Connection>,
    pub(crate) chunk_size: usize,
    /// Fires on every `push_queue_upsert`; the push worker `.notified().await`s
    /// it to wake up immediately instead of waiting for the next poll tick.
    pub(crate) push_notify: Arc<Notify>,
}

impl Db {
    /// Open (or create) a database at the given path.
    ///
    /// Sets WAL journal mode, configures pragmas for performance, creates
    /// tables if they don't exist, and ensures the root inode is present.
    pub fn open(path: &Path) -> anyhow::Result<Self> {
        let conn = Connection::open(path)?;
        Self::configure_and_init(conn)
    }

    /// Open an in-memory database (for tests).
    pub fn open_in_memory() -> anyhow::Result<Self> {
        let conn = Connection::open_in_memory()?;
        Self::configure_and_init(conn)
    }

    fn configure_and_init(conn: Connection) -> anyhow::Result<Self> {
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA busy_timeout = 5000;
             PRAGMA foreign_keys = OFF;",
        )?;

        // Create tables. (Safe on fresh DB; no-op on an existing one.)
        conn.execute_batch(include_str!("schema.sql"))?;

        // Apply additive migrations for databases that existed before a column
        // was added to CREATE TABLE. SQLite has no `ADD COLUMN IF NOT EXISTS`,
        // so we attempt each ALTER and ignore duplicate-column errors.
        let migrations = [
            "ALTER TABLE fs_inode  ADD COLUMN dirty_since         INTEGER",
            "ALTER TABLE fs_remote ADD COLUMN mirrored_updated_at INTEGER",
            "ALTER TABLE fs_remote ADD COLUMN last_status         TEXT",
            "ALTER TABLE fs_remote ADD COLUMN last_status_at      INTEGER",
            // M8: push_queue gains a remote_id column (renamed from inflight_remote_id
            // for semantic clarity — known at enqueue time for update/delete/rename).
            "ALTER TABLE push_queue ADD COLUMN remote_id TEXT",
            "ALTER TABLE fs_inode   ADD COLUMN derived     INTEGER NOT NULL DEFAULT 0",
            "ALTER TABLE push_queue ADD COLUMN poisoned    INTEGER NOT NULL DEFAULT 0",
            "ALTER TABLE push_queue ADD COLUMN last_status INTEGER",
            "ALTER TABLE push_queue ADD COLUMN next_content_ino INTEGER",
        ];
        for sql in migrations {
            if let Err(e) = conn.execute(sql, []) {
                let msg = e.to_string();
                if !msg.contains("duplicate column") {
                    return Err(e.into());
                }
            }
        }

        let db = Self {
            conn: Mutex::new(conn),
            chunk_size: DEFAULT_CHUNK_SIZE,
            push_notify: Arc::new(Notify::new()),
        };

        db.ensure_root()?;
        db.ensure_config()?;
        db.push_queue_release_inflight();

        Ok(db)
    }

    /// Handle that the push worker awaits to wake on enqueue.
    pub(crate) fn push_notify(&self) -> Arc<Notify> {
        self.push_notify.clone()
    }

    /// Ensure the root directory inode (ino=1) exists.
    fn ensure_root(&self) -> anyhow::Result<()> {
        let conn = self.conn.lock();
        let exists: bool = conn.query_row(
            "SELECT COUNT(*) > 0 FROM fs_inode WHERE ino = ?1",
            [ROOT_INO as i64],
            |row| row.get(0),
        )?;

        if !exists {
            let now = Timestamp::now();
            conn.execute(
                "INSERT INTO fs_inode (ino, mode, nlink, uid, gid, size, atime, mtime, ctime, rdev, atime_nsec, mtime_nsec, ctime_nsec)
                 VALUES (?1, ?2, 2, 0, 0, 0, ?3, ?4, ?5, 0, ?6, ?7, ?8)",
                rusqlite::params![
                    ROOT_INO as i64,
                    DEFAULT_DIR_MODE as i64,
                    now.sec,
                    now.sec,
                    now.sec,
                    now.nsec,
                    now.nsec,
                    now.nsec,
                ],
            )?;
        }
        Ok(())
    }

    /// Ensure default config values exist.
    fn ensure_config(&self) -> anyhow::Result<()> {
        let conn = self.conn.lock();
        conn.execute(
            "INSERT OR IGNORE INTO fs_config (key, value) VALUES ('chunk_size', ?1)",
            [self.chunk_size.to_string()],
        )?;
        conn.execute(
            "INSERT OR REPLACE INTO fs_config (key, value) VALUES ('schema_version', '2')",
            [],
        )?;
        Ok(())
    }

    pub(crate) fn document_create_id(&self, ino: u64) -> rusqlite::Result<String> {
        let conn = self.conn.lock();
        conn.execute(
            "INSERT OR IGNORE INTO fs_config (key, value) VALUES ('document_id_prefix', 'smfs-' || lower(hex(randomblob(16))))",
            [],
        )?;
        conn.query_row(
            "SELECT value || '-' || ?1 FROM fs_config WHERE key = 'document_id_prefix'",
            [ino as i64],
            |row| row.get(0),
        )
    }

    /// The path an inode has now, or None if it was deleted.
    pub(crate) fn resolve_filepath(&self, ino: u64) -> Option<String> {
        if ino == ROOT_INO {
            return Some("/".to_string());
        }

        let conn = self.conn.lock();
        let mut parts = Vec::new();
        let mut current = ino;

        loop {
            if current == ROOT_INO {
                break;
            }
            let row: Option<(String, i64)> = conn
                .query_row(
                    "SELECT name, parent_ino FROM fs_dentry WHERE ino = ?1",
                    [current as i64],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .ok();
            match row {
                Some((name, parent_ino)) => {
                    parts.push(name);
                    current = parent_ino as u64;
                }
                None => return None,
            }
        }

        parts.reverse();
        Some(format!("/{}", parts.join("/")))
    }

    /// Look up the remote document ID for an inode, if one has been stored.
    pub(crate) fn get_remote_id(&self, ino: u64) -> Option<String> {
        let conn = self.conn.lock();
        conn.query_row(
            "SELECT remote_id FROM fs_remote WHERE ino = ?1",
            [ino as i64],
            |row| row.get(0),
        )
        .ok()
    }

    /// Store or update the remote document ID for an inode.
    pub(crate) fn set_remote_id(&self, ino: u64, remote_id: &str) {
        let conn = self.conn.lock();
        let _ = conn.execute(
            "INSERT OR REPLACE INTO fs_remote (ino, remote_id) VALUES (?1, ?2)",
            rusqlite::params![ino as i64, remote_id],
        );
    }

    /// Remove the remote document ID mapping for an inode.
    pub(crate) fn delete_remote_id(&self, ino: u64) {
        let conn = self.conn.lock();
        let _ = conn.execute("DELETE FROM fs_remote WHERE ino = ?1", [ino as i64]);
    }

    /// Mark an inode as locally dirty (user wrote to it) at the given epoch-ms.
    /// The pull reconciler will not clobber this inode if its `dirty_since` is
    /// newer than the remote `updatedAt`.
    pub(crate) fn set_dirty_since(&self, ino: u64, epoch_ms: Option<i64>) {
        let conn = self.conn.lock();
        let _ = conn.execute(
            "UPDATE fs_inode SET dirty_since = ?2 WHERE ino = ?1",
            rusqlite::params![ino as i64, epoch_ms],
        );
    }

    /// No-op if a write landed since the push worker read the watermark.
    pub(crate) fn clear_dirty_if_unchanged(&self, ino: u64, observed: Option<i64>) {
        let conn = self.conn.lock();
        let _ = conn.execute(
            "UPDATE fs_inode SET dirty_since = NULL WHERE ino = ?1 AND dirty_since IS ?2",
            rusqlite::params![ino as i64, observed],
        );
    }

    pub(crate) fn has_pending_push(&self, ino: u64) -> bool {
        let conn = self.conn.lock();
        conn.query_row(
            "SELECT COUNT(*) > 0 FROM push_queue
              WHERE poisoned = 0
                AND (content_ino = ?1 OR pending_content_ino = ?1 OR next_content_ino = ?1)",
            [ino as i64],
            |r| r.get(0),
        )
        .unwrap_or(false)
    }

    /// Queue an edited file, unless its own rename to this path is still waiting and will send it.
    pub(crate) fn push_queue_edit(
        &self,
        filepath: &str,
        op: PushOp,
        ino: u64,
        remote_id: Option<&str>,
        now_ms: i64,
    ) {
        if self.is_being_renamed_to(ino, filepath) {
            return;
        }
        self.push_queue_upsert(filepath, op, Some(ino), None, remote_id, now_ms);
    }

    fn is_being_renamed_to(&self, ino: u64, filepath: &str) -> bool {
        let conn = self.conn.lock();
        conn.query_row(
            "SELECT COUNT(*) > 0 FROM push_queue
              WHERE poisoned = 0 AND filepath <> ?2
                AND ((op = 'rename' AND rename_to = ?2
                      AND (content_ino = ?1
                           OR remote_id = (SELECT remote_id FROM fs_remote WHERE ino = ?1)))
                  OR (pending_op = 'rename' AND pending_rename_to = ?2
                      AND (content_ino = ?1 OR pending_content_ino = ?1)))",
            rusqlite::params![ino as i64, filepath],
            |r| r.get(0),
        )
        .unwrap_or(false)
    }

    /// A queued rename or delete will move this document, so a pull must leave it alone.
    pub(crate) fn is_leaving_its_path(&self, remote_id: &str) -> bool {
        let conn = self.conn.lock();
        conn.query_row(
            "SELECT COUNT(*) > 0 FROM push_queue
              WHERE poisoned = 0 AND remote_id = ?1
                AND (op IN ('rename', 'delete') OR pending_op IN ('rename', 'delete'))",
            [remote_id],
            |r| r.get(0),
        )
        .unwrap_or(false)
    }

    /// The row at the old path can hold the delete of the file this one replaced, so it stays.
    pub(crate) fn push_queue_rename(
        &self,
        old_fp: &str,
        new_fp: &str,
        ino: u64,
        content_ino: Option<u64>,
        remote_id: Option<&str>,
        now_ms: i64,
    ) {
        let moved_on = {
            let conn = self.conn.lock();
            let delete_waiting: bool = conn
                .query_row(
                    "SELECT poisoned = 0 AND (op = 'delete' OR pending_op = 'delete')
                       FROM push_queue WHERE filepath = ?1",
                    [old_fp],
                    |r| r.get(0),
                )
                .unwrap_or(false);
            delete_waiting
                && conn
                    .execute(
                        "UPDATE push_queue
                            SET rename_to = CASE WHEN op = 'rename' THEN ?1 ELSE rename_to END,
                                pending_rename_to = CASE WHEN op = 'rename'
                                                    THEN pending_rename_to ELSE ?1 END
                          WHERE poisoned = 0 AND filepath <> ?2
                            AND ((op = 'rename' AND remote_id = ?3)
                              OR (op <> 'rename' AND pending_op = 'rename'
                                  AND (content_ino = ?4 OR pending_content_ino = ?4)))",
                        rusqlite::params![new_fp, old_fp, remote_id, ino as i64],
                    )
                    .unwrap_or(0)
                    > 0
        };
        if !moved_on {
            self.push_queue_upsert(
                old_fp,
                PushOp::Rename,
                content_ino,
                Some(new_fp),
                remote_id,
                now_ms,
            );
        }
    }

    /// A file deleted before its rename went out: that queue row deletes its document instead.
    pub(crate) fn push_queue_delete_file(
        &self,
        filepath: &str,
        ino: u64,
        remote_id: Option<&str>,
        now_ms: i64,
    ) {
        let handled = {
            let conn = self.conn.lock();
            let renames = conn
                .execute(
                    "UPDATE push_queue
                        SET op          = 'delete',
                            content_ino = NULL,
                            rename_to   = CASE WHEN inflight_started_at IS NULL
                                          THEN NULL ELSE rename_to END,
                            attempt     = 0,
                            last_error  = NULL,
                            updated_at  = ?2
                      WHERE op = 'rename' AND poisoned = 0 AND remote_id = ?1",
                    rusqlite::params![remote_id, now_ms],
                )
                .unwrap_or(0);
            let behind_upload = conn
                .execute(
                    "UPDATE push_queue
                        SET pending_op = 'delete', pending_content_ino = NULL,
                            pending_rename_to = NULL
                      WHERE pending_op = 'rename' AND poisoned = 0 AND op <> 'rename'
                        AND (content_ino = ?1 OR pending_content_ino = ?1)",
                    [ino as i64],
                )
                .unwrap_or(0);
            renames + behind_upload > 0
        };
        if handled {
            self.push_notify.notify_one();
        } else {
            self.push_queue_upsert(filepath, PushOp::Delete, None, None, remote_id, now_ms);
        }
    }

    pub(crate) fn name_count(&self, ino: u64) -> i64 {
        let conn = self.conn.lock();
        conn.query_row(
            "SELECT COUNT(*) FROM fs_dentry WHERE ino = ?1",
            [ino as i64],
            |r| r.get(0),
        )
        .unwrap_or(0)
    }

    pub(crate) fn file_exists(&self, ino: u64) -> bool {
        let conn = self.conn.lock();
        conn.query_row(
            "SELECT COUNT(*) > 0 FROM fs_inode WHERE ino = ?1",
            [ino as i64],
            |r| r.get(0),
        )
        .unwrap_or(true)
    }

    /// On a failed lookup the answer is yes, so a delete never goes out on a guess.
    pub(crate) fn belongs_to_a_file(&self, remote_id: &str) -> bool {
        let conn = self.conn.lock();
        conn.query_row(
            "SELECT COUNT(*) > 0 FROM fs_remote r JOIN fs_inode i ON i.ino = r.ino
              WHERE r.remote_id = ?1",
            [remote_id],
            |r| r.get(0),
        )
        .unwrap_or(true)
    }

    pub(crate) fn has_unsent_upload_to(&self, remote_id: &str, except_filepath: &str) -> bool {
        let conn = self.conn.lock();
        conn.query_row(
            "SELECT COUNT(*) > 0 FROM push_queue
              WHERE poisoned = 0 AND remote_id = ?1 AND filepath <> ?2
                AND op IN ('create', 'update', 'upload_binary')",
            [remote_id, except_filepath],
            |r| r.get(0),
        )
        .unwrap_or(true)
    }

    /// The server can list a new document before its upload has returned the ID.
    pub(crate) fn is_upload_of_another_file(
        &self,
        filepath: &str,
        remote_id: &str,
        ino: u64,
    ) -> bool {
        let uploading: Option<i64> = {
            let conn = self.conn.lock();
            conn.query_row(
                "SELECT content_ino FROM push_queue
                  WHERE filepath = ?1 AND remote_id IS NULL AND op IN ('create', 'upload_binary')",
                [filepath],
                |r| r.get(0),
            )
            .ok()
            .flatten()
        };
        uploading.map(|n| n as u64).is_some_and(|other| {
            other != ino
                && self
                    .document_create_id(other)
                    .is_ok_and(|id| id == remote_id)
        })
    }

    /// The file is gone, so sending this row would upload an empty document.
    pub(crate) fn push_queue_skip_upload(&self, job: &PushJob, ino: u64, now_ms: i64) {
        if job.remote_id.is_none() && self.create_attempted(ino) {
            if let Ok(id) = self.document_create_id(ino) {
                self.push_queue_set_remote_id(&job.filepath, &id);
            }
        }
        self.push_queue_finalize_success(&job.filepath, now_ms);
        self.push_notify.notify_one();
    }

    /// Two files uploading into one document would overwrite each other, so only its owner may.
    pub(crate) fn claim_document(&self, filepath: &str, ino: u64, remote_id: &str) -> bool {
        let conn = self.conn.lock();
        take_over_document(&conn, ino as i64, remote_id);
        let taken: bool = conn
            .query_row(
                "SELECT COUNT(*) > 0 FROM fs_remote WHERE remote_id = ?1 AND ino <> ?2",
                rusqlite::params![remote_id, ino as i64],
                |r| r.get(0),
            )
            .unwrap_or(false);
        if taken {
            let _ = conn.execute(
                "UPDATE push_queue SET remote_id = NULL WHERE filepath = ?1",
                [filepath],
            );
        }
        !taken
    }

    pub(crate) fn has_unsent_rename_to(&self, filepath: &str) -> bool {
        let conn = self.conn.lock();
        conn.query_row(
            "SELECT COUNT(*) > 0 FROM push_queue
              WHERE poisoned = 0
                AND ((op = 'rename' AND rename_to = ?1)
                  OR (pending_op = 'rename' AND pending_rename_to = ?1))",
            [filepath],
            |r| r.get(0),
        )
        .unwrap_or(false)
    }

    pub(crate) fn create_attempted(&self, ino: u64) -> bool {
        self.sync_meta_get(&create_attempt_key(ino)).is_some()
    }

    pub(crate) fn set_create_attempted(&self, ino: u64, attempted: bool) {
        let key = create_attempt_key(ino);
        if attempted {
            self.sync_meta_set(&key, "1");
        } else {
            let conn = self.conn.lock();
            let _ = conn.execute("DELETE FROM sync_meta WHERE key = ?1", [key]);
        }
    }

    /// Rows left inflight by a daemon that died are handed back to the queue.
    pub(crate) fn push_queue_release_inflight(&self) -> usize {
        let conn = self.conn.lock();
        conn.execute(
            "UPDATE push_queue SET inflight_started_at = NULL WHERE inflight_started_at IS NOT NULL",
            [],
        )
        .unwrap_or(0)
    }

    /// Get the dirty watermark for an inode, if any.
    pub(crate) fn get_dirty_since(&self, ino: u64) -> Option<i64> {
        let conn = self.conn.lock();
        conn.query_row(
            "SELECT dirty_since FROM fs_inode WHERE ino = ?1",
            [ino as i64],
            |row| row.get::<_, Option<i64>>(0),
        )
        .ok()
        .flatten()
    }

    /// Update the remote sync state for an inode's fs_remote row. No-op if
    /// the row doesn't exist — call `set_remote_id` first.
    pub(crate) fn set_mirrored_state(
        &self,
        ino: u64,
        mirrored_updated_at: Option<i64>,
        last_status: Option<&str>,
        last_status_at: Option<i64>,
    ) {
        let conn = self.conn.lock();
        let _ = conn.execute(
            "UPDATE fs_remote
                SET mirrored_updated_at = COALESCE(?2, mirrored_updated_at),
                    last_status         = COALESCE(?3, last_status),
                    last_status_at      = COALESCE(?4, last_status_at)
              WHERE ino = ?1",
            rusqlite::params![ino as i64, mirrored_updated_at, last_status, last_status_at,],
        );
    }

    /// Read the mirrored remote state for an inode.
    #[allow(dead_code)]
    pub(crate) fn get_mirrored_state(
        &self,
        ino: u64,
    ) -> Option<(Option<i64>, Option<String>, Option<i64>)> {
        let conn = self.conn.lock();
        conn.query_row(
            "SELECT mirrored_updated_at, last_status, last_status_at
               FROM fs_remote WHERE ino = ?1",
            [ino as i64],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .ok()
    }

    /// Find the inode mapped to a remote document ID, if any.
    pub(crate) fn ino_by_remote_id(&self, remote_id: &str) -> Option<u64> {
        let conn = self.conn.lock();
        conn.query_row(
            "SELECT ino FROM fs_remote WHERE remote_id = ?1",
            [remote_id],
            |row| row.get::<_, i64>(0),
        )
        .ok()
        .map(|n| n as u64)
    }

    /// Read a sync_meta value by key.
    pub(crate) fn sync_meta_get(&self, key: &str) -> Option<String> {
        let conn = self.conn.lock();
        conn.query_row("SELECT value FROM sync_meta WHERE key = ?1", [key], |row| {
            row.get(0)
        })
        .ok()
    }

    /// Write (or overwrite) a sync_meta value.
    pub(crate) fn sync_meta_set(&self, key: &str, value: &str) {
        let conn = self.conn.lock();
        let _ = conn.execute(
            "INSERT OR REPLACE INTO sync_meta (key, value) VALUES (?1, ?2)",
            rusqlite::params![key, value],
        );
    }

    /// Enqueue a push-queue op for the given filepath with latest-wins
    /// coalescing semantics:
    ///
    /// - No row exists → INSERT fresh.
    /// - Row exists, not yet inflight → REPLACE op/content/rename_to
    ///   (intermediate write is dropped on the floor).
    /// - Row exists AND inflight → write to the `pending_*` slot (if the
    ///   pending slot is also filled, the newest write wins there too).
    /// - Row holds an unsent rename → the rename is about the file that left
    ///   this path, so it is never replaced. Work for the file that took the
    ///   path over waits behind it.
    pub(crate) fn push_queue_upsert(
        &self,
        filepath: &str,
        op: PushOp,
        content_ino: Option<u64>,
        rename_to: Option<&str>,
        remote_id: Option<&str>,
        now_ms: i64,
    ) {
        // macOS Finder + Spotlight scribble metadata files next to every
        // real file (._*, .DS_Store, …). Local FS accepts them; we just
        // don't ship them to the server.
        if is_macos_noise_path(filepath) {
            return;
        }
        let conn = self.conn.lock();
        let op_str = op.as_str();
        let content_i64 = content_ino.map(|n| n as i64);

        let existing: Option<(Option<i64>, bool, i64)> = conn
            .query_row(
                "SELECT inflight_started_at, poisoned, updated_at FROM push_queue WHERE filepath = ?1",
                [filepath],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .ok();
        let inflight_started = existing.and_then(|(inflight, _, _)| inflight);
        let (rename_queued, rename_pending) = unsent_renames(&conn, filepath);

        let is_upload = matches!(op, PushOp::Create | PushOp::Update | PushOp::UploadBinary);
        if let (true, Some((_, true, rejected_at)), Some(ino)) = (is_upload, existing, content_i64)
        {
            let written_since: bool = conn
                .query_row(
                    "SELECT COALESCE(dirty_since, 0) > ?2 FROM fs_inode WHERE ino = ?1",
                    rusqlite::params![ino, rejected_at],
                    |r| r.get(0),
                )
                .unwrap_or(false);
            if !written_since {
                return;
            }
        }

        if rename_pending {
            // An upload is inflight and its file was renamed since: both slots are taken.
            let next = if is_upload { content_i64 } else { None };
            let _ = conn.execute(
                "UPDATE push_queue SET next_content_ino = ?2, updated_at = ?3 WHERE filepath = ?1",
                rusqlite::params![filepath, next, now_ms],
            );
            drop(conn);
            // The waiting file moved on before it was ever sent; upload it where it is now.
            if let (PushOp::Rename, Some(ino), Some(to)) = (op, content_ino, rename_to) {
                self.push_queue_upsert(to, PushOp::Create, Some(ino), None, remote_id, now_ms);
            }
            return;
        }

        if rename_queued && matches!(op, PushOp::Delete) && remote_id.is_none() {
            let _ = conn.execute(
                "UPDATE push_queue
                    SET pending_op = NULL, pending_content_ino = NULL, pending_rename_to = NULL
                  WHERE filepath = ?1",
                [filepath],
            );
            return;
        }

        if inflight_started.is_some() || rename_queued {
            // Inflight; park write in the pending slot. Latest always wins.
            let _ = conn.execute(
                "UPDATE push_queue
                    SET pending_op           = ?2,
                        pending_content_ino  = ?3,
                        pending_rename_to    = ?4,
                        next_content_ino     = NULL,
                        updated_at           = ?5
                  WHERE filepath = ?1",
                rusqlite::params![filepath, op_str, content_i64, rename_to, now_ms],
            );
        } else {
            // Not inflight; coalesce into main slot. ON CONFLICT replaces.
            // remote_id is set only if incoming value is non-NULL (otherwise
            // keep whatever was there — a prior create's remote_id mustn't be
            // clobbered by a subsequent update that didn't pass one).
            let _ = conn.execute(
                "INSERT INTO push_queue
                    (filepath, op, content_ino, rename_to, remote_id, attempt, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, 0, ?6)
                 ON CONFLICT(filepath) DO UPDATE SET
                    op         = excluded.op,
                    content_ino= excluded.content_ino,
                    rename_to  = excluded.rename_to,
                    remote_id  = CASE WHEN push_queue.op = 'rename' THEN excluded.remote_id
                                 ELSE COALESCE(excluded.remote_id, push_queue.remote_id) END,
                    attempt    = 0,
                    last_error = NULL,
                    poisoned   = 0,
                    last_status = NULL,
                    pending_op = NULL,
                    pending_content_ino = NULL,
                    pending_rename_to = NULL,
                    updated_at = excluded.updated_at",
                rusqlite::params![filepath, op_str, content_i64, rename_to, remote_id, now_ms],
            );
            if let (true, Some(ino)) = (is_upload, content_i64) {
                let inherited: Option<String> = conn
                    .query_row(
                        "SELECT remote_id FROM push_queue WHERE filepath = ?1",
                        [filepath],
                        |r| r.get(0),
                    )
                    .ok()
                    .flatten();
                if let Some(id) = inherited {
                    take_over_document(&conn, ino, &id);
                }
            }
        }
        drop(conn);
        self.push_notify.notify_one();
    }

    /// Move a not-yet-inflight `create`/`upload_binary` row from `old_fp`
    /// to `new_fp`, optionally stamping an existing `remote_id` onto it so
    /// the worker PATCHes instead of POSTs. Returns `true` if moved.
    pub(crate) fn push_queue_retarget_pending_create(
        &self,
        old_fp: &str,
        new_fp: &str,
        rebind_remote_id: Option<&str>,
        now_ms: i64,
    ) -> bool {
        let conn = self.conn.lock();

        let eligible: bool = conn
            .query_row(
                "SELECT COUNT(*) FROM push_queue
                  WHERE filepath = ?1
                    AND op IN ('create','upload_binary')
                    AND inflight_started_at IS NULL
                    AND remote_id IS NULL",
                [old_fp],
                |r| r.get::<_, i64>(0).map(|n| n > 0),
            )
            .unwrap_or(false);
        if !eligible {
            return false;
        }

        if unsent_renames(&conn, new_fp) != (false, false) || has_unfinished_work(&conn, new_fp) {
            let ino: Option<i64> = conn
                .query_row(
                    "SELECT content_ino FROM push_queue WHERE filepath = ?1",
                    [old_fp],
                    |r| r.get(0),
                )
                .ok()
                .flatten();
            let _ = conn.execute("DELETE FROM push_queue WHERE filepath = ?1", [old_fp]);
            drop(conn);
            let ino = ino.map(|n| n as u64);
            self.push_queue_upsert(new_fp, PushOp::Create, ino, None, rebind_remote_id, now_ms);
            return true;
        }

        let _ = conn.execute("DELETE FROM push_queue WHERE filepath = ?1", [new_fp]);

        let updated = conn.execute(
            "UPDATE push_queue
                SET filepath   = ?1,
                    remote_id  = COALESCE(?2, remote_id),
                    attempt    = 0,
                    last_error = NULL,
                    poisoned   = 0,
                    last_status = NULL,
                    updated_at = ?3
              WHERE filepath = ?4
                AND op IN ('create','upload_binary')
                AND inflight_started_at IS NULL",
            rusqlite::params![new_fp, rebind_remote_id, now_ms, old_fp],
        );

        if matches!(updated, Ok(1)) {
            self.push_notify.notify_one();
            true
        } else {
            false
        }
    }

    /// Atomically claim the next queued job whose backoff has elapsed.
    /// Returns None if empty or everything is inflight / backing off.
    pub(crate) fn push_queue_claim_next(&self, now_ms: i64) -> Option<PushJob> {
        let conn = self.conn.lock();
        let row: (
            String,
            String,
            Option<i64>,
            Option<String>,
            Option<String>,
            i64,
        ) = conn
            .query_row(
                "SELECT filepath, op, content_ino, rename_to, remote_id, attempt
                   FROM push_queue
                  WHERE inflight_started_at IS NULL
                    AND poisoned = 0
                    AND updated_at <= ?1
                  ORDER BY updated_at ASC
                  LIMIT 1",
                [now_ms],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                    ))
                },
            )
            .ok()?;

        let (filepath, op_str, content_ino, rename_to, remote_id, attempt) = row;
        let op = PushOp::parse(&op_str)?;

        let updated = conn.execute(
            "UPDATE push_queue
                SET inflight_started_at = ?2
              WHERE filepath = ?1 AND inflight_started_at IS NULL",
            rusqlite::params![filepath, now_ms],
        );
        if matches!(updated, Ok(0) | Err(_)) {
            return None;
        }

        Some(PushJob {
            filepath,
            op,
            content_ino: content_ino.map(|n| n as u64),
            rename_to,
            remote_id,
            attempt,
        })
    }

    /// After a CREATE succeeds, stamp the returned remote_id onto the row.
    pub(crate) fn push_queue_set_remote_id(&self, filepath: &str, remote_id: &str) {
        let conn = self.conn.lock();
        let _ = conn.execute(
            "UPDATE push_queue SET remote_id = ?2 WHERE filepath = ?1",
            rusqlite::params![filepath, remote_id],
        );
    }

    /// Success: promote pending to main if any, else delete row.
    pub(crate) fn push_queue_finalize_success(&self, filepath: &str, now_ms: i64) {
        let conn = self.conn.lock();
        let deleted_while_renaming = conn.execute(
            "UPDATE push_queue
                SET rename_to = NULL, inflight_started_at = NULL, attempt = 0, updated_at = ?2
              WHERE filepath = ?1 AND op = 'delete'
                AND rename_to IS NOT NULL AND remote_id IS NOT NULL",
            rusqlite::params![filepath, now_ms],
        );
        if matches!(deleted_while_renaming, Ok(1)) {
            return;
        }

        let pending: Option<(String, Option<i64>, Option<String>)> = conn
            .query_row(
                "SELECT pending_op, pending_content_ino, pending_rename_to
                   FROM push_queue WHERE filepath = ?1",
                [filepath],
                |r| Ok((r.get::<_, Option<String>>(0)?, r.get(1)?, r.get(2)?)),
            )
            .ok()
            .and_then(|(op, c, r)| op.map(|o| (o, c, r)));

        if let Some((op, content_ino, rename_to)) = pending {
            // rename_to in pending indicates a rename op; if main slot's remote_id
            // is set (create completed), carry it forward. After a rename that ID went
            // with the renamed file, so the file now at this path uses its own.
            let _ = conn.execute(
                "UPDATE push_queue
                    SET remote_id           = CASE WHEN op IN ('rename', 'delete')
                                              THEN (SELECT remote_id FROM fs_remote WHERE ino = ?3)
                                              WHEN ?2 = 'rename'
                                              THEN COALESCE((SELECT remote_id FROM fs_remote
                                                              WHERE ino = ?3), remote_id)
                                              ELSE remote_id END,
                        op                  = ?2,
                        content_ino         = ?3,
                        rename_to           = ?4,
                        pending_op          = CASE WHEN next_content_ino IS NULL
                                              THEN NULL ELSE 'create' END,
                        pending_content_ino = next_content_ino,
                        pending_rename_to   = NULL,
                        next_content_ino    = NULL,
                        inflight_started_at = NULL,
                        attempt             = 0,
                        last_error          = NULL,
                        updated_at          = ?5
                  WHERE filepath = ?1",
                rusqlite::params![filepath, op, content_ino, rename_to, now_ms],
            );
        } else {
            let _ = conn.execute("DELETE FROM push_queue WHERE filepath = ?1", [filepath]);
        }
    }

    /// Failure: clear inflight marker, bump attempt, delay updated_at by backoff.
    pub(crate) fn push_queue_finalize_failure(
        &self,
        filepath: &str,
        error: &str,
        now_ms: i64,
        backoff_ms: i64,
    ) {
        let conn = self.conn.lock();
        let _ = conn.execute(
            "UPDATE push_queue
                SET inflight_started_at = NULL,
                    attempt             = attempt + 1,
                    last_error          = ?2,
                    updated_at          = ?3
              WHERE filepath = ?1",
            rusqlite::params![filepath, error, now_ms + backoff_ms],
        );
    }

    /// Drop a row entirely — for when a CREATE op is superseded by a DELETE
    /// and the worker decides the row can vanish without ever being sent.
    #[allow(dead_code)] // used by worker heuristics in future
    pub(crate) fn push_queue_drop(&self, filepath: &str) {
        let conn = self.conn.lock();
        let _ = conn.execute("DELETE FROM push_queue WHERE filepath = ?1", [filepath]);
    }

    pub(crate) fn push_queue_poison(
        &self,
        filepath: &str,
        http_status: u16,
        reason: &str,
        now_ms: i64,
    ) {
        let conn = self.conn.lock();
        let _ = conn.execute(
            "UPDATE push_queue
                SET poisoned            = 1,
                    inflight_started_at = NULL,
                    last_error          = ?2,
                    last_status         = ?3,
                    updated_at          = ?4
              WHERE filepath = ?1",
            rusqlite::params![filepath, reason, http_status as i64, now_ms],
        );
    }

    /// Hand the row to the work waiting behind the rename, or poison it if there is none.
    pub(crate) fn push_queue_reject_rename(
        &self,
        filepath: &str,
        http_status: u16,
        reason: &str,
        now_ms: i64,
    ) {
        let waiting = {
            let conn = self.conn.lock();
            conn.query_row(
                "SELECT pending_op IS NOT NULL OR op = 'delete' FROM push_queue WHERE filepath = ?1",
                [filepath],
                |r| r.get(0),
            )
            .unwrap_or(false)
        };
        if waiting {
            self.push_queue_finalize_success(filepath, now_ms);
        } else {
            self.push_queue_poison(filepath, http_status, reason, now_ms);
        }
    }

    #[allow(dead_code)]
    pub(crate) fn set_derived(&self, ino: u64, derived: bool) {
        let conn = self.conn.lock();
        let _ = conn.execute(
            "UPDATE fs_inode SET derived = ?2 WHERE ino = ?1",
            rusqlite::params![ino as i64, derived as i64],
        );
    }

    #[allow(dead_code)]
    pub(crate) fn is_derived(&self, ino: u64) -> bool {
        let conn = self.conn.lock();
        conn.query_row(
            "SELECT derived FROM fs_inode WHERE ino = ?1",
            [ino as i64],
            |r| r.get::<_, i64>(0),
        )
        .map(|v| v != 0)
        .unwrap_or(false)
    }

    /// On 404 from the server: clear the pushed remote_id from both
    /// `push_queue` and `fs_remote` so the next retry creates a fresh doc.
    pub(crate) fn clear_remote_id_after_404(&self, filepath: &str, remote_id: &str) {
        let conn = self.conn.lock();
        let _ = conn.execute(
            "UPDATE push_queue SET remote_id = NULL WHERE filepath = ?1",
            [filepath],
        );
        let _ = conn.execute("DELETE FROM fs_remote WHERE remote_id = ?1", [remote_id]);
    }

    /// Read all chunks for an inode concatenated into a single byte vec.
    /// Used by the push worker when sending file content.
    pub(crate) fn read_all_content(&self, ino: u64) -> Vec<u8> {
        let conn = self.conn.lock();
        let size: i64 = match conn.query_row(
            "SELECT size FROM fs_inode WHERE ino = ?1",
            [ino as i64],
            |r| r.get(0),
        ) {
            Ok(s) => s,
            Err(_) => return Vec::new(),
        };
        if size <= 0 {
            return Vec::new();
        }
        let mut stmt = match conn
            .prepare("SELECT data FROM fs_data WHERE ino = ?1 ORDER BY chunk_index ASC")
        {
            Ok(s) => s,
            Err(_) => return Vec::new(),
        };
        let mut out: Vec<u8> = Vec::with_capacity(size as usize);
        if let Ok(rows) = stmt.query_map([ino as i64], |r| r.get::<_, Vec<u8>>(0)) {
            for row in rows.flatten() {
                out.extend_from_slice(&row);
            }
        }
        out.truncate(size as usize);
        out
    }

    /// Inodes whose server-side processing has not reached `done` or `failed`.
    /// Drives the status poller (loop E) and stuck detection.
    pub(crate) fn inodes_awaiting_done(&self) -> Vec<AwaitingDone> {
        let conn = self.conn.lock();
        let mut stmt = match conn.prepare(
            "SELECT ino, remote_id, last_status, last_status_at
               FROM fs_remote
              WHERE remote_id IS NOT NULL
                AND (last_status IS NULL OR last_status NOT IN ('done', 'failed'))",
        ) {
            Ok(s) => s,
            Err(_) => return Vec::new(),
        };
        let iter = stmt.query_map([], |r| {
            Ok(AwaitingDone {
                ino: r.get::<_, i64>(0)? as u64,
                remote_id: r.get(1)?,
                last_status: r.get(2)?,
                last_status_at: r.get(3)?,
            })
        });
        match iter {
            Ok(rows) => rows.filter_map(|r| r.ok()).collect(),
            Err(_) => Vec::new(),
        }
    }

    pub(crate) fn remote_count(&self) -> usize {
        let conn = self.conn.lock();
        conn.query_row("SELECT COUNT(*) FROM fs_remote", [], |r| r.get::<_, i64>(0))
            .unwrap_or(0)
            .max(0) as usize
    }

    /// Rows currently inflight — drives the inflight status poller.
    #[allow(dead_code)] // kept for future deep diagnostics
    pub(crate) fn push_queue_inflight(&self) -> Vec<InflightRow> {
        let conn = self.conn.lock();
        let mut stmt = match conn.prepare(
            "SELECT filepath, remote_id, inflight_started_at, attempt
               FROM push_queue
              WHERE inflight_started_at IS NOT NULL",
        ) {
            Ok(s) => s,
            Err(_) => return Vec::new(),
        };
        let iter = stmt.query_map([], |r| {
            Ok(InflightRow {
                filepath: r.get(0)?,
                remote_id: r.get::<_, Option<String>>(1)?,
                started_at: r.get::<_, i64>(2)?,
                attempt: r.get::<_, i64>(3)?,
            })
        });
        match iter {
            Ok(rows) => rows.filter_map(|r| r.ok()).collect(),
            Err(_) => Vec::new(),
        }
    }

    /// Rows with any pending work (main or pending slot). For unmount drain.
    pub(crate) fn push_queue_len(&self) -> usize {
        let conn = self.conn.lock();
        conn.query_row("SELECT COUNT(*) FROM push_queue", [], |r| {
            r.get::<_, i64>(0)
        })
        .map(|n| n as usize)
        .unwrap_or(0)
    }
}

/// Whether the row for `filepath` holds a rename in its main and pending slots.
fn unsent_renames(conn: &Connection, filepath: &str) -> (bool, bool) {
    conn.query_row(
        "SELECT op = 'rename' AND poisoned = 0, COALESCE(pending_op, '') = 'rename'
           FROM push_queue WHERE filepath = ?1",
        [filepath],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .unwrap_or((false, false))
}

/// Maps a document to the file now uploading into it, if its previous file is gone.
fn take_over_document(conn: &Connection, ino: i64, remote_id: &str) {
    let _ = conn.execute(
        "DELETE FROM fs_remote WHERE remote_id = ?1 AND ino NOT IN (SELECT ino FROM fs_inode)",
        [remote_id],
    );
    let _ = conn.execute(
        "INSERT OR IGNORE INTO fs_remote (ino, remote_id)
         SELECT ?1, ?2 WHERE NOT EXISTS (SELECT 1 FROM fs_remote WHERE remote_id = ?2)
                         AND EXISTS (SELECT 1 FROM fs_inode WHERE ino = ?1)",
        rusqlite::params![ino, remote_id],
    );
}

/// Replacing such a row would lose a delete, or let the job in progress remove the new upload.
fn has_unfinished_work(conn: &Connection, filepath: &str) -> bool {
    conn.query_row(
        "SELECT inflight_started_at IS NOT NULL
             OR (op = 'delete' AND remote_id IS NOT NULL AND poisoned = 0)
           FROM push_queue WHERE filepath = ?1",
        [filepath],
        |r| r.get(0),
    )
    .unwrap_or(false)
}

fn create_attempt_key(ino: u64) -> String {
    format!("create_attempt:{ino}")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PushOp {
    Create,
    Update,
    Delete,
    Rename,
    UploadBinary,
}

impl PushOp {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            PushOp::Create => "create",
            PushOp::Update => "update",
            PushOp::Delete => "delete",
            PushOp::Rename => "rename",
            PushOp::UploadBinary => "upload_binary",
        }
    }

    pub(crate) fn parse(s: &str) -> Option<Self> {
        match s {
            "create" => Some(PushOp::Create),
            "update" => Some(PushOp::Update),
            "delete" => Some(PushOp::Delete),
            "rename" => Some(PushOp::Rename),
            "upload_binary" => Some(PushOp::UploadBinary),
            _ => None,
        }
    }
}

#[derive(Debug)]
pub(crate) struct PushJob {
    pub filepath: String,
    pub op: PushOp,
    pub content_ino: Option<u64>,
    pub rename_to: Option<String>,
    pub remote_id: Option<String>,
    pub attempt: i64,
}

#[derive(Debug)]
#[allow(dead_code)] // fields read by deep diagnostics
pub(crate) struct InflightRow {
    pub filepath: String,
    pub remote_id: Option<String>,
    pub started_at: i64,
    pub attempt: i64,
}

#[derive(Debug)]
pub(crate) struct AwaitingDone {
    pub ino: u64,
    pub remote_id: String,
    pub last_status: Option<String>,
    pub last_status_at: Option<i64>,
}

impl Db {
    /// Read a `FileAttr` from an fs_inode row.
    #[allow(dead_code)] // used by SupermemoryFs in M5b
    pub(crate) fn row_to_attr(row: &rusqlite::Row) -> rusqlite::Result<FileAttr> {
        let ino: i64 = row.get("ino")?;
        let mode: i64 = row.get("mode")?;
        let nlink: i64 = row.get("nlink")?;
        let uid: i64 = row.get("uid")?;
        let gid: i64 = row.get("gid")?;
        let size: i64 = row.get("size")?;
        let atime_sec: i64 = row.get("atime")?;
        let mtime_sec: i64 = row.get("mtime")?;
        let ctime_sec: i64 = row.get("ctime")?;
        let rdev: i64 = row.get("rdev")?;
        let atime_nsec: i64 = row.get("atime_nsec")?;
        let mtime_nsec: i64 = row.get("mtime_nsec")?;
        let ctime_nsec: i64 = row.get("ctime_nsec")?;

        Ok(FileAttr {
            ino: ino as u64,
            mode: mode as u32,
            nlink: nlink as u32,
            uid: uid as u32,
            gid: gid as u32,
            size: size as u64,
            blocks: (size as u64).div_ceil(512),
            atime: Timestamp {
                sec: atime_sec,
                nsec: atime_nsec as u32,
            },
            mtime: Timestamp {
                sec: mtime_sec,
                nsec: mtime_nsec as u32,
            },
            ctime: Timestamp {
                sec: ctime_sec,
                nsec: ctime_nsec as u32,
            },
            rdev: rdev as u32,
            blksize: PREFERRED_BLOCK_SIZE,
        })
    }
}

impl std::fmt::Debug for Db {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Db")
            .field("chunk_size", &self.chunk_size)
            .finish_non_exhaustive()
    }
}

pub fn is_macos_noise_path(filepath: &str) -> bool {
    let trimmed = filepath.trim_start_matches('/');
    if trimmed.is_empty() {
        return false;
    }
    let first = trimmed.split('/').next().unwrap_or("");
    let basename = trimmed.rsplit('/').next().unwrap_or("");

    if first.starts_with(".Spotlight-V100")
        || first.starts_with(".Trashes")
        || first.starts_with(".fseventsd")
        || first.starts_with(".TemporaryItems")
    {
        return true;
    }
    if basename.starts_with("._") {
        return true;
    }
    matches!(
        basename,
        ".DS_Store"
            | ".localized"
            | ".apdisk"
            | ".VolumeIcon.icns"
            | ".metadata_never_index"
            | ".metadata_never_index_unless_rootfs"
            | ".com.apple.timemachine.donotpresent"
            | "Icon\r"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_in_memory_creates_root() {
        let db = Db::open_in_memory().unwrap();
        let conn = db.conn.lock();
        let ino: i64 = conn
            .query_row("SELECT ino FROM fs_inode WHERE ino = 1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(ino, 1);
    }

    #[test]
    fn open_in_memory_creates_config() {
        let db = Db::open_in_memory().unwrap();
        let conn = db.conn.lock();
        let chunk: String = conn
            .query_row(
                "SELECT value FROM fs_config WHERE key = 'chunk_size'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(chunk, "4096");
    }

    #[test]
    fn get_remote_id_returns_none_for_missing() {
        let db = Db::open_in_memory().unwrap();
        assert_eq!(db.get_remote_id(42), None);
    }

    #[test]
    fn set_then_get_remote_id_round_trips() {
        let db = Db::open_in_memory().unwrap();
        db.set_remote_id(42, "doc-abc-123");
        assert_eq!(db.get_remote_id(42), Some("doc-abc-123".to_string()));
    }

    #[test]
    fn delete_remote_id_clears_mapping() {
        let db = Db::open_in_memory().unwrap();
        db.set_remote_id(42, "doc-abc-123");
        db.delete_remote_id(42);
        assert_eq!(db.get_remote_id(42), None);
    }

    #[test]
    fn set_remote_id_overwrites_existing() {
        let db = Db::open_in_memory().unwrap();
        db.set_remote_id(42, "old-id");
        db.set_remote_id(42, "new-id");
        assert_eq!(db.get_remote_id(42), Some("new-id".to_string()));
    }

    #[test]
    fn root_inode_is_directory_with_nlink_2() {
        let db = Db::open_in_memory().unwrap();
        let conn = db.conn.lock();
        let (mode, nlink): (i64, i64) = conn
            .query_row("SELECT mode, nlink FROM fs_inode WHERE ino = 1", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert_eq!(mode as u32, DEFAULT_DIR_MODE);
        assert_eq!(nlink, 2);
    }

    #[test]
    fn is_macos_noise_path_matches_known_patterns() {
        assert!(is_macos_noise_path("/foo/._bar.png"));
        assert!(is_macos_noise_path("/._at-root.png"));
        assert!(is_macos_noise_path("/path/.DS_Store"));
        assert!(is_macos_noise_path("/.DS_Store"));
        assert!(is_macos_noise_path("/.Spotlight-V100/Store-V2/foo"));
        assert!(is_macos_noise_path("/.Trashes/501/stuff"));
        assert!(is_macos_noise_path("/.fseventsd/fseventsd-uuid"));
        assert!(is_macos_noise_path("/.TemporaryItems/folder"));
        assert!(is_macos_noise_path("/dir/.localized"));
        assert!(is_macos_noise_path("/dir/Icon\r"));
        assert!(!is_macos_noise_path("/notes/foo.md"));
        assert!(!is_macos_noise_path("/cat.png"));
        assert!(!is_macos_noise_path("/sub/normal.txt"));
    }

    #[test]
    fn push_queue_skips_apple_double() {
        let db = Db::open_in_memory().unwrap();
        db.push_queue_upsert("/foo/._bar.png", PushOp::Create, None, None, None, 1);
        assert!(
            db.push_queue_claim_next(10).is_none(),
            "AppleDouble sidecar must not be enqueued"
        );
    }

    #[test]
    fn push_queue_skips_ds_store() {
        let db = Db::open_in_memory().unwrap();
        db.push_queue_upsert("/path/.DS_Store", PushOp::Create, None, None, None, 1);
        assert!(db.push_queue_claim_next(10).is_none());
    }

    #[test]
    fn push_queue_skips_spotlight() {
        let db = Db::open_in_memory().unwrap();
        db.push_queue_upsert(
            "/.Spotlight-V100/Store-V2",
            PushOp::Create,
            None,
            None,
            None,
            1,
        );
        assert!(db.push_queue_claim_next(10).is_none());
    }

    #[test]
    fn push_queue_accepts_normal_paths() {
        let db = Db::open_in_memory().unwrap();
        db.push_queue_upsert("/notes/foo.md", PushOp::Create, None, None, None, 1);
        assert!(
            db.push_queue_claim_next(10).is_some(),
            "normal path must enqueue"
        );
    }

    #[test]
    fn push_queue_claim_respects_debounce() {
        let db = Db::open_in_memory().unwrap();
        // Caller stamps updated_at = T + 500 to simulate a flush-debounce.
        db.push_queue_upsert("/bar.md", PushOp::Create, None, None, None, 500);
        assert!(db.push_queue_claim_next(0).is_none(), "before debounce");
        assert!(
            db.push_queue_claim_next(499).is_none(),
            "still before debounce"
        );
        assert!(
            db.push_queue_claim_next(500).is_some(),
            "exactly at debounce boundary must claim"
        );
    }

    #[test]
    fn push_queue_upsert_resets_debounce_window() {
        let db = Db::open_in_memory().unwrap();
        // Simulate two flushes ~100 ms apart; second resets the wake time.
        db.push_queue_upsert("/bar.md", PushOp::Create, None, None, None, 600);
        db.push_queue_upsert("/bar.md", PushOp::Create, None, None, None, 700);
        assert!(
            db.push_queue_claim_next(600).is_none(),
            "second flush pushed window forward"
        );
        assert!(
            db.push_queue_claim_next(700).is_some(),
            "expires at later time"
        );
    }
}
