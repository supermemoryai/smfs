//! Push side of the sync engine.
//!
//! Two loops:
//!
//! - **Loop D — push worker.** Claims one queued job at a time from
//!   `push_queue`, sends the corresponding HTTP request, and either clears
//!   the row (success, possibly promoting a pending write) or bumps the
//!   attempt count with exponential backoff. Wakes on a `tokio::sync::Notify`
//!   signalled by every `push_queue_upsert`, or on a 200ms fallback poll.
//!
//! - **Loop E — inflight status poller.** For every doc we've POSTed whose
//!   `fs_remote.last_status` hasn't reached `done` yet, periodically
//!   `GET /ns/{namespace}/document/{id}` on an age-bucketed cadence. Updates
//!   `mirrored_updated_at` when status flips to `done` so the pull
//!   reconciler's watermark stays honest. Logs INFO/WARN/STOP tiers for
//!   stuck-processing detection.
//!
//! Together with the dirty_since flag set at write-time, these loops give
//! the mount a durable, coalescing, crash-safe write path: any rapid save
//! burst collapses to at-most-2 server requests per filepath (one inflight
//! plus one pending), retries survive `wrangler dev` restarts, and an
//! unmount drains the queue before releasing the mount.

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::sync::watch;

use crate::api::{ApiError, Document, UpdateDocumentReq};
use crate::cache::db::PushOp;
use crate::cache::SupermemoryFs;

