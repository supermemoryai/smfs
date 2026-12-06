//! Pull side of the sync engine.
//!
//! Walks `/ns/{namespace}/list/documents` sorted by `updatedAt desc`, paginating until we
//! reach a doc whose `updatedAt` is older than what we already know about.
//! Each returned doc is handed to [`SupermemoryFs::reconcile_one`] which
//! handles creation, rename, content rewrite, and dirty-priority skipping.

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::watch;

use crate::api::{ApiClient, Document, ListDocumentsReq, ListDocumentsResp};
use crate::cache::downloads::{stored_file_key, PendingDownload};
use crate::cache::ReconcileOutcome;
use crate::cache::SupermemoryFs;

const PAGE_SIZE: u32 = 100;
const SYNC_META_LAST_SEEN: &str = "last_seen_updated_at";
const DOWNLOAD_SIZE_CAP: u64 = crate::cache::MAX_FILE_SIZE;
/// Bigger or slower downloads are left to the download worker.
const INLINE_DOWNLOAD_CAP: u64 = 20 * 1024 * 1024;
const INLINE_DOWNLOAD_BUDGET: Duration = Duration::from_secs(15);
const DOWNLOAD_STALL_TIMEOUT: Duration = Duration::from_secs(20);
const DOWNLOAD_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const DOWNLOAD_WORKER_TICK: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy)]
pub struct PullProgress {
    pub page: u32,
    pub total_pages: u32,
    pub total_items: usize,
    pub reconciled: usize,
}

/// Run one pass of the delta pull loop. Returns the number of remote docs
/// that were reconciled this pass (whether or not they produced local
/// changes).
pub async fn delta_pull(fs: &Arc<SupermemoryFs>) -> anyhow::Result<usize> {
    let Some(api) = fs.api() else {
        return Ok(0);
    };

    let last_seen = fs
        .db()
        .sync_meta_get(SYNC_META_LAST_SEEN)
        .unwrap_or_default();

    let mut newest_seen = last_seen.clone();
    let mut reconciled = 0usize;
    let mut page = 1u32;

    loop {
        let resp = list_page(api, page).await?;
        if resp.memories.is_empty() {
            break;
        }

        let mut hit_watermark = false;
        for doc in &resp.memories {
            if !last_seen.is_empty() && doc.updated_at.as_str() <= last_seen.as_str() {
                hit_watermark = true;
                break;
            }
            let outcome = fs.reconcile_one(doc);
            if matches!(outcome, Ok(ReconcileOutcome::NeedsRehydrate)) {
                download_if_small(fs, doc).await;
            }
            reconciled += 1;
            if doc.updated_at > newest_seen {
                newest_seen = doc.updated_at.clone();
            }
        }

        if hit_watermark {
            break;
        }
        if page >= resp.pagination.total_pages {
            break;
        }
        page += 1;
    }

    if !newest_seen.is_empty() && newest_seen != last_seen {
        fs.db().sync_meta_set(SYNC_META_LAST_SEEN, &newest_seen);
    }

    Ok(reconciled)
}

async fn list_page(api: &ApiClient, page: u32) -> anyhow::Result<ListDocumentsResp> {
    api.list_documents_page(&ListDocumentsReq {
        filepath: None,
        limit: PAGE_SIZE,
        page,
        include_content: Some(true),
        sort: Some("updatedAt".to_string()),
        order: Some("desc".to_string()),
    })
    .await
    .map_err(|e| anyhow::anyhow!("list_documents failed: {e}"))
}

/// Full pull (no watermark). Used on mount when we have no prior state — we
/// want to catch every remote doc regardless of `updatedAt`.
pub async fn full_pull(fs: &Arc<SupermemoryFs>) -> anyhow::Result<usize> {
    full_pull_inner(fs, None).await
}

