//! Binary downloads the mount still owes its files. Kept in memory only.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use tokio::sync::Notify;

const FIRST_RETRY: Duration = Duration::from_secs(30);
const SLOWEST_RETRY: Duration = Duration::from_secs(15 * 60);

#[derive(Debug, Clone)]
pub(crate) struct PendingDownload {
    pub ino: u64,
    pub doc_id: String,
    pub url: String,
    dirty_since: Option<i64>,
    pub attempts: u32,
    next_at: Instant,
    busy: bool,
}

#[derive(Debug, Default)]
pub(crate) struct PendingDownloads {
    by_ino: Mutex<HashMap<u64, PendingDownload>>,
    wake: Notify,
}

impl PendingDownloads {
    pub fn want(&self, ino: u64, doc_id: &str, url: &str, dirty_since: Option<i64>) {
        {
            let mut by_ino = self.by_ino.lock();
            match by_ino.get_mut(&ino) {
                Some(entry) if stored_file_key(&entry.url) == stored_file_key(url) => {
                    entry.url = url.to_string();
                    entry.doc_id = doc_id.to_string();
                    entry.dirty_since = dirty_since;
                }
                existing => {
                    let busy = existing.is_some_and(|entry| entry.busy);
                    by_ino.insert(
                        ino,
                        PendingDownload {
                            ino,
                            doc_id: doc_id.to_string(),
                            url: url.to_string(),
                            dirty_since,
                            attempts: 0,
                            next_at: Instant::now(),
                            busy,
                        },
                    );
                }
            }
        }
        self.wake.notify_one();
    }

    /// Whether `url`'s stored file is still the one wanted for `ino`, and the
    /// file has had no local edit since that was decided.
    pub fn still_wants(&self, ino: u64, url: &str, dirty_since: Option<i64>) -> bool {
        self.by_ino.lock().get(&ino).is_some_and(|entry| {
            stored_file_key(&entry.url) == stored_file_key(url) && entry.dirty_since == dirty_since
        })
    }

    /// Every claim must end in `settle`, `defer` or `release`.
    pub fn claim(&self, ino: u64) -> Option<PendingDownload> {
        let mut by_ino = self.by_ino.lock();
        let entry = by_ino.get_mut(&ino).filter(|entry| !entry.busy)?;
        entry.busy = true;
        Some(entry.clone())
    }

    pub fn claim_due(&self) -> Option<PendingDownload> {
        let now = Instant::now();
        let mut by_ino = self.by_ino.lock();
        let entry = by_ino
            .values_mut()
            .filter(|entry| !entry.busy && entry.next_at <= now)
            .min_by_key(|entry| (entry.next_at, entry.ino))?;
        entry.busy = true;
        Some(entry.clone())
    }

    pub fn settle(&self, done: &PendingDownload) {
        let mut by_ino = self.by_ino.lock();
        let same_file = by_ino
            .get(&done.ino)
            .is_some_and(|entry| stored_file_key(&entry.url) == stored_file_key(&done.url));
        if same_file {
            by_ino.remove(&done.ino);
        } else if let Some(entry) = by_ino.get_mut(&done.ino) {
            entry.busy = false;
        }
    }

    pub fn defer(&self, ino: u64) {
        if let Some(entry) = self.by_ino.lock().get_mut(&ino) {
            entry.busy = false;
            entry.attempts = entry.attempts.saturating_add(1);
            entry.next_at = Instant::now() + retry_delay(entry.attempts);
        }
    }

    pub fn release(&self, ino: u64) {
        if let Some(entry) = self.by_ino.lock().get_mut(&ino) {
            entry.busy = false;
        }
        self.wake.notify_one();
    }

    pub fn relink(&self, ino: u64, url: &str) {
        if let Some(entry) = self.by_ino.lock().get_mut(&ino) {
            entry.url = url.to_string();
        }
    }

    pub fn forget(&self, ino: u64) {
        self.by_ino.lock().remove(&ino);
    }

    pub async fn woken(&self) {
        self.wake.notified().await;
    }
}

fn retry_delay(attempts: u32) -> Duration {
    let doubled = FIRST_RETRY.saturating_mul(1u32 << attempts.saturating_sub(1).min(16));
    doubled.min(SLOWEST_RETRY)
}

/// A download URL without its signature. Every upload gets a new storage key,
/// so this changes exactly when the stored file is replaced.
pub(crate) fn stored_file_key(url: &str) -> &str {
    url.split(['?', '#']).next().unwrap_or(url)
}
