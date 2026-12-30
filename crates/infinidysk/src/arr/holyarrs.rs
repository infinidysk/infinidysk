//! `HolyArrs` lists only the main version. A missing file never proves removal.

use std::path::{Path, PathBuf};

use infinidysk_arr::{Arr, Profile, inventory, library as remote};
use infinidysk_core::ItemId;
use infinidysk_health::CategoryMatch;

use super::Discovery;
use crate::{
    app,
    config::{LibraryDir, Settings},
    library,
};

/// A path must have exactly one mapping. Ignore an unmapped local-only
/// library during adoption, but never use it to authorize cleanup.
pub(super) fn mapped(dirs: &[LibraryDir], path: &str) -> Result<Option<PathBuf>, String> {
    let mut matches = dirs
        .iter()
        .filter(|dir| Path::new(path).starts_with(dir.arr_path()));
    if matches.next().is_none() {
        return Ok(None);
    }
    if matches.next().is_some() {
        return Err("ambiguous HolyArrs library mapping".into());
    }
    library::local(dirs, path)
        .map(Some)
        .ok_or_else(|| "invalid HolyArrs library path".into())
}

impl Discovery {
    /// Paths reserved to `HolyArrs`. A legacy compatibility entry must be
    /// identified and migrated before any destructive library operation.
    pub(crate) async fn holy_roots(&self, settings: &Settings) -> Result<Vec<PathBuf>, String> {
        let mut paths = Vec::new();
        for arr in app::arr_instances(&settings.arr_instances) {
            if !self.eligible(&arr) {
                return Err(format!("waiting for {} to confirm its identity", arr.name));
            }
            if arr.profile != Profile::HolyArrs {
                continue;
            }
            let roots = remote::root_folders(self.http(), &arr)
                .await
                .map_err(|e| e.to_string())?;
            for root in &roots {
                let local = mapped(&settings.imports.library_dirs, root)?
                    .ok_or("a HolyArrs root has no library mapping")?;
                paths.push(local);
            }
            for path in self
                .queue
                .db()
                .claim_paths(arr.id)
                .await
                .map_err(|e| e.to_string())?
            {
                if mapped(&settings.imports.library_dirs, &path)?.is_none()
                    || !roots.iter().any(|r| Path::new(&path).starts_with(r))
                {
                    return Err(format!(
                        "{} no longer lists a previously used library folder",
                        arr.name
                    ));
                }
            }
        }
        if !paths.is_empty() {
            // The settings check catches lexical overlap. Catch a second
            // spelling of the same directory through a configured alias too.
            let mut resolved: Vec<PathBuf> = Vec::new();
            for dir in &settings.imports.library_dirs {
                let path = tokio::fs::canonicalize(&dir.path)
                    .await
                    .map_err(|e| format!("cannot resolve library folder {}: {e}", dir.path))?;
                if resolved
                    .iter()
                    .any(|p| p.starts_with(&path) || path.starts_with(p))
                {
                    return Err("library folder aliases overlap a second mapping".into());
                }
                resolved.push(path);
            }
        }
        Ok(paths)
    }

    pub(super) async fn holy_inventory(
        &self,
        arr: &Arr,
        settings: &Settings,
    ) -> Result<Vec<inventory::LibraryFile>, String> {
        let roots = remote::root_folders(self.http(), arr)
            .await
            .map_err(|e| e.to_string())?;
        for root in &roots {
            if mapped(&settings.imports.library_dirs, root)?.is_none() {
                tracing::warn!(arr=%arr.name, %root, reason="no library mapping", "skipped a HolyArrs library folder");
            }
        }
        let files = inventory::link_candidates(self.http(), arr)
            .await
            .map_err(|e| e.to_string())?;
        for file in &files {
            if !roots.iter().any(|r| Path::new(&file.path).starts_with(r)) {
                return Err("HolyArrs listed a file outside its library folders".into());
            }
            mapped(&settings.imports.library_dirs, &file.path)?;
        }
        Ok(files)
    }

    /// Keep the releasing claim until an offline compatibility endpoint
    /// can be identified. Reconciliation can then retry a missed deletion.
    pub(super) fn release_pending(&self) -> bool {
        self.lock().values().any(|k| {
            matches!(k.arr.profile, Profile::Sonarr | Profile::Radarr)
                && !k.identified
                && k.error
                    .as_deref()
                    .is_none_or(infinidysk_arr::Error::is_transient)
        })
    }

    /// Between placement and the first scan, a shared category may be
    /// the only evidence that another Arr must not remove this item.
    pub(super) async fn remove_released(&self, id: ItemId) -> Result<bool, infinidysk_db::Error> {
        let db = self.queue.db();
        let Some(item) = db.item(id).await? else {
            return Ok(false);
        };
        let store = self.config.read().await;
        let settings = store.settings();
        let folder = item
            .path
            .strip_prefix("/content/")
            .and_then(|p| p.split_once('/'))
            .map(|(f, _)| f);
        for arr in app::arr_instances(&settings.arr_instances) {
            if (arr.profile == Profile::HolyArrs || !self.eligible(&arr))
                && !self.lock().get(&arr.id).is_some_and(|k| {
                    folder.is_some_and(|f| {
                        k.owns_folder(&arr, &settings.sab, f) == CategoryMatch::Other
                    })
                })
            {
                return Ok(false);
            }
        }
        let removed = db.delete_unowned(id).await;
        drop(store);
        removed
    }
}
