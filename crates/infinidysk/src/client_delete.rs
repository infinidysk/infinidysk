//! Optional deletes over `WebDAV` and FUSE. Only in categories no Arr uses,
//! and never for downloads an Arr imported.
//! [`infinidysk_vfs::Vfs::remove`] checks the path and open client sessions first.

use std::sync::Arc;

use infinidysk_db::{Db, Item, UnownedDelete};
use infinidysk_vfs::{Delivery, Removal, Remover};
use tokio::sync::RwLock;

use crate::arr::Discovery;
use crate::config::ConfigStore;

pub struct Parts {
    pub db: Db,
    pub config: Arc<RwLock<ConfigStore>>,
    pub discovery: Arc<Discovery>,
}

/// The remover to install with [`infinidysk_vfs::Vfs::set_remover`].
pub fn remover(parts: Parts) -> Remover {
    let parts = Arc::new(parts);
    Box::new(move |item, recursive, delivery, client| {
        let parts = Arc::clone(&parts);
        Box::pin(async move { remove(&parts, item, recursive, delivery, client).await })
    })
}

async fn remove(
    parts: &Parts,
    item: Item,
    recursive: bool,
    delivery: Delivery,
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
    // SAB replaces `*` or an omitted category with `sab.manual_category` on submission, so
    // renaming `manual_category` later leaves older Arr downloads in a folder whose name no
    // longer matches `protected_folders`. Refuse conservatively while any Arr uses `*` or none.
    if used.iter().any(|c| c == "*" || c.trim().is_empty()) {
        return Ok(Removal::Refused(
            "an Arr uses the default category; set a category on its download client",
        ));
    }
    let mut protected = crate::arr::protected_folders(&used, &settings.sab.manual_category);
    protected.extend(parts.discovery.torrent_folders());
    // `/content/<category>/<job>/…`; `Vfs::remove` already refused anything shallower.
    let parts_of: Vec<&str> = item.path.split('/').filter(|p| !p.is_empty()).collect();
    let [_, category, job_name, ..] = parts_of.as_slice() else {
        return Ok(Removal::Refused("categories cannot be deleted"));
    };
    let job_dir = format!("/content/{category}/{job_name}");
    let job = parts.db.job_at(&job_dir).await?.map(|(id, _)| id);
    // Like remove unread downloads: check both the folder name and the history row's category
    // (which can differ after name sanitization or a 1.x import).
    let history_category = match job {
        Some(id) => match parts.db.history_entry(id).await? {
            Some(entry) => Some(entry.category),
            // A torrent job keeps the category it was submitted for: that decided its folder.
            None => parts
                .db
                .torrent_job(id)
                .await?
                .map(|j| j.submitted_category),
        },
        None => None,
    };
    if protected.contains(&category.to_lowercase())
        || history_category.is_some_and(|c| protected.contains(&c.to_lowercase()))
    {
        return Ok(Removal::Refused("an Arr uses this category"));
    }
    let stats = parts.db.subtree_stats(item.id).await?;
    // A job whose download folder is gone reports as failed; the client meant it gone.
    // Deleting files in the folder keeps the history row.
    let forget_history = (item.path == job_dir).then_some(job).flatten();
    match parts
        .db
        .delete_unowned_exact(item.id, recursive, forget_history)
        .await?
    {
        UnownedDelete::Removed => {}
        UnownedDelete::NotFound => return Ok(Removal::NotFound),
        UnownedDelete::NotEmpty => return Ok(Removal::NotEmpty),
        UnownedDelete::Owned => return Ok(Removal::Refused("an Arr imported this download")),
        UnownedDelete::Protected => {
            return Ok(Removal::Refused(
                "a torrent or a pending replacement still needs this download",
            ));
        }
    }
    tracing::info!(
        path = %item.path,
        delivery = delivery.label(),
        client,
        files = stats.files,
        bytes = stats.bytes,
        "deleted by a client"
    );
    Ok(Removal::Removed)
}