pub async fn full_pull_with_progress<F>(
    fs: &Arc<SupermemoryFs>,
    mut on_progress: F,
) -> anyhow::Result<usize>
where
    F: FnMut(PullProgress) + Send,
{
    full_pull_inner(fs, Some(&mut on_progress)).await
}

async fn full_pull_inner(
    fs: &Arc<SupermemoryFs>,
    mut on_progress: Option<&mut (dyn FnMut(PullProgress) + Send)>,
) -> anyhow::Result<usize> {
    let Some(api) = fs.api() else {
        return Ok(0);
    };

    let mut reconciled = 0usize;
    let mut page = 1u32;
    let mut newest_seen = String::new();

    loop {
        let resp = list_page(api, page).await?;
        if resp.memories.is_empty() {
            break;
        }
        for doc in &resp.memories {
            let outcome = fs.reconcile_one(doc);
            if matches!(outcome, Ok(ReconcileOutcome::NeedsRehydrate)) {
                download_if_small(fs, doc).await;
            }
            reconciled += 1;
            if doc.updated_at > newest_seen {
                newest_seen = doc.updated_at.clone();
            }
            if let Some(cb) = on_progress.as_mut() {
                cb(PullProgress {
                    page,
                    total_pages: resp.pagination.total_pages,
                    total_items: resp.pagination.total_items as usize,
                    reconciled,
                });
            }
        }
        if page >= resp.pagination.total_pages {
            break;
        }
        page += 1;
    }

    if !newest_seen.is_empty() {
        fs.db().sync_meta_set(SYNC_META_LAST_SEEN, &newest_seen);
    }

    Ok(reconciled)
}

async fn download_if_small(fs: &Arc<SupermemoryFs>, doc: &Document) {
    if let Some(ino) = fs.ino_for_remote_id(&doc.id) {
        // On timeout the attempt is dropped and the worker takes over.
        let attempt = attempt_download(fs, ino, INLINE_DOWNLOAD_CAP);
        let _ = tokio::time::timeout(INLINE_DOWNLOAD_BUDGET, attempt).await;
    }
}

pub async fn run_download_worker(fs: Arc<SupermemoryFs>, mut shutdown: watch::Receiver<bool>) {
    if fs.api().is_none() {
        return;
    }
    loop {
        tokio::select! {
            _ = shutdown.changed() => {
                if *shutdown.borrow() { return; }
            }
            _ = fs.downloads().woken() => {}
            _ = tokio::time::sleep(DOWNLOAD_WORKER_TICK) => {}
        }
        tokio::select! {
            _ = download_all_due(&fs) => {}
            _ = stopped(&mut shutdown) => return,
        }
    }
}

async fn stopped(shutdown: &mut watch::Receiver<bool>) {
    while !*shutdown.borrow() {
        if shutdown.changed().await.is_err() {
            return;
        }
    }
}

async fn download_all_due(fs: &Arc<SupermemoryFs>) {
    while let Some(want) = fs.downloads().claim_due() {
        run_download(fs, want, DOWNLOAD_SIZE_CAP).await;
    }
}

async fn attempt_download(fs: &Arc<SupermemoryFs>, ino: u64, limit: u64) {
    if let Some(want) = fs.downloads().claim(ino) {
        run_download(fs, want, limit).await;
    }
}

enum Fetched {
    Stored,
    Superseded,
    TooLarge,
    Failed { link_refused: bool },
}

/// Releases the claim if the attempt is dropped midway.
struct Claim<'a> {
    fs: &'a SupermemoryFs,
    ino: u64,
    resolved: bool,
}

impl Drop for Claim<'_> {
    fn drop(&mut self) {
        if !self.resolved {
            self.fs.downloads().release(self.ino);
        }
    }
}

