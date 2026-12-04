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

use crate::api::{ApiError, Document, ListDocumentsReq, UpdateDocumentReq};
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

/// Block until the remote doc reaches `status=done`, fails, or the deadline
/// passes. Returns the last state the server reported, or `None` when it
/// never answered or no longer has the document.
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
                // `failed` is terminal too: nothing more will happen until
                // the next write.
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

/// Recorded when an upload was accepted but the server never told us how
/// its processing went. Not a terminal status, so the poller follows up.
const STATUS_UNCONFIRMED: &str = "unknown";

/// Close out an upload the server accepted: wait for its processing, record
/// how that actually ended, and release the queue row.
///
/// Only a reported `done` is recorded as done. A document that failed gets
/// its error file, and one still processing when we stop waiting keeps its
/// real status so the status poller sees it through.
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
#[cfg(not(test))]
const WAIT_DONE_MAX: Duration = Duration::from_secs(30);
/// Tests exercise the "still processing when we stop waiting" path.
#[cfg(test)]
const WAIT_DONE_MAX: Duration = Duration::from_millis(700);

fn poison_with_sibling(fs: &Arc<SupermemoryFs>, filepath: &str, status: u16, body: &str) {
    fs.db().push_queue_poison(filepath, status, body, now_ms());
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

async fn process_job(fs: &Arc<SupermemoryFs>, job: crate::cache::db::PushJob) {
    let api = fs.api().expect("push worker requires api");
    let db = fs.db();

    match job.op {
        PushOp::Create | PushOp::Update => {
            let Some(ino) = job.content_ino else {
                tracing::warn!(filepath = %job.filepath, "push: create/update without content_ino; dropping row");
                db.push_queue_drop(&job.filepath);
                return;
            };
            // Read the watermark before the content: a write that lands in
            // between leaves the inode dirty and is pushed again.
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
                        poison_with_sibling(fs, &job.filepath, status, &body);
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
                // POSTing an ID the server already holds appends to that
                // document instead of rejecting the request. If an earlier
                // attempt may have landed (lost response, crash, or a rename
                // before the retry), adopt the document and send the current
                // content as an update instead.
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
                        // A rejected request never created anything.
                        db.set_create_attempted(ino, false);
                        poison_with_sibling(fs, &job.filepath, status, &body);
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
            let dirty_at_read = db.get_dirty_since(ino);
            let content = db.read_all_content(ino);
            process_binary_upload(fs, api, db.clone(), &job, ino, &content, dirty_at_read).await;
        }

        PushOp::Delete => {
            let result = match job.remote_id.as_deref() {
                Some(rid) => api.delete_documents_by_ids(&[rid]).await,
                None => api.delete_documents(&job.filepath).await,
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
            let Some(new_fp) = job.rename_to.clone() else {
                tracing::warn!(filepath = %job.filepath, "push: rename without rename_to; dropping row");
                db.push_queue_drop(&job.filepath);
                return;
            };
            let remote_id = match job.remote_id.clone() {
                Some(id) => Some(id),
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
                tracing::debug!(old = %job.filepath, new = %new_fp, "push: rename target has no remote doc; nothing to do");
                requeue_unsent_content(fs, &job, &new_fp, None);
                db.push_queue_finalize_success(&job.filepath, now_ms());
                db.push_notify().notify_one();
                return;
            };

            // Wait for any prior write on this doc to finish — same reason
            // as PATCH.
            wait_until_done(api, &remote_id, WAIT_DONE_MAX).await;

            let req = UpdateDocumentReq {
                filepath: Some(new_fp.clone()),
                content: None,
                metadata: None,
            };
            match api.update_document(&remote_id, &req).await {
                Ok(()) => {
                    tracing::debug!(old = %job.filepath, new = %new_fp, remote_id, "push: rename ok");
                    wait_until_done(api, &remote_id, WAIT_DONE_MAX).await;
                    requeue_unsent_content(fs, &job, &new_fp, Some(&remote_id));
                    db.push_queue_finalize_success(&job.filepath, now_ms());
                    db.push_notify().notify_one();
                }
                Err(ApiError::Rejected { status, body }) => {
                    db.push_queue_poison(&job.filepath, status, &body, now_ms());
                    tracing::warn!(filepath = %job.filepath, status, "push: rename poisoned");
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

/// A rename row can stand in for an upload that never went out: the file was
/// saved and renamed before the worker reached it, and the rename took the
/// upload's place in the queue. Once the rename is through, queue that
/// content under the new path. Called before the rename row is released, so
/// the inode is covered by a queue row the whole time.
fn requeue_unsent_content(
    fs: &Arc<SupermemoryFs>,
    job: &crate::cache::db::PushJob,
    new_fp: &str,
    remote_id: Option<&str>,
) {
    let Some(ino) = job.content_ino else {
        return;
    };
    let db = fs.db();
    if db.get_dirty_since(ino).is_none() {
        return;
    }
    // Moved again or removed since: the row for that later change carries
    // the content, and queueing here would replace it.
    if fs.resolve_filepath(ino).as_deref() != Some(new_fp) {
        return;
    }
    tracing::debug!(filepath = %new_fp, "push: queueing content that was waiting behind a rename");
    db.push_queue_upsert(new_fp, PushOp::Update, Some(ino), None, remote_id, now_ms());
}

/// Note which stored file our upload became. The pull loop downloads a
/// binary again when the server's stored file changes; without this note it
/// would take our own upload for someone else's replacement and fetch back
/// the bytes we just sent. Best effort: if the listing fails, that one
/// extra download is all it costs.
async fn note_uploaded_source(
    fs: &Arc<SupermemoryFs>,
    api: &crate::api::ApiClient,
    ino: u64,
    filepath: &str,
    remote_id: &str,
) {
    let req = ListDocumentsReq {
        filepath: Some(filepath.to_string()),
        limit: 1,
        page: 1,
        include_content: Some(false),
        sort: None,
        order: None,
    };
    match api.list_documents_page(&req).await {
        Ok(resp) => {
            let url = resp
                .memories
                .iter()
                .find(|doc| doc.id == remote_id)
                .and_then(|doc| doc.url.as_deref());
            if let Some(url) = url {
                fs.record_raw_source(ino, url);
            }
        }
        Err(error) => {
            tracing::debug!(filepath, error = %error, "push: could not note the uploaded file's source");
        }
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

    // A file that already has a document is replaced in place. Sending it
    // to the create route would collide with its own path.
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
                note_uploaded_source(fs, api, ino, &job.filepath, remote_id).await;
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
                poison_with_sibling(fs, &job.filepath, status, &body);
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
            note_uploaded_source(fs, api, ino, &job.filepath, &resp.id).await;
            settle_upload(fs, api, ino, &job.filepath, &resp.id, dirty_at_read).await;
        }
        Err(ApiError::Rejected { status, body }) => {
            poison_with_sibling(fs, &job.filepath, status, &body);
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
            // `rows` was read before the requests above. An inode unlinked
            // or remapped since then must not be touched: applying a stale
            // `done` here is what would bring a deleted file back.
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
                    // Stop polling this row whatever reconcile decided.
                    // `mirrored_updated_at` only advances when the content
                    // was applied, so the pull loop still picks up anything
                    // deferred here (local edit pending, rename pending).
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::db::Db;
    use crate::vfs::traits::FileSystem;
    use parking_lot::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    const ROOT: u64 = 1;
    const NS: &str = "/ns/test-namespace";

    #[derive(Clone, Debug)]
    struct Seen {
        method: String,
        path: String,
        body: String,
    }

    impl Seen {
        fn is(&self, method: &str, path: &str) -> bool {
            self.method == method && self.path == format!("{NS}{path}")
        }
    }

    struct FakeApi {
        base: String,
        seen: Arc<Mutex<Vec<Seen>>>,
    }

    impl FakeApi {
        fn requests(&self, method: &str, path: &str) -> Vec<Seen> {
            self.seen
                .lock()
                .iter()
                .filter(|seen| seen.is(method, path))
                .cloned()
                .collect()
        }
    }

    /// A one-request-per-connection HTTP server on a loopback port. Every
    /// request is logged, then answered with whatever `respond` returns.
    async fn fake_api(respond: impl Fn(&Seen) -> (u16, String) + Send + Sync + 'static) -> FakeApi {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        let respond = Arc::new(respond);
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                let log = log.clone();
                let respond = respond.clone();
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 8192];
                    let head_end = loop {
                        if let Some(at) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break at + 4;
                        }
                        match socket.read(&mut chunk).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => buf.extend_from_slice(&chunk[..n]),
                        }
                    };
                    let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
                    let length = head
                        .lines()
                        .filter_map(|line| line.split_once(':'))
                        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                        .and_then(|(_, value)| value.trim().parse::<usize>().ok())
                        .unwrap_or(0);
                    while buf.len() < head_end + length {
                        match socket.read(&mut chunk).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => buf.extend_from_slice(&chunk[..n]),
                        }
                    }
                    let mut request_line = head.lines().next().unwrap_or("").split_whitespace();
                    let request = Seen {
                        method: request_line.next().unwrap_or("").to_string(),
                        path: request_line
                            .next()
                            .unwrap_or("")
                            .split('?')
                            .next()
                            .unwrap_or("")
                            .to_string(),
                        body: String::from_utf8_lossy(&buf[head_end..head_end + length])
                            .to_string(),
                    };
                    let (status, payload) = respond(&request);
                    log.lock().push(request);
                    let reply = format!(
                        "HTTP/1.1 {status} Test\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{payload}",
                        payload.len()
                    );
                    let _ = socket.write_all(reply.as_bytes()).await;
                    let _ = socket.shutdown().await;
                });
            }
        });
        FakeApi { base, seen }
    }

    fn mounted(api: &FakeApi) -> Arc<SupermemoryFs> {
        let client = Arc::new(crate::api::ApiClient::new(
            &api.base,
            "test-key",
            "test-namespace",
        ));
        let db = Arc::new(Db::open_in_memory().unwrap());
        Arc::new(SupermemoryFs::with_api(db, client))
    }

    fn doc_json(id: &str, filepath: &str, status: &str, content: &str) -> String {
        serde_json::json!({
            "id": id,
            "content": content,
            "type": "text",
            "system": {
                "status": status,
                "createdAt": "2026-01-01T00:00:00.000Z",
                "updatedAt": "2026-01-01T00:00:00.000Z",
                "filepath": filepath,
            },
        })
        .to_string()
    }

    fn synced_doc(id: &str, filepath: &str, content: &str) -> Document {
        Document {
            id: id.to_string(),
            filepath: Some(filepath.to_string()),
            title: None,
            summary: None,
            content: Some(content.to_string()),
            status: "done".to_string(),
            created_at: "2026-01-01T00:00:00.000Z".to_string(),
            updated_at: "2026-01-01T00:00:00.000Z".to_string(),
            metadata: None,
            type_: Some("text".to_string()),
            url: None,
        }
    }

    /// A synced `/<name>` holding `before`, then edited locally to `after`
    /// and closed, so an upload of the edit is queued.
    async fn edited_file(fs: &Arc<SupermemoryFs>, name: &str, before: &str, after: &[u8]) -> u64 {
        fs.reconcile_one(&synced_doc("doc-a", &format!("/{name}"), before))
            .unwrap();
        let ino = fs.lookup(ROOT, name).await.unwrap().unwrap().ino;
        let handle = fs.open(ino, libc::O_RDWR).await.unwrap();
        handle.write(0, after).await.unwrap();
        handle.flush().await.unwrap();
        ino
    }

    async fn run_next_job(fs: &Arc<SupermemoryFs>) -> PushOp {
        let job = fs
            .db()
            .push_queue_claim_next(i64::MAX)
            .expect("a job is queued");
        let op = job.op;
        process_job(fs, job).await;
        op
    }

    fn last_status(fs: &Arc<SupermemoryFs>, ino: u64) -> Option<String> {
        fs.db()
            .get_mirrored_state(ino)
            .and_then(|(_, status, _)| status)
    }

    // The server took the upload and then failed to process it. That used
    // to be written down as `done`, with nothing shown to the user.
    #[tokio::test]
    async fn test_failed_processing_is_recorded_and_shown() {
        let patched = Arc::new(AtomicBool::new(false));
        let flag = patched.clone();
        let api = fake_api(move |seen| {
            if seen.method == "PATCH" {
                flag.store(true, Ordering::SeqCst);
                return (200, "{}".to_string());
            }
            let status = if flag.load(Ordering::SeqCst) {
                "failed"
            } else {
                "done"
            };
            (200, doc_json("doc-a", "/note.md", status, "one"))
        })
        .await;
        let fs = mounted(&api);
        let ino = edited_file(&fs, "note.md", "one", b"two").await;

        run_next_job(&fs).await;

        assert!(patched.load(Ordering::SeqCst));
        assert_eq!(last_status(&fs, ino).as_deref(), Some("failed"));
        assert!(
            fs.lookup(ROOT, "note.md.smfs-error.txt")
                .await
                .unwrap()
                .is_some(),
            "a failed upload must leave its error file"
        );
        // The upload itself was accepted, so there is nothing left to send.
        assert_eq!(fs.push_queue_len(), 0);
        assert_eq!(fs.dirty_since_of(ino), None);
        // And nothing further to poll for until the next write.
        assert!(fs.db().inodes_awaiting_done().is_empty());
    }

    // Still processing when the worker stops waiting: keep the real status
    // so the status poller follows the document to its actual end.
    #[tokio::test]
    async fn test_unfinished_processing_is_left_to_the_poller() {
        let patched = Arc::new(AtomicBool::new(false));
        let flag = patched.clone();
        let api = fake_api(move |seen| {
            if seen.method == "PATCH" {
                flag.store(true, Ordering::SeqCst);
                return (200, "{}".to_string());
            }
            let status = if flag.load(Ordering::SeqCst) {
                "extracting"
            } else {
                "done"
            };
            (200, doc_json("doc-a", "/note.md", status, "one"))
        })
        .await;
        let fs = mounted(&api);
        let ino = edited_file(&fs, "note.md", "one", b"two").await;

        run_next_job(&fs).await;

        assert_eq!(last_status(&fs, ino).as_deref(), Some("extracting"));
        let waiting: Vec<u64> = fs
            .db()
            .inodes_awaiting_done()
            .iter()
            .map(|row| row.ino)
            .collect();
        assert_eq!(waiting, vec![ino]);
        assert!(fs
            .lookup(ROOT, "note.md.smfs-error.txt")
            .await
            .unwrap()
            .is_none());
        assert_eq!(fs.push_queue_len(), 0);
    }

    // The ordinary case still ends as `done`.
    #[tokio::test]
    async fn test_finished_processing_is_recorded_as_done() {
        let api = fake_api(|seen| {
            if seen.method == "PATCH" {
                return (200, "{}".to_string());
            }
            (200, doc_json("doc-a", "/note.md", "done", "two"))
        })
        .await;
        let fs = mounted(&api);
        let ino = edited_file(&fs, "note.md", "one", b"two").await;

        run_next_job(&fs).await;

        assert_eq!(last_status(&fs, ino).as_deref(), Some("done"));
        assert_eq!(fs.push_queue_len(), 0);
        assert_eq!(fs.dirty_since_of(ino), None);
    }

    // Save, then rename before the upload goes out. The server has to end
    // up with the new name and the new content. It used to get the name
    // only, and the queue was left empty.
    #[tokio::test]
    async fn test_save_then_rename_uploads_the_edit_under_the_new_name() {
        let api = fake_api(|seen| {
            if seen.method == "PATCH" {
                return (200, "{}".to_string());
            }
            (200, doc_json("doc-a", "/old.md", "done", "one"))
        })
        .await;
        let fs = mounted(&api);
        let ino = edited_file(&fs, "old.md", "one", b"two").await;
        fs.rename(ROOT, "old.md", ROOT, "new.md").await.unwrap();

        assert_eq!(run_next_job(&fs).await, PushOp::Rename);
        assert_eq!(
            fs.push_queue_len(),
            1,
            "the edit must still be queued after the rename went out"
        );
        assert_eq!(run_next_job(&fs).await, PushOp::Update);

        let patches: Vec<serde_json::Value> = api
            .requests("PATCH", "/document/doc-a")
            .iter()
            .map(|seen| serde_json::from_str(&seen.body).unwrap())
            .collect();
        assert_eq!(patches.len(), 2, "{patches:?}");
        assert_eq!(patches[0]["filepath"], "/new.md");
        assert!(patches[0].get("content").is_none());
        assert_eq!(patches[1]["filepath"], "/new.md");
        assert_eq!(patches[1]["content"], "two");

        assert_eq!(fs.push_queue_len(), 0);
        assert_eq!(fs.dirty_since_of(ino), None);
    }

    // A rename of a file with nothing unsent sends the rename and stops.
    #[tokio::test]
    async fn test_rename_of_a_clean_file_sends_no_content() {
        let api = fake_api(|seen| {
            if seen.method == "PATCH" {
                return (200, "{}".to_string());
            }
            (200, doc_json("doc-a", "/old.md", "done", "one"))
        })
        .await;
        let fs = mounted(&api);
        fs.reconcile_one(&synced_doc("doc-a", "/old.md", "one"))
            .unwrap();
        fs.rename(ROOT, "old.md", ROOT, "new.md").await.unwrap();

        assert_eq!(run_next_job(&fs).await, PushOp::Rename);
        assert_eq!(fs.push_queue_len(), 0);
        assert_eq!(api.requests("PATCH", "/document/doc-a").len(), 1);
    }

    // Renamed a second time before the first rename went out: the content
    // belongs to the row for the later rename, and queueing it under the
    // intermediate name would replace that row.
    #[tokio::test]
    async fn test_content_follows_the_latest_rename() {
        let api = fake_api(|seen| {
            if seen.method == "PATCH" {
                return (200, "{}".to_string());
            }
            (200, doc_json("doc-a", "/a.md", "done", "one"))
        })
        .await;
        let fs = mounted(&api);
        edited_file(&fs, "a.md", "one", b"two").await;
        fs.rename(ROOT, "a.md", ROOT, "b.md").await.unwrap();
        fs.rename(ROOT, "b.md", ROOT, "c.md").await.unwrap();

        while fs.push_queue_len() > 0 {
            run_next_job(&fs).await;
        }

        let with_content: Vec<serde_json::Value> = api
            .requests("PATCH", "/document/doc-a")
            .iter()
            .map(|seen| serde_json::from_str::<serde_json::Value>(&seen.body).unwrap())
            .filter(|body| body.get("content").is_some())
            .collect();
        assert_eq!(with_content.len(), 1, "{with_content:?}");
        assert_eq!(with_content[0]["filepath"], "/c.md");
        assert_eq!(with_content[0]["content"], "two");
    }

    async fn binary_file(fs: &Arc<SupermemoryFs>, name: &str) -> u64 {
        let (attr, handle) = fs.create_file(ROOT, name, 0o644, 1000, 1000).await.unwrap();
        handle
            .write(0, &[0x25, 0x50, 0x44, 0x46, 0xff, 0xfe, 0x00])
            .await
            .unwrap();
        handle.flush().await.unwrap();
        attr.ino
    }

    // The server answers 409 while it is merging the namespace. For a text
    // file that has always meant "try again"; a binary upload used to be
    // written off as rejected, with an error file beside it.
    #[tokio::test]
    async fn test_binary_upload_is_retried_after_a_conflict() {
        let api = fake_api(|seen| {
            if seen.is("POST", "/document/file") {
                return (
                    409,
                    r#"{"error":"Namespace merge in progress"}"#.to_string(),
                );
            }
            (404, "{}".to_string())
        })
        .await;
        let fs = mounted(&api);
        binary_file(&fs, "scan.pdf").await;

        run_next_job(&fs).await;

        assert_eq!(api.requests("POST", "/document/file").len(), 1);
        assert!(fs
            .lookup(ROOT, "scan.pdf.smfs-error.txt")
            .await
            .unwrap()
            .is_none());
        let retry = fs
            .db()
            .push_queue_claim_next(i64::MAX)
            .expect("the upload stays queued for another attempt");
        assert_eq!(retry.filepath, "/scan.pdf");
        assert_eq!(retry.attempt, 1);
    }

    // A real rejection is still final and still explained.
    #[tokio::test]
    async fn test_binary_upload_rejection_is_still_reported() {
        let api = fake_api(|seen| {
            if seen.is("POST", "/document/file") {
                return (400, r#"{"error":"invalid filepath"}"#.to_string());
            }
            (404, "{}".to_string())
        })
        .await;
        let fs = mounted(&api);
        binary_file(&fs, "scan.pdf").await;

        run_next_job(&fs).await;

        assert!(fs
            .lookup(ROOT, "scan.pdf.smfs-error.txt")
            .await
            .unwrap()
            .is_some());
        assert!(fs.db().push_queue_claim_next(i64::MAX).is_none());
    }

    // After our own upload the server's stored file is a new one. It must
    // be noted as ours, or the next pull would download back what we sent.
    #[tokio::test]
    async fn test_own_binary_upload_is_not_downloaded_back() {
        use crate::cache::ReconcileOutcome;

        let listed = serde_json::json!({
            "documents": [{
                "id": "doc-b",
                "type": "pdf",
                "url": "https://files.test/key-9.pdf?sig=first",
                "system": {
                    "status": "queued",
                    "createdAt": "2026-01-01T00:00:00.000Z",
                    "updatedAt": "2026-01-01T00:00:00.000Z",
                    "filepath": "/scan.pdf",
                },
            }],
            "pagination": {"currentPage": 1, "limit": 1, "totalItems": 1, "totalPages": 1},
        })
        .to_string();
        let api = fake_api(move |seen| {
            if seen.is("POST", "/document/file") {
                return (200, r#"{"id":"doc-b","status":"queued"}"#.to_string());
            }
            if seen.is("POST", "/list/documents") {
                return (200, listed.clone());
            }
            (200, doc_json("doc-b", "/scan.pdf", "done", ""))
        })
        .await;
        let fs = mounted(&api);
        let ino = binary_file(&fs, "scan.pdf").await;

        run_next_job(&fs).await;
        assert_eq!(fs.db().get_remote_id(ino).as_deref(), Some("doc-b"));

        let mut pulled = synced_doc("doc-b", "/scan.pdf", "extracted");
        pulled.type_ = Some("pdf".to_string());
        pulled.url = Some("https://files.test/key-9.pdf?sig=second".to_string());
        pulled.updated_at = "2026-01-02T00:00:00.000Z".to_string();
        assert_ne!(
            fs.reconcile_one(&pulled).unwrap(),
            ReconcileOutcome::NeedsRehydrate
        );

        // Someone else then replaces it: that one is fetched.
        pulled.url = Some("https://files.test/key-10.pdf?sig=third".to_string());
        pulled.updated_at = "2026-01-03T00:00:00.000Z".to_string();
        assert_eq!(
            fs.reconcile_one(&pulled).unwrap(),
            ReconcileOutcome::NeedsRehydrate
        );
    }
}