/// Exponential backoff in milliseconds for the Nth failed attempt
/// (attempt=0 → first retry, already-failed once).
fn backoff_ms(attempt: i64) -> i64 {
    match attempt {
        0 => 500,
        1 => 1_000,
        2 => 2_000,
        3 => 5_000,
        4 => 15_000,
        5 => 30_000,
        _ => 60_000,
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Block until the remote doc reaches `status=done`, fails, or the deadline passes.
///
/// The Supermemory server accepts POST and PATCH synchronously but processes
/// them asynchronously (extracting → chunking → embedding → indexing → done).
/// Issuing a second PATCH *while* the doc is still processing silently drops
/// the new content, so before we send a follow-up write on the same doc we
/// must wait for the previous one to finish.
async fn wait_until_done(
    api: &crate::api::ApiClient,
    remote_id: &str,
    max_wait: Duration,
) -> Option<Document> {
    let deadline = tokio::time::Instant::now() + max_wait;
    let mut last = None;
    loop {
        match api.get_document(remote_id).await {
            Ok(doc) => {
                let settled = doc.status == "done" || doc.status == "failed";
                last = Some(doc);
                if settled {
                    return last;
                }
            }
            Err(ApiError::NotFound) => return None,
            Err(_) => {}
        }
        if tokio::time::Instant::now() >= deadline {
            return last;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

/// Upload accepted, processing outcome unknown; the poller follows up.
const STATUS_UNCONFIRMED: &str = "unknown";

/// Wait for processing, record how it ended, release the queue row.
async fn settle_upload(
    fs: &Arc<SupermemoryFs>,
    api: &crate::api::ApiClient,
    ino: u64,
    filepath: &str,
    remote_id: &str,
    dirty_at_read: Option<i64>,
) {
    let db = fs.db();
    let settled = wait_until_done(api, remote_id, WAIT_DONE_MAX).await;
    match settled.as_ref() {
        Some(doc) if doc.status == "failed" => {
            tracing::warn!(
                filepath,
                remote_id,
                "push: server failed to process the upload"
            );
            db.set_mirrored_state(ino, None, Some("failed"), Some(now_ms()));
            fs.write_processing_error(ino, doc);
        }
        other => {
            let status = other.map_or(STATUS_UNCONFIRMED, |doc| doc.status.as_str());
            db.set_mirrored_state(ino, None, Some(status), Some(now_ms()));
            fs.remove_error_sibling(filepath);
        }
    }
    db.clear_dirty_if_unchanged(ino, dirty_at_read);
    db.push_queue_finalize_success(filepath, now_ms());
    db.push_notify().notify_one();
}

/// Max number of pushes we allow in flight concurrently per mount.
/// Bounds HTTP connection count and server load while still letting
/// independent files process in parallel.
const PUSH_CONCURRENCY: usize = 8;

/// Run loop D: the push worker. Claims queued jobs and spawns a
/// bounded fan-out of `process_job` tasks so unrelated filepaths
/// push concurrently. Same-file safety is guaranteed by the
/// `inflight_started_at` atomic update inside `push_queue_claim_next`.
pub async fn run_push_worker(fs: Arc<SupermemoryFs>, mut shutdown: watch::Receiver<bool>) {
    if fs.api().is_none() {
        return; // offline mount: nothing to push
    }
    let notify = fs.db().push_notify();
    let sem = Arc::new(tokio::sync::Semaphore::new(PUSH_CONCURRENCY));
    let mut set = tokio::task::JoinSet::new();

    'outer: loop {
        tokio::select! {
            _ = shutdown.changed() => {
                if *shutdown.borrow() { break 'outer; }
            }
            _ = notify.notified() => {}
            _ = tokio::time::sleep(Duration::from_millis(200)) => {}
        }

        // Reap any finished spawns so the JoinSet doesn't grow
        // unboundedly under a steady workload. Non-blocking.
        while let Ok(Some(_)) =
            tokio::time::timeout(Duration::from_millis(0), set.join_next()).await
        {}

        // Claim while permits + jobs are available. Break out when
        // either runs dry and wait for the next wake.
        loop {
            if *shutdown.borrow() {
                break 'outer;
            }
            let permit = match sem.clone().try_acquire_owned() {
                Ok(p) => p,
                Err(_) => break, // all permits held; rely on next wake
            };
            let Some(job) = fs.db().push_queue_claim_next(now_ms()) else {
                drop(permit);
                break; // no more eligible rows
            };
            let fs_clone = fs.clone();
            set.spawn(async move {
                let _permit = permit;
                process_job(&fs_clone, job).await;
            });
        }
    }

    // Graceful drain on shutdown: wait for any remaining spawned tasks.
    // daemon_runtime's drain_timeout already bounds overall unmount.
    while set.join_next().await.is_some() {}
}

/// Max time we'll block waiting for a remote doc's async pipeline to
/// reach `done` before we give up and move on. 30s is generous for
/// localhost (typical 2-4s) and still bounded enough for production.
const WAIT_DONE_MAX: Duration = Duration::from_secs(30);

/// The edit counts as made now: our own rename can move the server's timestamp past it, and a pull would undo it.
fn poison_with_sibling(fs: &Arc<SupermemoryFs>, filepath: &str, ino: u64, status: u16, body: &str) {
    let now = now_ms();
    if !fs.db().push_queue_reject(filepath, status, body, now) {
        fs.db().push_notify().notify_one();
        return;
    }
    if fs
        .db()
        .get_dirty_since(ino)
        .is_some_and(|since| since < now)
    {
        fs.db().set_dirty_since(ino, Some(now));
    }
    let reason = format!(
        "smfs: server rejected this file (HTTP {}).\n\nreason: {}\n\nTo retry, delete this error file and re-copy the source.\n",
        status, body
    );
    let sibling = format!("{}.smfs-error.txt", filepath);
    if let Err(e) = fs.create_derived_sibling(&sibling, &reason) {
        tracing::warn!(filepath, sibling, error = %e, "push: failed to write error sibling");
    } else {
        tracing::warn!(filepath, status, "push: poisoned; error sibling written");
    }
}

const RENAME_AGAIN_MAX: i64 = 3;

/// A save can replace the file while its rename is going out; the document goes to the new one.
fn renamed_file(
    db: &crate::cache::db::Db,
    job: &crate::cache::db::PushJob,
    remote_id: &str,
) -> Option<u64> {
    job.content_ino
        .filter(|ino| db.file_exists(*ino))
        .or_else(|| db.ino_by_remote_id(remote_id))
}

async fn rename_document(
    api: &crate::api::ApiClient,
    remote_id: &str,
    filepath: &str,
) -> Result<(), ApiError> {
    let req = UpdateDocumentReq {
        filepath: Some(filepath.to_string()),
        content: None,
        metadata: None,
    };
    api.update_document(remote_id, &req).await
}

/// Tell the user the server refused the new name, and let the file now at the old path go ahead.
fn reject_rename(fs: &Arc<SupermemoryFs>, old_fp: &str, new_fp: &str, status: u16, body: &str) {
    fs.db().push_queue_reject(old_fp, status, body, now_ms());
    fs.db().push_notify().notify_one();
    let reason = format!(
        "smfs: server rejected this file name (HTTP {status}).\n\nreason: {body}\n\nThe server still has this file as {old_fp}. Rename it to a name the server accepts, for example one with an extension. Until then a new {old_fp} can't sync.\n"
    );
    let sibling = format!("{new_fp}.smfs-error.txt");
    if let Err(e) = fs.create_derived_sibling(&sibling, &reason) {
        tracing::warn!(old = %old_fp, sibling, error = %e, "push: failed to write error sibling");
    } else {
        tracing::warn!(old = %old_fp, new = %new_fp, status, "push: rename rejected; error sibling written");
    }
}

async fn process_job(fs: &Arc<SupermemoryFs>, mut job: crate::cache::db::PushJob) {
    let api = fs.api().expect("push worker requires api");
    let db = fs.db();

    match job.op {
        PushOp::Create | PushOp::Update => {
            let Some(ino) = job.content_ino else {
                tracing::warn!(filepath = %job.filepath, "push: create/update without content_ino; dropping row");
                db.push_queue_drop(&job.filepath);
                return;
            };
            if !db.file_exists(ino) {
                db.push_queue_skip_upload(&job, ino, now_ms());
                return;
            }
            if job
                .remote_id
                .as_deref()
                .is_some_and(|id| !db.claim_document(&job.filepath, ino, id))
            {
                job.remote_id = None;
            }
            fs.downloads().forget(ino);
            // Watermark before content: a write in between stays dirty and is pushed again.
            let dirty_at_read = db.get_dirty_since(ino);
            let content = db.read_all_content(ino);

            // Non-UTF-8 → route through multipart; JSON content column
            // rejects null bytes.
            if std::str::from_utf8(&content).is_err() {
                process_binary_upload(fs, api, db.clone(), &job, ino, &content, dirty_at_read)
                    .await;
                return;
            }
            let text = std::str::from_utf8(&content)
                .expect("validated above")
                .to_string();

            if let Some(remote_id) = job.remote_id.as_deref() {
                // Before a PATCH, ensure the doc has finished any prior
                // processing — PATCHing a doc mid-pipeline silently drops
                // the content update.
                wait_until_done(api, remote_id, WAIT_DONE_MAX).await;

                let req = UpdateDocumentReq {
                    filepath: Some(job.filepath.clone()),
                    content: Some(text),
                    metadata: None,
                };
                match api.update_document(remote_id, &req).await {
                    Ok(()) => {
                        tracing::debug!(filepath = %job.filepath, remote_id, "push: PATCH ok");
                        // Block until the PATCH's reprocessing settles, so
                        // the next coalesced write sees a `done` doc.
                        settle_upload(fs, api, ino, &job.filepath, remote_id, dirty_at_read).await;
                    }
                    Err(ApiError::NotFound) => {
                        tracing::warn!(filepath = %job.filepath, remote_id, "push: PATCH 404; clearing remote_id and retrying as POST");
                        db.clear_remote_id_after_404(&job.filepath, remote_id);
                        db.push_queue_finalize_failure(
                            &job.filepath,
                            "patch_404_retry_create",
                            now_ms(),
                            0,
                        );
                        db.push_notify().notify_one();
                    }
                    Err(ApiError::Rejected { status, body }) => {
                        poison_with_sibling(fs, &job.filepath, ino, status, &body);
                    }
                    Err(e) => {
                        let bo = backoff_ms(job.attempt);
                        tracing::warn!(filepath = %job.filepath, attempt = job.attempt, backoff_ms = bo, error = %e, "push: PATCH failed");
                        db.push_queue_finalize_failure(&job.filepath, &e.to_string(), now_ms(), bo);
                    }
                }
            } else {
                let create_id = match db.document_create_id(ino) {
                    Ok(id) => id,
                    Err(error) => {
                        db.push_queue_finalize_failure(
                            &job.filepath,
                            &error.to_string(),
                            now_ms(),
                            backoff_ms(job.attempt),
                        );
                        return;
                    }
                };
                // POSTing an ID the server already holds appends instead of failing, so
                // adopt the document when an earlier attempt may have landed.
                if db.create_attempted(ino) {
                    match api.get_document(&create_id).await {
                        Ok(existing) => {
                            tracing::info!(filepath = %job.filepath, remote_id = %existing.id, "push: earlier create landed; retrying as update");
                            db.set_remote_id(ino, &existing.id);
                            db.push_queue_set_remote_id(&job.filepath, &existing.id);
                            db.set_create_attempted(ino, false);
                            db.push_queue_finalize_failure(
                                &job.filepath,
                                "create_recovered_retry_update",
                                now_ms(),
                                0,
                            );
                            db.push_notify().notify_one();
                            return;
                        }
                        Err(ApiError::NotFound) => {}
                        Err(e) => {
                            let bo = backoff_ms(job.attempt);
                            tracing::warn!(filepath = %job.filepath, attempt = job.attempt, backoff_ms = bo, error = %e, "push: create recovery lookup failed");
                            db.push_queue_finalize_failure(
                                &job.filepath,
                                &e.to_string(),
                                now_ms(),
                                bo,
                            );
                            return;
                        }
                    }
                }
                db.set_create_attempted(ino, true);
                match api
                    .create_document_with_id(&text, &job.filepath, Some(&create_id))
                    .await
                {
                    Ok(resp) => {
                        tracing::debug!(filepath = %job.filepath, remote_id = %resp.id, "push: POST ok");
                        db.set_remote_id(ino, &resp.id);
                        db.push_queue_set_remote_id(&job.filepath, &resp.id);
                        db.set_create_attempted(ino, false);
                        // Wait for this POST's pipeline to reach `done` so
                        // a coalesced follow-up PATCH lands cleanly.
                        settle_upload(fs, api, ino, &job.filepath, &resp.id, dirty_at_read).await;
                    }
                    Err(ApiError::Rejected { status, body }) => {
                        db.set_create_attempted(ino, false);
                        poison_with_sibling(fs, &job.filepath, ino, status, &body);
                    }
                    Err(e) => {
                        let bo = backoff_ms(job.attempt);
                        tracing::warn!(filepath = %job.filepath, attempt = job.attempt, backoff_ms = bo, error = %e, "push: POST failed");
                        db.push_queue_finalize_failure(&job.filepath, &e.to_string(), now_ms(), bo);
                    }
                }
            }
        }

        PushOp::UploadBinary => {
            let Some(ino) = job.content_ino else {
                tracing::warn!(filepath = %job.filepath, "push: upload_binary without content_ino; dropping row");
                db.push_queue_drop(&job.filepath);
                return;
            };
            if !db.file_exists(ino) {
                db.push_queue_skip_upload(&job, ino, now_ms());
                return;
            }
            if job
                .remote_id
                .as_deref()
                .is_some_and(|id| !db.claim_document(&job.filepath, ino, id))
            {
                job.remote_id = None;
            }
            fs.downloads().forget(ino);
            let dirty_at_read = db.get_dirty_since(ino);
            let content = db.read_all_content(ino);
            process_binary_upload(fs, api, db.clone(), &job, ino, &content, dirty_at_read).await;
        }

        PushOp::Delete => {
            let found = match job.remote_id.clone() {
                Some(id) => Ok(vec![id]),
                None => api.document_ids_at(&job.filepath).await,
            };
            let result = match found {
                Ok(ids) => {
                    if ids
                        .iter()
                        .any(|id| db.has_unsent_upload_to(id, &job.filepath))
                    {
                        let bo = backoff_ms(job.attempt);
                        db.push_queue_finalize_failure(
                            &job.filepath,
                            "document has an unsent upload",
                            now_ms(),
                            bo,
                        );
                        return;
                    }
                    let unused: Vec<&str> = ids
                        .iter()
                        .filter(|id| !db.belongs_to_a_file(id))
                        .map(String::as_str)
                        .collect();
                    api.delete_documents_by_ids(&unused).await
                }
                Err(e) => Err(e),
            };
            match result {
                Ok(r) => {
                    tracing::debug!(filepath = %job.filepath, remote_id = ?job.remote_id, deleted = r.deleted_count, "push: DELETE ok");
                    db.push_queue_finalize_success(&job.filepath, now_ms());
                    db.push_notify().notify_one();
                }
                Err(ApiError::Rejected { status, body }) => {
                    db.push_queue_poison(&job.filepath, status, &body, now_ms());
                    tracing::warn!(filepath = %job.filepath, status, "push: DELETE poisoned");
                }
                Err(e) => {
                    let bo = backoff_ms(job.attempt);
                    tracing::warn!(filepath = %job.filepath, attempt = job.attempt, backoff_ms = bo, error = %e, "push: DELETE failed");
                    db.push_queue_finalize_failure(&job.filepath, &e.to_string(), now_ms(), bo);
                }
            }
        }

        PushOp::Rename => {
            let Some(queued_fp) = job.rename_to.clone() else {
                tracing::warn!(filepath = %job.filepath, "push: rename without rename_to; dropping row");
                db.push_queue_drop(&job.filepath);
                return;
            };
            let remote_id = match job.remote_id.clone() {
                Some(id) => Some(id),
                None if job.content_ino.is_some() => {
                    job.content_ino.and_then(|i| db.get_remote_id(i))
                }
                None => match api.list_documents(Some(&job.filepath)).await {
                    Ok(docs) => docs.into_iter().next().map(|d| d.id),
                    Err(e) => {
                        let bo = backoff_ms(job.attempt);
                        tracing::warn!(old = %job.filepath, error = %e, backoff_ms = bo, "push: rename lookup failed");
                        db.push_queue_finalize_failure(
                            &job.filepath,
                            &format!("rename lookup: {e}"),
                            now_ms(),
                            bo,
                        );
                        return;
                    }
                },
            };

            let Some(remote_id) = remote_id else {
                tracing::debug!(old = %job.filepath, new = %queued_fp, "push: rename target has no remote doc; nothing to do");
                requeue_unsent_content(fs, job.content_ino, &queued_fp, None);
                db.push_queue_finalize_success(&job.filepath, now_ms());
                db.push_notify().notify_one();
                return;
            };

            // Wait for any prior write on this doc to finish — same reason
            // as PATCH.
            wait_until_done(api, &remote_id, WAIT_DONE_MAX).await;

            let new_fp = fs.rename_target(&remote_id, &queued_fp);
            let mut sent_fp = &new_fp;
            let mut renamed = rename_document(api, &remote_id, sent_fp).await;
            if matches!(renamed, Err(ApiError::Conflict(_))) && queued_fp != new_fp {
                sent_fp = &queued_fp;
                renamed = rename_document(api, &remote_id, sent_fp).await;
            }
            if renamed.is_ok() {
                wait_until_done(api, &remote_id, WAIT_DONE_MAX).await;
            }
            if renamed.is_ok()
                && job.attempt < RENAME_AGAIN_MAX
                && fs.rename_target(&remote_id, sent_fp) != *sent_fp
            {
                let bo = backoff_ms(job.attempt);
                db.push_queue_finalize_failure(&job.filepath, "renamed again", now_ms(), bo);
                return;
            }
            match renamed {
                Ok(()) => {
                    tracing::debug!(old = %job.filepath, new = %new_fp, remote_id, "push: rename ok");
                    let source = renamed_file(db, &job, &remote_id);
                    requeue_unsent_content(fs, source, &new_fp, Some(&remote_id));
                    fs.remove_error_sibling(&new_fp);
                    db.push_queue_finalize_success(&job.filepath, now_ms());
                    requeue_edit_missed_by_rename(fs, source, &new_fp, Some(&remote_id));
                    db.push_notify().notify_one();
                }
                Err(ApiError::NotFound) => {
                    // Deleted before the rename went out. Retrying can't succeed and would
                    // hold back whatever now lives at the old path.
                    tracing::debug!(old = %job.filepath, new = %new_fp, "push: rename 404; document is gone");
                    let source = renamed_file(db, &job, &remote_id);
                    if mark_for_upload(db, source, &remote_id) {
                        db.clear_remote_id_after_404(&job.filepath, &remote_id);
                    }
                    requeue_unsent_content(fs, source, &new_fp, None);
                    db.push_queue_finalize_success(&job.filepath, now_ms());
                    requeue_edit_missed_by_rename(fs, source, &new_fp, None);
                    db.push_notify().notify_one();
                }
                Err(ApiError::Rejected { status, body }) => {
                    reject_rename(fs, &job.filepath, &new_fp, status, &body);
                }
                Err(e) => {
                    let bo = backoff_ms(job.attempt);
                    tracing::warn!(old = %job.filepath, attempt = job.attempt, backoff_ms = bo, error = %e, "push: rename failed");
                    db.push_queue_finalize_failure(&job.filepath, &e.to_string(), now_ms(), bo);
                }
            }
        }
    }
}

/// False for an unedited empty file: it may never have been downloaded, so the deletion scan handles it.
fn mark_for_upload(db: &crate::cache::db::Db, ino: Option<u64>, remote_id: &str) -> bool {
    let clean = |ino: &u64| {
        db.get_dirty_since(*ino).is_none() && db.get_remote_id(*ino).as_deref() == Some(remote_id)
    };
    let Some(ino) = ino.filter(clean) else {
        return true;
    };
    if db.read_all_content(ino).is_empty() {
        return false;
    }
    db.set_dirty_since(ino, Some(now_ms()));
    true
}

/// A file saved and renamed before its upload went out: once the rename is
/// through, queue the content under the new path.
fn requeue_unsent_content(
    fs: &Arc<SupermemoryFs>,
    ino: Option<u64>,
    new_fp: &str,
    remote_id: Option<&str>,
) {
    let Some(ino) = ino else {
        return;
    };
    let db = fs.db();
    if db.get_dirty_since(ino).is_none() {
        return;
    }
    if fs.resolve_filepath(ino).as_deref() != Some(new_fp) {
        return;
    }
    tracing::debug!(filepath = %new_fp, "push: queueing content that was waiting behind a rename");
    db.push_queue_upsert(new_fp, PushOp::Update, Some(ino), None, remote_id, now_ms());
}

/// An edit made while the rename was finishing is skipped by `push_queue_edit`.
fn requeue_edit_missed_by_rename(
    fs: &Arc<SupermemoryFs>,
    ino: Option<u64>,
    new_fp: &str,
    remote_id: Option<&str>,
) {
    if ino.is_some_and(|ino| !fs.db().has_pending_push(ino)) {
        requeue_unsent_content(fs, ino, new_fp, remote_id);
    }
}

async fn process_binary_upload(
    fs: &Arc<SupermemoryFs>,
    api: &crate::api::ApiClient,
    db: std::sync::Arc<crate::cache::db::Db>,
    job: &crate::cache::db::PushJob,
    ino: u64,
    content: &[u8],
    dirty_at_read: Option<i64>,
) {
    let filename = job
        .filepath
        .rsplit('/')
        .next()
        .unwrap_or("file")
        .to_string();
    let mime = guess_mime(&filename);

    // An existing document is replaced in place; create would collide with its own path.
    if let Some(remote_id) = job.remote_id.as_deref() {
        wait_until_done(api, remote_id, WAIT_DONE_MAX).await;
        match api
            .update_document_multipart(remote_id, content, &job.filepath, &mime, &filename)
            .await
        {
            Ok(resp) => {
                tracing::debug!(
                    filepath = %job.filepath,
                    remote_id = %resp.id,
                    mime,
                    size = content.len(),
                    "push: multipart replace ok"
                );
                settle_upload(fs, api, ino, &job.filepath, remote_id, dirty_at_read).await;
            }
            Err(ApiError::NotFound) => {
                tracing::warn!(filepath = %job.filepath, remote_id, "push: multipart replace 404; clearing remote_id and retrying as upload");
                db.clear_remote_id_after_404(&job.filepath, remote_id);
                db.push_queue_finalize_failure(
                    &job.filepath,
                    "replace_404_retry_create",
                    now_ms(),
                    0,
                );
                db.push_notify().notify_one();
            }
            Err(ApiError::Rejected { status, body }) => {
                poison_with_sibling(fs, &job.filepath, ino, status, &body);
            }
            Err(e) => {
                let bo = backoff_ms(job.attempt);
                tracing::warn!(filepath = %job.filepath, attempt = job.attempt, backoff_ms = bo, error = %e, "push: multipart replace failed");
                db.push_queue_finalize_failure(&job.filepath, &e.to_string(), now_ms(), bo);
            }
        }
        return;
    }

    match api
        .create_document_multipart(content, &job.filepath, &mime, &filename)
        .await
    {
        Ok(resp) => {
            tracing::debug!(
                filepath = %job.filepath,
                remote_id = %resp.id,
                mime,
                size = content.len(),
                "push: multipart upload ok"
            );
            db.set_remote_id(ino, &resp.id);
            db.push_queue_set_remote_id(&job.filepath, &resp.id);
            settle_upload(fs, api, ino, &job.filepath, &resp.id, dirty_at_read).await;
        }
        Err(ApiError::Rejected { status, body }) => {
            poison_with_sibling(fs, &job.filepath, ino, status, &body);
        }
        Err(e) => {
            let bo = backoff_ms(job.attempt);
            tracing::warn!(filepath = %job.filepath, attempt = job.attempt, backoff_ms = bo, error = %e, "push: multipart upload failed");
            db.push_queue_finalize_failure(&job.filepath, &e.to_string(), now_ms(), bo);
        }
    }
}

fn guess_mime(filename: &str) -> String {
    let ext = filename
        .rsplit('.')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "svg" => "image/svg+xml",
        "bmp" => "image/bmp",
        "pdf" => "application/pdf",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "m4a" => "audio/mp4",
        "aac" => "audio/aac",
        "flac" => "audio/flac",
        "ogg" => "audio/ogg",
        "aiff" | "aif" => "audio/aiff",
        "mp4" => "video/mp4",
        "mov" => "video/quicktime",
        "webm" => "video/webm",
        "csv" => "text/csv",
        "html" | "htm" => "text/html",
        "xml" => "application/xml",
        "json" => "application/json",
        "doc" => "application/msword",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xls" => "application/vnd.ms-excel",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "ppt" => "application/vnd.ms-powerpoint",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        _ => "application/octet-stream",
    }
    .to_string()
}

/// Stuck-detection tier based on how long the row has been awaiting `done`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StuckTier {
    Ok,
    Info,
    Warn,
    Stop,
}

fn stuck_tier(age_ms: i64) -> StuckTier {
    if age_ms < 60_000 {
        StuckTier::Ok
    } else if age_ms < 300_000 {
        StuckTier::Info
    } else if age_ms < 3_600_000 {
        StuckTier::Warn
    } else {
        StuckTier::Stop
    }
}

// Apply terminal content before acknowledging its remote version.
pub async fn run_inflight_poller(fs: Arc<SupermemoryFs>, mut shutdown: watch::Receiver<bool>) {
    if fs.api().is_none() {
        return;
    }
    let api = fs.api().unwrap().clone();
    let db = fs.db().clone();
    loop {
        tokio::select! {
            _ = shutdown.changed() => {
                if *shutdown.borrow() { return; }
            }
            _ = tokio::time::sleep(Duration::from_secs(1)) => {}
        }

        let rows = db.inodes_awaiting_done();
        if rows.is_empty() {
            continue;
        }

        let ids: Vec<&str> = rows.iter().map(|row| row.remote_id.as_str()).collect();
        let states = match api.get_document_states(&ids).await {
            Ok(states) => {
                tracing::debug!(
                    returned = states.len(),
                    tracked = rows.len(),
                    "inflight poll"
                );
                states
            }
            Err(e) => {
                tracing::debug!(error = %e, "inflight poll failed");
                continue;
            }
        };

        let now = now_ms();
        for row in rows {
            // `rows` predates the requests above; skip inodes unlinked or remapped since.
            if db.ino_by_remote_id(&row.remote_id) != Some(row.ino) {
                continue;
            }

            // Stuck tiers key on age since last observation, same as before.
            let age = row.last_status_at.map(|t| now - t).unwrap_or(0);
            match stuck_tier(age) {
                StuckTier::Stop => {
                    tracing::error!(
                        ino = row.ino,
                        remote_id = %row.remote_id,
                        age_s = age / 1000,
                        last_status = ?row.last_status,
                        "push: server processing stuck >1h; giving up, marking inode dirty for retry"
                    );
                    db.set_mirrored_state(row.ino, None, Some("stuck"), Some(now));
                    db.set_dirty_since(row.ino, Some(now));
                    continue;
                }
                StuckTier::Warn => {
                    tracing::warn!(
                        ino = row.ino,
                        remote_id = %row.remote_id,
                        age_s = age / 1000,
                        "push: server processing >5min"
                    );
                }
                StuckTier::Info => {
                    tracing::info!(
                        ino = row.ino,
                        remote_id = %row.remote_id,
                        age_s = age / 1000,
                        "push: server processing >60s"
                    );
                }
                StuckTier::Ok => {}
            }

            match states.get(row.remote_id.as_str()) {
                Some(Some(doc)) if doc.status == "done" => {
                    match fs.reconcile_inflight_document(doc) {
                        Ok(outcome) => {
                            tracing::debug!(
                                ino = row.ino,
                                remote_id = %row.remote_id,
                                ?outcome,
                                "push: terminal content reconciled"
                            );
                        }
                        Err(error) => {
                            tracing::warn!(
                                ino = row.ino,
                                remote_id = %row.remote_id,
                                error = %error,
                                "push: terminal content reconciliation failed"
                            );
                        }
                    }
                    db.set_mirrored_state(row.ino, None, Some("done"), Some(now));
                }
                Some(Some(doc)) => {
                    db.set_mirrored_state(row.ino, None, Some(&doc.status), Some(now));
                    if doc.status == "failed" {
                        fs.write_processing_error(row.ino, doc);
                    }
                }
                Some(None) => {
                    tracing::warn!(
                        ino = row.ino,
                        remote_id = %row.remote_id,
                        "push: remote doc vanished while awaiting done"
                    );
                    db.delete_remote_id(row.ino);
                }
                None => {}
            }
        }
    }
}