async fn run_download(fs: &Arc<SupermemoryFs>, want: PendingDownload, limit: u64) {
    let downloads = fs.downloads();
    let mut claim = Claim {
        fs,
        ino: want.ino,
        resolved: false,
    };
    if fs.ino_for_remote_id(&want.doc_id) != Some(want.ino) {
        claim.resolved = true;
        downloads.settle(&want);
        return;
    }
    let fetched = fetch_into_file(fs, &want, limit).await;
    claim.resolved = true;
    match fetched {
        Fetched::Stored | Fetched::Superseded => downloads.settle(&want),
        Fetched::TooLarge if limit < DOWNLOAD_SIZE_CAP => downloads.release(want.ino),
        Fetched::TooLarge => {
            tracing::info!(
                file = stored_file_key(&want.url),
                cap = DOWNLOAD_SIZE_CAP,
                "download: file is larger than the mount holds; left as it is"
            );
            downloads.settle(&want);
        }
        Fetched::Failed { link_refused } => {
            downloads.defer(want.ino);
            if link_refused {
                refresh_link(fs, &want).await;
            }
        }
    }
}

/// Only list pages carry a link, so this needs the document's path.
async fn refresh_link(fs: &Arc<SupermemoryFs>, want: &PendingDownload) {
    let Some(api) = fs.api() else {
        return;
    };
    let Some(filepath) = fs.resolve_filepath(want.ino) else {
        return;
    };
    let req = ListDocumentsReq {
        filepath: Some(filepath),
        limit: 10,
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
                .find(|doc| doc.id == want.doc_id)
                .and_then(|doc| doc.url.as_deref());
            match url {
                Some(url) => fs.downloads().relink(want.ino, url),
                // Nothing to refresh it from (a document without a path, or one
                // that is gone); the next mount's full pull asks again.
                None => fs.downloads().settle(want),
            }
        }
        Err(error) => {
            tracing::debug!(doc_id = %want.doc_id, error = %error, "download: could not get a fresh link");
        }
    }
}

async fn fetch_into_file(fs: &Arc<SupermemoryFs>, want: &PendingDownload, limit: u64) -> Fetched {
    let failed = Fetched::Failed {
        link_refused: false,
    };
    // Logged without its query string, which holds the link's signature.
    let file = stored_file_key(&want.url);

    let client = match reqwest::Client::builder()
        .connect_timeout(DOWNLOAD_CONNECT_TIMEOUT)
        .read_timeout(DOWNLOAD_STALL_TIMEOUT)
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!(error = %e, "download: http client build failed");
            return failed;
        }
    };
    let mut resp = match client.get(&want.url).send().await {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!(file, error = %e.without_url(), "download: GET failed");
            return failed;
        }
    };
    let status = resp.status();
    if !status.is_success() {
        tracing::warn!(file, status = %status, "download: GET non-2xx");
        return Fetched::Failed {
            link_refused: status.is_client_error(),
        };
    }
    if resp.content_length().is_some_and(|len| len > limit) {
        return Fetched::TooLarge;
    }
    // Content-Length may be missing, so the limit is checked on the body too.
    let mut bytes = Vec::new();
    loop {
        match resp.chunk().await {
            Ok(Some(chunk)) => {
                if (bytes.len() + chunk.len()) as u64 > limit {
                    return Fetched::TooLarge;
                }
                bytes.extend_from_slice(&chunk);
            }
            Ok(None) => break,
            Err(e) => {
                tracing::warn!(file, error = %e.without_url(), "download: body read failed");
                return failed;
            }
        }
    }
    match fs.rehydrate_raw_bytes(want.ino, &bytes, &want.url) {
        Ok(true) => {
            fs.record_raw_source(want.ino, &want.url);
            tracing::info!(file, bytes = bytes.len(), "download: stored raw file");
            Fetched::Stored
        }
        Ok(false) => {
            tracing::info!(doc_id = %want.doc_id, "download: file changed locally meanwhile; keeping it");
            Fetched::Superseded
        }
        Err(e) => {
            tracing::warn!(file, error = %e, "download: local write failed");
            failed
        }
    }
}
