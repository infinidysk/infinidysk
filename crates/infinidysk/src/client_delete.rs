//! Deletes downloads a client asks to delete over `WebDAV`, while the `client-delete`
//! experiment is on: only in categories no Arr uses, and never what an Arr imported.
//! [`infinidysk_vfs::Vfs::remove`] checks the path and open readers first.

use std::sync::Arc;

use infinidysk_db::{Db, Item, UnownedDelete};
use infinidysk_vfs::{Removal, Remover};
use tokio::sync::RwLock;

use crate::arr::Discovery;
use crate::config::ConfigStore;
use crate::handoff;

pub const EXPERIMENT: &str = "client-delete";

pub struct Parts {
    pub db: Db,
    pub config: Arc<RwLock<ConfigStore>>,
    pub discovery: Arc<Discovery>,
    pub handoff: Arc<handoff::Writer>,
}

/// The remover to install with [`infinidysk_vfs::Vfs::set_remover`].
pub fn remover(parts: Parts) -> Remover {
    let parts = Arc::new(parts);
    Box::new(move |item, client| {
        let parts = Arc::clone(&parts);
        Box::pin(async move { remove(&parts, item, client).await })
    })
}

async fn remove(
    parts: &Parts,
    item: Item,
    client: String,
) -> Result<Removal, infinidysk_vfs::Error> {
    // The folders "remove unread downloads" protects: categories an Arr downloads into,
    // verified or not. A download the Arr has not imported yet is in one of them.
    let settings = parts.config.read().await.settings().clone();
    let enabled = crate::app::arr_instances(&settings.arr_instances);
    let Some(used) = parts
        .discovery
        .unread_categories(&enabled, &settings.sab.api_key.0)
    else {
        return Ok(Removal::NotReady);
    };
    let protected = crate::arr::protected_folders(&used, &settings.sab.manual_category);
    let category = item
        .path
        .split('/')
        .filter(|p| !p.is_empty())
        .nth(1)
        .unwrap_or_default()
        .to_lowercase();
    if protected.contains(&category) {
        return Ok(Removal::Refused("an Arr uses this category"));
    }
    let stats = parts.db.subtree_stats(item.id).await?;
    // Only a job folder has a job; deleting files in it keeps the history row.
    let job = parts.db.job_at(&item.path).await?;
    match parts.db.delete_unowned_exact(item.id).await? {
        UnownedDelete::Removed => {}
        UnownedDelete::NotFound => return Ok(Removal::NotFound),
        UnownedDelete::Owned => return Ok(Removal::Refused("an Arr imported this download")),
    }
    // A job whose download folder is gone reports as failed; the client meant it gone.
    if let Some((job, _)) = job
        && let Err(e) = parts.db.delete_history(&[job]).await
    {
        tracing::warn!(
            reason = %e,
            path = %item.path,
            "deleted a download over WebDAV but could not forget its history row; \
             it shows as failed"
        );
    }
    // Its STRM handoffs go now, not at the daily sweep.
    parts.handoff.sweep(&parts.db).await;
    tracing::info!(
        path = %item.path,
        client,
        files = stats.files,
        bytes = stats.bytes,
        "deleted over WebDAV"
    );
    Ok(Removal::Removed)
}
