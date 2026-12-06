//! Deletion reconciliation.

use std::collections::HashSet;
use std::sync::Arc;

use crate::api::ListDocumentsReq;
use crate::cache::SupermemoryFs;

const PAGE_SIZE: u32 = 100;

#[derive(Debug, Clone, Copy)]
pub struct DeletionScanProgress {
    pub page: u32,
    pub total_pages: u32,
    pub total_items: usize,
    pub remote_seen: usize,
}

/// Run one deletion-scan pass. Returns `Ok(removed)` where `removed` is the
/// number of local inodes that were unlinked because their remote_id
/// disappeared from the server.
pub async fn deletion_scan(fs: &Arc<SupermemoryFs>) -> anyhow::Result<usize> {
    deletion_scan_inner(fs, None).await
}

pub async fn deletion_scan_with_progress<F>(
    fs: &Arc<SupermemoryFs>,
    mut on_progress: F,
) -> anyhow::Result<usize>
where
    F: FnMut(DeletionScanProgress) + Send,
{
    deletion_scan_inner(fs, Some(&mut on_progress)).await
}

async fn deletion_scan_inner(
    fs: &Arc<SupermemoryFs>,
    mut on_progress: Option<&mut (dyn FnMut(DeletionScanProgress) + Send)>,
) -> anyhow::Result<usize> {
    let Some(api) = fs.api() else {
        return Ok(0);
    };

    // The cached-ID check below is the one listing would otherwise run first,
    // with a full listing of its own. The first scan does it instead.
    let ids_ready = api.document_ids_ready();
    let mut remote_ids: HashSet<String> = HashSet::new();
    let mut page = 1u32;
    loop {
        let req = ListDocumentsReq {
            filepath: None,
            limit: PAGE_SIZE,
            page,
            include_content: Some(false),
            sort: None,
            order: None,
        };
        let resp = if ids_ready {
            api.list_documents_page(&req).await
        } else {
            api.read_document_page(&req).await
        }
        .map_err(|e| anyhow::anyhow!("deletion scan list failed: {e}"))?;

        if resp.memories.is_empty() {
            break;
        }
        for d in &resp.memories {
            remote_ids.insert(d.id.clone());
        }
        if let Some(cb) = on_progress.as_mut() {
            cb(DeletionScanProgress {
                page,
                total_pages: resp.pagination.total_pages,
                total_items: resp.pagination.total_items as usize,
                remote_seen: remote_ids.len(),
            });
        }
        if page >= resp.pagination.total_pages {
            break;
        }
        page += 1;
    }

    let local_ids: Vec<String> = {
        let conn = fs.db().conn.lock();
        let mut stmt = conn
            .prepare("SELECT remote_id FROM fs_remote")
            .map_err(|e| anyhow::anyhow!(e))?;
        let rows = stmt
            .query_map([], |r| r.get::<_, String>(0))
            .map_err(|e| anyhow::anyhow!(e))?;
        rows.filter_map(|r| r.ok()).collect()
    };

    let mut removed = 0usize;
    for id in local_ids {
        if !remote_ids.contains(&id) {
            match api.get_document(&id).await {
                Ok(doc) => {
                    api.retain_document_id(&doc.id, &id);
                    continue;
                }
                Err(crate::api::ApiError::NotFound) => {}
                Err(error) => {
                    return Err(anyhow::anyhow!("deletion identity check failed: {error}"))
                }
            }
            if let Ok(true) = fs.apply_deletion(&id) {
                removed += 1;
            }
        }
    }
    api.mark_document_ids_ready();

    Ok(removed)
}
