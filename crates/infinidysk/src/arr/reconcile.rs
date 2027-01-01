//! Daily reconciliation (import policy §10.4): deletes items whose Arr library file is
//! gone, catching webhook deliveries we missed. A run that would delete more than 5 % of
//! an Arr's items deletes nothing and waits for the user to confirm.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use infinidysk_arr::inventory::{self, LibraryFile};
use infinidysk_arr::webhook::File;
use infinidysk_arr::{Arr, Import, Profile};
use infinidysk_core::{ItemId, ItemKind, JobId};
use infinidysk_db::{ArrOwner, Db, OwnedFile, now_ms};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;

use super::{ArrBinding, Discovery, item_at};
use crate::library;

/// Config key of the runs waiting for the user.
const HELD_KEY: &str = "reconcile.held";

/// Keep successful adoptions even when another pointer could not be checked.
#[derive(Default)]
pub(super) struct Adoption {
    recorded: usize,
    unreadable: usize,
}

impl Adoption {
    pub(super) fn complete(&self, arr: &Arr) -> bool {
        if self.recorded > 0 {
            tracing::info!(arr = %arr.name, files = self.recorded, "recorded the owner of linked files");
        }
        self.unreadable == 0
    }
}

/// A reconciliation held back for being too large.
#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
pub struct HeldReconcile {
    pub instance: Uuid,
    pub name: String,
    pub at_ms: i64,
    /// Items the Arr owned when the run started.
    pub owned: u64,
    /// The files the Arr no longer has, as reviewed; confirming deletes only these.
    pub files: Vec<HeldFile>,
}

#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
pub struct HeldFile {
    pub item: Uuid,
    pub file_id: Option<i64>,
    pub path: String,
}

impl From<&HeldFile> for ArrOwner {
    fn from(f: &HeldFile) -> Self {
        Self {
            item: ItemId(f.item),
            file_id: f.file_id,
            path: f.path.clone(),
            remap_pending: false,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Verdict {
    Delete(Vec<ArrOwner>),
    Hold(Vec<ArrOwner>),
}

/// Owned files absent from the library: neither their file id nor their path is in it.
fn missing(owners: &[ArrOwner], files: &[LibraryFile]) -> Vec<ArrOwner> {
    let ids: HashSet<i64> = files.iter().map(|f| f.id).collect();
    let paths: HashSet<&str> = files.iter().map(|f| f.path.as_str()).collect();
    owners
        .iter()
        .filter(|o| {
            !o.file_id.is_some_and(|id| ids.contains(&id)) && !paths.contains(o.path.as_str())
        })
        .cloned()
        .collect()
}

/// Owners whose file id is gone or cleared while their path holds a library file, with
/// that file's id: an Arr rescan or in-place override assigns a new id to the same file.
fn moved(owners: &[ArrOwner], files: &[LibraryFile]) -> Vec<(usize, i64)> {
    let ids: HashSet<i64> = files.iter().map(|f| f.id).collect();
    claim(owners, files, |o| {
        o.file_id.is_none_or(|id| !ids.contains(&id))
    })
}

/// Owners whose file id an in-place override cleared, with the id of the library file
/// now at their path.
pub(super) fn reassigned(owners: &[ArrOwner], files: &[LibraryFile]) -> Vec<(usize, i64)> {
    claim(owners, files, |o| o.file_id.is_none())
}

/// Until restoration finishes, a conversion reserves both the owner's old id
/// and the id the Arr now lists at its destination.
fn reserved_ids(owners: &[ArrOwner], files: &[LibraryFile]) -> HashSet<i64> {
    let mut ids: HashSet<_> = owners.iter().filter_map(|o| o.file_id).collect();
    let pending: HashSet<_> = owners
        .iter()
        .filter(|o| o.remap_pending)
        .map(|o| o.path.as_str())
        .collect();
    if !pending.is_empty() {
        ids.extend(
            files
                .iter()
                .filter(|f| pending.contains(f.path.as_str()))
                .map(|f| f.id),
        );
    }
    ids
}

/// The `wanted` owners with the id of the library file at their path, never an id
/// another owner holds. Several owners may name the same id here; [`follow`] gives it
/// to at most one, after the import history ruled out the others.
fn claim(
    owners: &[ArrOwner],
    files: &[LibraryFile],
    wanted: impl Fn(&ArrOwner) -> bool,
) -> Vec<(usize, i64)> {
    let held = reserved_ids(owners, files);
    let paths: HashMap<&str, i64> = files.iter().map(|f| (f.path.as_str(), f.id)).collect();
    owners
        .iter()
        .enumerate()
        .filter(|(_, o)| !o.remap_pending && wanted(o))
        .filter_map(|(i, o)| {
            let id = *paths.get(o.path.as_str())?;
            (!held.contains(&id)).then_some((i, id))
        })
        .collect()
}

/// The download ids of the imports that created each library file, by file id.
pub(super) fn importers(imports: &[Import]) -> HashMap<i64, Vec<&str>> {
    let mut by_file: HashMap<i64, Vec<&str>> = HashMap::new();
    for import in imports {
        if let Some(id) = import.file_id
            && !import.download_id.is_empty()
        {
            by_file
                .entry(id)
                .or_default()
                .push(import.download_id.as_str());
        }
    }
    by_file
}

/// The Arr's history shows a download other than `job` imported library file `file`.
fn imported_elsewhere(importers: &HashMap<i64, Vec<&str>>, file: i64, job: Option<JobId>) -> bool {
    importers.get(&file).is_some_and(|ids| {
        ids.iter()
            .any(|id| job.is_none_or(|job| Uuid::parse_str(id).ok() != Some(job.0)))
    })
}

/// The recorded download of Arr `instance` for each owner `moves` touches.
pub(super) async fn move_jobs(
    db: &Db,
    instance: Uuid,
    owners: &[ArrOwner],
    moves: &[(usize, i64)],
) -> Result<HashMap<ItemId, JobId>, infinidysk_db::Error> {
    let mut jobs = HashMap::new();
    for &(i, _) in moves {
        let item = owners[i].item;
        let job = db.owner_jobs(item).await?;
        if let Some((_, job)) = job.into_iter().find(|(id, _)| *id == instance) {
            jobs.insert(item, job);
        }
    }
    Ok(jobs)
}

/// The `moves` to follow, and how many were left because another download imported
/// their new file; `jobs` holds the owners' recorded downloads. The history is checked
/// first, so an owner it rules out never keeps an id from the next owner at that path;
/// then each id goes to the first owner left that names it.
pub(super) fn follow(
    mut moves: Vec<(usize, i64)>,
    owners: &[ArrOwner],
    jobs: &HashMap<ItemId, JobId>,
    importers: &HashMap<i64, Vec<&str>>,
) -> (Vec<(usize, i64)>, usize) {
    let found = moves.len();
    moves.retain(|&(i, id)| !imported_elsewhere(importers, id, jobs.get(&owners[i].item).copied()));
    let kept = found - moves.len();
    let mut taken = HashSet::new();
    moves.retain(|&(_, id)| taken.insert(id));
    (moves, kept)
}

/// The imports backfill may adopt, with the library file now at their imported path and
/// their job: not those whose file the history shows another download imported.
fn adoptable<'a>(
    imports: &'a [Import],
    files: &[LibraryFile],
    importers: &HashMap<i64, Vec<&str>>,
) -> Vec<(&'a Import, i64, Option<JobId>)> {
    let library: HashMap<&str, i64> = files.iter().map(|f| (f.path.as_str(), f.id)).collect();
    imports
        .iter()
        .filter_map(|import| {
            let file_id = *library.get(import.imported.as_str())?;
            let job = Uuid::parse_str(&import.download_id).ok().map(JobId);
            (!imported_elsewhere(importers, file_id, job)).then_some((import, file_id, job))
        })
        .collect()
}

/// Holds `gone` when it is more than 5 % of the owned items.
fn judge(owners: &[ArrOwner], gone: Vec<ArrOwner>) -> Verdict {
    let owned = owners.iter().map(|o| o.item).collect::<BTreeSet<_>>().len();
    let items = gone.iter().map(|o| o.item).collect::<BTreeSet<_>>().len();
    if items.saturating_mul(100) > owned.saturating_mul(5) {
        Verdict::Hold(gone)
    } else {
        Verdict::Delete(gone)
    }
}

impl Discovery {
    /// Reconciles each of `arrs` once, after the first discovery found their clients;
    /// returns those that failed.
    pub async fn reconcile(&self, arrs: Vec<Arr>) -> Vec<Uuid> {
        let mut daily = arrs.iter().map(|arr| arr.id).collect();
        self.reconcile_each(arrs, &mut daily).await;
        // Holds every failed Arr, and every Arr while the backfill marker is unwritten.
        daily
    }

    /// A successful requested scan also satisfies a pending daily retry. When the
    /// backfill marker cannot be written, `daily` keeps its Arrs so a retry writes it.
    pub async fn reconcile_each(&self, arrs: Vec<Arr>, daily: &mut Vec<Uuid>) -> Vec<Uuid> {
        let pending = daily.clone();
        // Cannot fail: `self` holds the sender.
        let _ = self.discovered.subscribe().wait_for(|d| *d).await;
        let mut failed = Vec::new();
        for arr in arrs {
            // This scan covers requests already queued, including first discovery.
            // Leave requests made during the scan for the next pass.
            self.reconcile_requests
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&arr.id);
            match self.reconcile_one(&arr).await {
                Ok(true) => {
                    daily.retain(|id| *id != arr.id);
                    continue;
                }
                Ok(false) => {} // Unreadable paths were logged individually.
                Err(error) => {
                    tracing::warn!(arr = %arr.name, reason = %error, "skipped reconciling with the Arr library");
                }
            }
            failed.push(arr.id);
        }
        if !pending.is_empty() && daily.is_empty() {
            let now = now_ms().to_string();
            let key = infinidysk_health::BACKFILLED_KEY;
            let _writing = self.queue.db().write_permit().await;
            if let Err(error) = self.queue.db().write_config(&[(key, &now)], &[]).await {
                tracing::warn!(reason = %error, "could not record the Arr reconciliation");
                *daily = pending;
            }
        }
        failed
    }

    /// Asks the cleanup task to reconcile `instance` soon, so runs for it never overlap.
    pub(super) fn request_reconcile(&self, instance: Uuid) {
        self.reconcile_requests
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(instance);
        self.reconcile_wake.notify_one();
    }

    /// Waits for reconcile requests and takes them. Cancel safe.
    pub async fn requested_reconciles(&self) -> BTreeSet<Uuid> {
        loop {
            let pending = || {
                self.reconcile_requests
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
            };
            if pending().is_empty() {
                self.reconcile_wake.notified().await;
                continue;
            }
            // Coalesce webhook bursts from HolyArrs without dropping queued IDs on cancel.
            let holy = {
                let known = self.lock();
                pending().iter().any(|id| {
                    known
                        .get(id)
                        .is_some_and(|k| k.arr.profile == Profile::HolyArrs)
                })
            };
            if holy {
                tokio::time::sleep(super::COALESCE).await;
            }
            let taken = std::mem::take(&mut *pending());
            if !taken.is_empty() {
                return taken;
            }
        }
    }

    /// False when some pointers need a retry. Never mark a partial backfill complete.
    async fn reconcile_one(&self, arr: &Arr) -> Result<bool, String> {
        let discovery = self.lock().get(&arr.id).and_then(|k| k.error.clone());
        if let Some(error) = discovery {
            return Err(format!("its discovery failed: {error}"));
        }
        let db = self.queue.db();
        if arr.profile.link_only() {
            // ponytail: a league walk can miss events without a league. Only enable
            // removal once the API can enumerate the entire library.
            let settings = self.config.read().await.settings().clone();
            if settings.imports.library_dirs.is_empty() {
                return Ok(true);
            }
            let files = if arr.profile == Profile::HolyArrs {
                self.holy_inventory(arr, &settings).await?
            } else {
                inventory::link_candidates(&self.http, arr)
                    .await
                    .map_err(|e| e.to_string())?
            };
            let files = files
                .into_iter()
                .map(|f| File {
                    id: Some(f.id),
                    path: f.path,
                    source: None,
                })
                .collect::<Vec<_>>();
            let adoption = self.adopt_pointers(arr, &files, None, &[]).await?;
            return Ok(adoption.complete(arr));
        }
        // Read before the library, so files imported meanwhile are not taken for gone.
        let mut owners = db.owners(arr.id).await.map_err(|e| e.to_string())?;
        let categories = self.verified_categories(arr.id);
        if owners.is_empty() && categories.is_empty() {
            return Ok(true);
        }
        let Some(files) = inventory::files(&self.http, arr)
            .await
            .map_err(|e| e.to_string())?
        else {
            return Ok(true);
        };
        let moves = moved(&owners, &files);
        let backfill = !files.is_empty() && !categories.is_empty();
        let imports = if backfill || !moves.is_empty() {
            infinidysk_arr::all_imports(&self.http, arr)
                .await
                .map_err(|e| e.to_string())?
        } else {
            Vec::new()
        };
        let importers = importers(&imports);
        let jobs = move_jobs(db, arr.id, &owners, &moves)
            .await
            .map_err(|e| e.to_string())?;
        let (moves, kept) = follow(moves, &owners, &jobs, &importers);
        let mut followed = 0;
        for &(i, id) in &moves {
            // A skipped write leaves the owner as stored: changed since it was read,
            // or waiting for a library conversion to restore it.
            let _writing = db.write_permit().await;
            if db
                .refile_owner(arr.id, &owners[i], id)
                .await
                .map_err(|e| e.to_string())?
            {
                owners[i].file_id = Some(id);
                followed += 1;
            }
        }
        if followed > 0 {
            tracing::info!(arr = %arr.name, files = followed, "followed re-imported files to their new ids");
        }
        if kept > 0 {
            tracing::info!(
                arr = %arr.name,
                files = kept,
                "left files on their old ids; the Arr imported the file now at their path from another download"
            );
        }
        if backfill {
            let adopted = self
                .backfill_owners(arr, &categories, &owners, &files, &imports, &importers)
                .await?;
            if adopted > 0 {
                tracing::info!(arr = %arr.name, files = adopted, "recorded the owner of earlier imports");
            }
        }
        if !files.is_empty() && !self.adopt_linked(arr, &files).await?.complete(arr) {
            // The unreadable pointer might lead to an item whose file moved.
            return Ok(false);
        }
        // A pending owner still reserves its file and item during adoption.
        // Only the conversion can settle it, even if the rescan lists no file.
        owners.retain(|o| !o.remap_pending);
        if owners.is_empty() {
            return Ok(true);
        }
        if files.is_empty() {
            return Err("it listed no files".to_owned());
        }
        if !self.follow_links(arr, &mut owners, &files).await? {
            return Ok(false);
        }
        let mut gone = missing(&owners, &files);
        let Some(left) = self.left_behind(&gone).await? else {
            return Ok(false);
        };
        gone.retain(|o| !left.contains(&o.item));
        match judge(&owners, gone) {
            Verdict::Delete(gone) => {
                forget(db, arr, &gone).await.map_err(|e| e.to_string())?;
                self.set_held(arr.id, None).await
            }
            Verdict::Hold(gone) => {
                tracing::warn!(
                    arr = %arr.name,
                    files = gone.len(),
                    "the Arr library lacks many files we hold; waiting for confirmation on the Health page"
                );
                let held = HeldReconcile {
                    instance: arr.id,
                    name: arr.name.clone(),
                    at_ms: now_ms(),
                    owned: owners.iter().map(|o| o.item).collect::<BTreeSet<_>>().len() as u64,
                    files: gone
                        .into_iter()
                        .map(|o| HeldFile {
                            item: o.item.0,
                            file_id: o.file_id,
                            path: o.path,
                        })
                        .collect(),
                };
                self.set_held(arr.id, Some(held)).await
            }
        }?;
        Ok(true)
    }

    /// Corrects the `owners` that `files` does not list by id and path together, but whose
    /// items library links still lead to: the Arr moved the file, or gave its id to another one
    /// after it got a new or restored database. Returns whether those still missing are gone:
    /// not while a link, or a listed file no owner is known for, cannot be seen.
    async fn follow_links(
        &self,
        arr: &Arr,
        owners: &mut [ArrOwner],
        files: &[LibraryFile],
    ) -> Result<bool, String> {
        let listed: HashSet<(Option<i64>, &str)> =
            files.iter().map(|f| (Some(f.id), &*f.path)).collect();
        let fits = |o: &ArrOwner| listed.contains(&(o.file_id, &*o.path));
        if owners.iter().all(fits) {
            return Ok(true);
        }
        let db = self.queue.db();
        let settings = self.config.read().await.settings().clone();
        let dirs = &settings.imports.library_dirs;
        let paths: Vec<(usize, PathBuf)> = files
            .iter()
            .enumerate()
            .filter_map(|(i, f)| Some((i, library::local(dirs, &f.path)?)))
            .collect();
        if paths.is_empty() {
            return Ok(true);
        }
        let (linked, absent, unreadable) = self.read_links(&settings, paths, true, false).await?;
        let linked: HashMap<ItemId, usize> = linked.into_iter().map(|(i, id)| (id, i)).collect();
        let mut corrected = 0;
        for owner in owners.iter_mut().filter(|o| !fits(o)) {
            let Some(file) = linked.get(&owner.item).map(|i| &files[*i]) else {
                continue;
            };
            let _writing = db.write_permit().await;
            if db
                .refit_owner(arr.id, owner, file.id, &file.path)
                .await
                .map_err(|e| e.to_string())?
            {
                corrected += 1;
            }
            // One that changed since it was read is not missing either.
            (owner.file_id, owner.path) = (Some(file.id), file.path.clone());
        }
        if corrected > 0 {
            tracing::info!(arr = %arr.name, files = corrected, "followed library links to files the Arr lists differently now");
        }
        if missing(owners, files).is_empty() {
            return Ok(true);
        }
        if unreadable > 0 {
            return Ok(false);
        }
        let known = db.owners(arr.id).await.map_err(|e| e.to_string())?;
        let known: HashSet<(Option<i64>, &str)> =
            known.iter().map(|o| (o.file_id, &*o.path)).collect();
        let unknown = |(i, _): &&(usize, PathBuf)| {
            let file = &files[*i];
            !known.contains(&(Some(file.id), &*file.path))
        };
        if let Some((_, local)) = absent.iter().find(unknown) {
            tracing::warn!(arr = %arr.name, path = %local.display(), "kept files the Arr no longer lists; one it lists is missing here");
            return Ok(false);
        }
        Ok(true)
    }

    /// Those of `gone` that the link at their own library path still leads to: an Arr can let
    /// go of a title and leave its files there. `None` while one of the links cannot be read.
    async fn left_behind(&self, gone: &[ArrOwner]) -> Result<Option<HashSet<ItemId>>, String> {
        let settings = self.config.read().await.settings().clone();
        let dirs = &settings.imports.library_dirs;
        let own = |(i, o): (usize, &ArrOwner)| Some((i, library::local(dirs, &o.path)?));
        let paths: Vec<(usize, PathBuf)> = gone.iter().enumerate().filter_map(own).collect();
        if paths.is_empty() {
            return Ok(Some(HashSet::new()));
        }
        let (linked, _, unreadable) = self.read_links(&settings, paths, true, false).await?;
        let linked = linked.into_iter().filter(|(i, id)| gone[*i].item == *id);
        Ok((unreadable == 0).then(|| linked.map(|(_, id)| id).collect()))
    }

    /// Records `arr` as the owner of library files it imported from us before owners were
    /// recorded, or whose webhook we missed, from its import history; returns how many.
    /// The item's job must be the download imported, unless the item predates job
    /// records; a file the history shows another download imported is not adopted.
    /// ponytail: files renamed since import are skipped; following the
    /// history's rename events would adopt them too.
    async fn backfill_owners(
        &self,
        arr: &Arr,
        categories: &[String],
        owners: &[ArrOwner],
        files: &[LibraryFile],
        imports: &[Import],
        importers: &HashMap<i64, Vec<&str>>,
    ) -> Result<usize, String> {
        let db = self.queue.db();
        let mut owned_items: HashSet<ItemId> = owners.iter().map(|o| o.item).collect();
        let mut owned_files = reserved_ids(owners, files);
        let mut adopted = 0;
        for (import, file_id, job) in adoptable(imports, files, importers) {
            if owned_files.contains(&file_id) {
                continue;
            }
            for (dir, path) in content_paths(&import.dropped, categories) {
                let Some(item) = item_at(db, &path).await.map_err(|e| e.to_string())? else {
                    continue;
                };
                let made_by = db.job_at(&dir).await.map_err(|e| e.to_string())?;
                if owned_items.contains(&item.id) || made_by.is_some_and(|(id, _)| Some(id) != job)
                {
                    break;
                }
                let _writing = db.write_permit().await;
                if db
                    .adopt_owner(arr.id, item.id, file_id, &import.imported, job)
                    .await
                    .map_err(|e| e.to_string())?
                {
                    owned_items.insert(item.id);
                    owned_files.insert(file_id);
                    adopted += 1;
                }
                break;
            }
        }
        Ok(adopted)
    }

    async fn holy_inventory(
        &self,
        arr: &Arr,
        settings: &crate::config::Settings,
    ) -> Result<Vec<LibraryFile>, String> {
        let roots = infinidysk_arr::library::root_folders(&self.http, arr)
            .await
            .map_err(|e| e.to_string())?;
        for root in &roots {
            if mapped(&settings.imports.library_dirs, root)?.is_none() {
                tracing::warn!(
                    arr = %arr.name,
                    %root,
                    reason = "no library mapping",
                    "skipped a HolyArrs library folder"
                );
            }
        }
        let files = inventory::link_candidates(&self.http, arr)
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

    /// A link proves which item is at a path, including after a rename or upgrade.
    /// For a webhook it must also belong to the reported job. Never call it with a write
    /// permit: it takes one around each write, and waits for `link_lock` first.
    pub(super) async fn adopt_pointers(
        &self,
        arr: &Arr,
        files: &[File],
        job: Option<JobId>,
        replaced: &[File],
    ) -> Result<Adoption, String> {
        let _guard = self.link_lock.lock().await;
        let settings = self.config.read().await.settings().clone();
        let holy = arr.profile == Profile::HolyArrs;
        let candidates = if holy {
            let mut list = Vec::new();
            for (i, f) in files.iter().enumerate() {
                if let Some(local) = mapped(&settings.imports.library_dirs, &f.path)? {
                    list.push((i, local));
                }
            }
            list
        } else {
            files
                .iter()
                .enumerate()
                .filter_map(|(i, f)| {
                    Some((i, library::local(&settings.imports.library_dirs, &f.path)?))
                })
                .collect::<Vec<_>>()
        };
        if candidates.is_empty() {
            return Ok(Adoption::default());
        }
        let db = self.queue.db();
        let (linked, _, unreadable) = self
            .read_links(&settings, candidates, job.is_none(), holy)
            .await?;
        // Re-read the pointers on every pass, but avoid writing the whole library daily.
        let mut current = HashMap::new();
        if job.is_none() {
            for owner in db.owners(arr.id).await.map_err(|e| e.to_string())? {
                current.insert(owner.item, owner);
            }
        }
        // Deduplicate owned items once an owner is confirmed so repeated paths do not
        // overwrite the recorded owner path, while allowing per-path holds when another
        // Arr owns the item.
        let mut owned = HashSet::new();
        let mut recorded = 0;
        for (i, id) in linked {
            let file = &files[i];
            if owned.contains(&id) {
                continue;
            }
            if current
                .get(&id)
                .is_some_and(|o| o.file_id == file.id && o.path == file.path)
            {
                owned.insert(id);
                continue;
            }
            let Some(item) = db.item(id).await.map_err(|e| e.to_string())? else {
                continue;
            };
            if holy
                && let Some(folder) = item
                    .path
                    .strip_prefix("/content/")
                    .and_then(|p| p.split_once('/'))
                    .map(|(f, _)| f)
                && self.lock().get(&arr.id).is_some_and(|k| {
                    k.owns_folder(arr, &settings.sab, folder)
                        == infinidysk_health::CategoryMatch::Other
                })
            {
                tracing::warn!(
                    arr = %arr.name,
                    reason = "the category is not in the verified SAB clients",
                    "found a HolyArrs link outside the configured categories"
                );
            }
            let _writing = db.write_permit().await;
            if db
                .record_link_owner(arr.id, &item, file.id, &file.path, job)
                .await
                .map_err(|e| e.to_string())?
            {
                owned.insert(id);
                recorded += 1;
            }
        }
        if recorded > 0 && unreadable == 0 {
            // A late upgrade may name a path that has since been reused. The
            // same-path case was settled with the insert. Never delete the item.
            for old in replaced {
                if files.iter().any(|f| f.path == old.path) {
                    continue;
                }
                let Some(local) = library::local(&settings.imports.library_dirs, &old.path) else {
                    continue;
                };
                match tokio::fs::symlink_metadata(&local).await {
                    // An unmounted or moved library root also answers `NotFound`.
                    Err(e)
                        if e.kind() == std::io::ErrorKind::NotFound
                            && !root_populated(&settings.imports.library_dirs, &local).await =>
                    {
                        tracing::warn!(path = %local.display(), "kept the owner of a previous library path in an unavailable library folder");
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        let _writing = db.write_permit().await;
                        db.forget_owners(arr.id, &OwnedFile::Path(old.path.clone()))
                            .await
                            .map_err(|e| e.to_string())?;
                    }
                    Err(reason) => {
                        tracing::warn!(path = %local.display(), %reason, "kept the owner of an unreadable previous library path");
                    }
                    Ok(_) => {}
                }
            }
        }
        Ok(Adoption {
            recorded,
            unreadable,
        })
    }

    /// The items that `candidates` lead to, those of them that are missing, and how many paths
    /// or library folders could not be read.
    async fn read_links(
        &self,
        settings: &crate::config::Settings,
        candidates: Vec<(usize, PathBuf)>,
        check_dirs: bool,
        permanent: bool,
    ) -> Result<(Vec<(usize, ItemId)>, Vec<(usize, PathBuf)>, usize), String> {
        let resolver = library::PointerResolver::load(self.queue.db(), settings).await?;
        let dirs = settings.imports.library_dirs.clone();
        tokio::task::spawn_blocking(move || {
            let roots: Vec<PathBuf> = dirs.iter().map(|d| PathBuf::from(&d.path)).collect();
            let mut failed_dirs = Vec::new();
            if check_dirs {
                // An empty folder of another Arr says nothing about this one.
                let used = |d: &&crate::config::LibraryDir| {
                    let mut paths = candidates.iter().map(|(_, local)| local);
                    paths.any(|local| local.starts_with(&d.path))
                };
                for d in dirs.iter().filter(used) {
                    let reason = match std::fs::read_dir(&d.path)
                        .and_then(|mut entries| entries.next().transpose())
                    {
                        Ok(Some(_)) => continue,
                        Ok(None) => "folder is empty".to_owned(),
                        Err(error) => error.to_string(),
                    };
                    // A known pointer can still be readable when listing the folder is denied.
                    failed_dirs.push((&d.path, reason, 0_usize));
                }
            }
            let mut unreadable = failed_dirs.len();
            let (mut linked, mut absent) = (Vec::new(), Vec::new());
            for (i, local) in candidates {
                let result = if permanent {
                    resolver.permanent(&roots, &local)
                } else {
                    resolver.pointed(&local)
                };
                match result {
                    Ok(Some(id)) => linked.push((i, id)),
                    Ok(None) => {}
                    Err(e) if !permanent && e.kind() == std::io::ErrorKind::NotFound => {
                        absent.push((i, local));
                    }
                    Err(reason) => {
                        unreadable += 1;
                        if let Some((_, _, count)) = failed_dirs
                            .iter_mut()
                            .find(|(dir, ..)| local.starts_with(dir))
                        {
                            *count += 1;
                        } else {
                            tracing::warn!(path = %local.display(), %reason, "skipped an unreadable library pointer");
                        }
                    }
                }
            }
            for (path, reason, unreadable_pointers) in failed_dirs {
                tracing::warn!(%path, %reason, unreadable_pointers, "could not confirm the library folder is populated");
            }
            (linked, absent, unreadable)
        })
        .await
        .map_err(|e| e.to_string())
    }

    /// Records `arr` as the owner of files with no download record that a library link or
    /// STRM it lists points at, such as files carried over from another install; reports
    /// the recorded and unreadable counts. An unreadable or empty library folder that
    /// holds one of them keeps the scan incomplete while the other folders can still
    /// contribute.
    async fn adopt_linked(&self, arr: &Arr, files: &[LibraryFile]) -> Result<Adoption, String> {
        let settings = self.config.read().await.settings().clone();
        if settings.imports.library_dirs.is_empty() {
            return Ok(Adoption::default());
        }
        let db = self.queue.db();
        let owners = db.owners(arr.id).await.map_err(|e| e.to_string())?;
        let owned_files = reserved_ids(&owners, files);
        let owned_paths: HashSet<&str> = owners.iter().map(|o| o.path.as_str()).collect();
        let mut owned_items: HashSet<ItemId> = owners.iter().map(|o| o.item).collect();
        let candidates: Vec<(usize, PathBuf)> = files
            .iter()
            .enumerate()
            .filter(|(_, f)| !owned_files.contains(&f.id) && !owned_paths.contains(f.path.as_str()))
            .filter_map(|(i, f)| {
                Some((i, library::local(&settings.imports.library_dirs, &f.path)?))
            })
            .collect();
        if candidates.is_empty() {
            return Ok(Adoption::default());
        }
        let (linked, _, unreadable) = self.read_links(&settings, candidates, true, false).await?;
        let mut adopted = 0;
        for (i, id) in linked {
            if owned_items.contains(&id) {
                continue;
            }
            let Some(item) = db.item(id).await.map_err(|e| e.to_string())? else {
                continue;
            };
            if item.kind == ItemKind::Directory || !item.path.starts_with("/content/") {
                continue;
            }
            // Files with a download record are adopted through import history.
            let job_dir: String = item.path.split_inclusive('/').take(4).collect();
            let job_dir = job_dir.trim_end_matches('/');
            if db
                .job_at(job_dir)
                .await
                .map_err(|e| e.to_string())?
                .is_some()
                || !db
                    .owner_jobs(id)
                    .await
                    .map_err(|e| e.to_string())?
                    .is_empty()
            {
                continue;
            }
            let file = &files[i];
            let _writing = db.write_permit().await;
            if db
                .adopt_owner(arr.id, id, file.id, &file.path, None)
                .await
                .map_err(|e| e.to_string())?
            {
                owned_items.insert(id);
                adopted += 1;
            }
        }
        Ok(Adoption {
            recorded: adopted,
            unreadable,
        })
    }

    /// Lowercased categories of `instance`'s SAB clients that are us.
    fn verified_categories(&self, instance: Uuid) -> Vec<String> {
        self.lock().get(&instance).map_or_else(Vec::new, |k| {
            k.clients
                .iter()
                .filter(|c| c.binding == ArrBinding::Verified)
                .flat_map(|c| c.categories.iter().map(|(c, _)| c.to_lowercase()))
                .collect()
        })
    }

    /// The whole library; `None` when there is none to compare against.
    async fn library(&self, arr: &Arr) -> Result<Option<Vec<LibraryFile>>, String> {
        match inventory::files(&self.http, arr).await {
            Ok(Some(files)) if files.is_empty() => Err("it listed no files".to_owned()),
            Ok(files) => Ok(files),
            Err(error) => Err(error.to_string()),
        }
    }

    /// Runs held for the user, oldest first.
    pub async fn held(&self) -> Vec<HeldReconcile> {
        match self.queue.db().config().await {
            Ok(config) => config
                .into_iter()
                .find(|(k, _)| k == HELD_KEY)
                .and_then(|(_, v)| serde_json::from_str(&v).ok())
                .unwrap_or_default(),
            Err(error) => {
                tracing::warn!(reason = %error, "reading held reconciliations failed");
                Vec::new()
            }
        }
    }

    /// Deletes the reviewed files of a held run that the Arr still lacks, that no library
    /// link leads to and whose ownership is unchanged. `Ok(None)` when nothing is held for
    /// `instance` at `at_ms`.
    pub async fn confirm_held(&self, instance: Uuid, at_ms: i64) -> Result<Option<usize>, String> {
        let Some(held) = self
            .held()
            .await
            .into_iter()
            .find(|h| h.instance == instance && h.at_ms == at_ms)
        else {
            return Ok(None);
        };
        let arr = self
            .lock()
            .get(&instance)
            .map(|k| k.arr.clone())
            .ok_or("the instance is not enabled")?;
        let Some(files) = self.library(&arr).await? else {
            return Err("its profile cannot list library files".to_owned());
        };
        let unreadable = "a file of its library cannot be read here";
        let mut reviewed: Vec<ArrOwner> = held.files.iter().map(ArrOwner::from).collect();
        if !self.follow_links(&arr, &mut reviewed, &files).await? {
            return Err(unreadable.to_owned());
        }
        let mut gone = missing(&reviewed, &files);
        let left = self.left_behind(&gone).await?.ok_or(unreadable)?;
        gone.retain(|o| !left.contains(&o.item));
        let deleted = forget(self.queue.db(), &arr, &gone)
            .await
            .map_err(|e| e.to_string())?;
        self.drop_held(instance, at_ms).await?;
        Ok(Some(deleted))
    }

    /// Forgets a held run without deleting anything.
    pub async fn drop_held(&self, instance: Uuid, at_ms: i64) -> Result<(), String> {
        let _guard = self.held_lock.lock().await;
        let mut held = self.held().await;
        held.retain(|h| !(h.instance == instance && h.at_ms == at_ms));
        self.write_held(&held).await
    }

    async fn set_held(&self, instance: Uuid, run: Option<HeldReconcile>) -> Result<(), String> {
        let _guard = self.held_lock.lock().await;
        let mut held = self.held().await;
        held.retain(|h| h.instance != instance);
        held.extend(run);
        self.write_held(&held).await
    }

    async fn write_held(&self, held: &[HeldReconcile]) -> Result<(), String> {
        let db = self.queue.db();
        let _writing = db.write_permit().await;
        let result = if held.is_empty() {
            db.write_config(&[], &[HELD_KEY]).await
        } else {
            let json = serde_json::to_string(held).map_err(|e| e.to_string())?;
            db.write_config(&[(HELD_KEY, &json)], &[]).await
        };
        result.map_err(|e| e.to_string())
    }
}

/// A `HolyArrs` path must match at most one configured library mapping.
fn mapped(dirs: &[crate::config::LibraryDir], path: &str) -> Result<Option<PathBuf>, String> {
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

/// Where `dropped`, a file under the Arr's completed-downloads folder wherever it
/// mounted us, may be in our tree, as `(job dir, file)` paths: one guess per segment
/// naming one of `categories` with a job and file below it, nearest the file first.
fn content_paths(dropped: &str, categories: &[String]) -> Vec<(String, String)> {
    let parts: Vec<&str> = dropped
        .split(['/', '\\'])
        .filter(|s| !s.is_empty())
        .collect();
    (0..parts.len().saturating_sub(2))
        .rev()
        .filter(|&i| categories.iter().any(|c| c.eq_ignore_ascii_case(parts[i])))
        .map(|i| {
            (
                format!("/content/{}/{}", parts[i], parts[i + 1]),
                format!("/content/{}", parts[i..].join("/")),
            )
        })
        .collect()
}

/// Forgets `arr`'s `gone` files and deletes the items nobody owns anymore; returns how
/// many items went.
async fn forget(db: &Db, arr: &Arr, gone: &[ArrOwner]) -> Result<usize, infinidysk_db::Error> {
    let mut deleted = 0;
    for owner in gone {
        let _writing = db.write_permit().await;
        if let Some(item) = db.forget_owner(arr.id, owner).await?
            && db.delete_unowned(item).await?
        {
            tracing::info!(arr = %arr.name, item = %item, "deleted a file its Arr no longer has");
            deleted += 1;
        }
    }
    Ok(deleted)
}

/// Whether the library folder holding `local` lists at least one entry. Only then
/// does a missing path mean the pointer was removed.
async fn root_populated(dirs: &[crate::config::LibraryDir], local: &std::path::Path) -> bool {
    let Some(root) = dirs.iter().find(|d| local.starts_with(&d.path)) else {
        return false;
    };
    match tokio::fs::read_dir(&root.path).await {
        Ok(mut entries) => matches!(entries.next_entry().await, Ok(Some(_))),
        Err(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn owner(n: i64) -> ArrOwner {
        ArrOwner {
            item: ItemId::new(),
            file_id: Some(n),
            path: format!("/lib/{n}.mkv"),
            remap_pending: false,
        }
    }

    fn file(n: i64) -> LibraryFile {
        LibraryFile {
            id: n,
            path: format!("/lib/{n}.mkv"),
        }
    }

    #[tokio::test]
    async fn a_missing_path_counts_only_in_a_populated_library_folder() {
        let root = std::env::temp_dir().join(format!("infinidysk-root-{}", ItemId::new()));
        let dirs = [crate::config::LibraryDir {
            path: root.display().to_string(),
            arr_path: "/tv".to_owned(),
        }];
        let local = root.join("show/a.mkv");
        // An unmounted root: the folder is gone.
        assert!(!root_populated(&dirs, &local).await);
        // An empty mount point.
        std::fs::create_dir(&root).unwrap();
        assert!(!root_populated(&dirs, &local).await);
        std::fs::create_dir(root.join("show")).unwrap();
        assert!(root_populated(&dirs, &local).await);
        // A path outside every library folder is never taken for removed.
        assert!(!root_populated(&dirs, std::path::Path::new("/elsewhere/a.mkv")).await);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn holds_runs_over_five_percent() {
        let owners: Vec<ArrOwner> = (0..20).map(owner).collect();
        let present: Vec<LibraryFile> = (1..20).map(file).collect();
        assert_eq!(
            judge(&owners, missing(&owners, &present)),
            Verdict::Delete(vec![owners[0].clone()]),
            "one in twenty is allowed"
        );
        assert!(matches!(
            judge(&owners[..19], missing(&owners[..19], &present[..18])),
            Verdict::Hold(_)
        ));
        let by_path = ArrOwner {
            file_id: None,
            ..owner(5)
        };
        assert_eq!(missing(&[by_path], &present), [], "matched by path");
    }

    #[test]
    fn a_reassigned_file_takes_the_id_now_at_its_path_once() {
        let cleared = |n: i64| ArrOwner {
            file_id: None,
            ..owner(n)
        };
        // Owner 2 holds id 2; a second owner at owner 3's path must not take id 10 again.
        let owners = [cleared(1), owner(2), cleared(3), cleared(3), cleared(4)];
        let library = [
            LibraryFile { id: 2, ..file(1) },
            file(2),
            LibraryFile { id: 10, ..file(3) },
        ];
        let moves = reassigned(&owners, &library);
        assert_eq!(moves, [(2, 10), (3, 10)]);
        assert_eq!(
            follow(moves, &owners, &HashMap::new(), &HashMap::new()),
            (vec![(2, 10)], 0)
        );
    }

    #[test]
    fn an_owner_the_history_rules_out_leaves_the_id_to_the_next() {
        let job = JobId(Uuid::new_v4());
        let cleared = || ArrOwner {
            file_id: None,
            ..owner(3)
        };
        // Both owners are at the path of file 10; the history says owner 1's download
        // imported it, so owner 0 (no recorded download) must not block owner 1.
        let owners = [cleared(), cleared()];
        let library = [LibraryFile { id: 10, ..file(3) }];
        let jobs = HashMap::from([(owners[1].item, job)]);
        let history = [Import {
            download_id: job.0.to_string(),
            dropped: "/dl/a.mkv".to_owned(),
            imported: "/lib/3.mkv".to_owned(),
            file_id: Some(10),
        }];
        assert_eq!(
            follow(
                reassigned(&owners, &library),
                &owners,
                &jobs,
                &importers(&history)
            ),
            (vec![(1, 10)], 1)
        );
    }

    #[test]
    fn a_moved_file_never_takes_an_id_another_owner_holds() {
        let cleared = ArrOwner {
            file_id: None,
            ..owner(1)
        };
        // Owner 2 still holds id 10, now at owner 1's path after a missed rename.
        let held = ArrOwner {
            file_id: Some(10),
            ..owner(2)
        };
        let gone = owner(3);
        let library = [
            LibraryFile { id: 10, ..file(1) },
            LibraryFile { id: 11, ..file(3) },
        ];
        let owners = [cleared, held, gone.clone(), gone];
        let moves = moved(&owners, &library);
        assert_eq!(moves, [(2, 11), (3, 11)]);
        assert_eq!(
            follow(moves, &owners, &HashMap::new(), &HashMap::new()),
            (vec![(2, 11)], 0)
        );
    }

    #[test]
    fn follows_a_reimported_file_to_its_new_id() {
        let cleared = ArrOwner {
            file_id: None,
            ..owner(3)
        };
        let pending = ArrOwner {
            remap_pending: true,
            ..owner(4)
        };
        // A stale owner at the same path must not claim the pending rescan ID.
        let owners = [owner(1), owner(2), cleared, pending, owner(4)];
        let library = [
            file(1),
            LibraryFile { id: 9, ..file(2) },
            LibraryFile { id: 10, ..file(3) },
            LibraryFile { id: 11, ..file(4) },
        ];
        assert_eq!(missing(&owners, &library), []);
        assert_eq!(moved(&owners, &library), [(1, 9), (2, 10)]);
    }

    #[test]
    fn a_file_another_download_imported_is_not_ours() {
        let (ours, theirs) = (JobId(Uuid::new_v4()), JobId(Uuid::new_v4()));
        let import = |download: &str, file| Import {
            download_id: download.to_owned(),
            dropped: "/dl/a.mkv".to_owned(),
            imported: "/lib/a.mkv".to_owned(),
            file_id: file,
        };
        let history = [
            import(&theirs.to_string(), Some(9)),
            import(&ours.to_string().to_uppercase(), Some(7)),
            import("", Some(5)),
            import("SABnzbd_nzo_x", Some(4)),
            import(&theirs.to_string(), None),
        ];
        let by_file = importers(&history);
        assert!(imported_elsewhere(&by_file, 9, Some(ours)));
        assert!(!imported_elsewhere(&by_file, 9, Some(theirs)));
        assert!(
            !imported_elsewhere(&by_file, 7, Some(ours)),
            "ids match ignoring case"
        );
        assert!(
            !imported_elsewhere(&by_file, 5, Some(ours)),
            "no download id, no proof"
        );
        assert!(
            imported_elsewhere(&by_file, 4, Some(ours)),
            "not one of our downloads"
        );
        assert!(
            imported_elsewhere(&by_file, 9, None),
            "an owner with no job"
        );
        assert!(
            !imported_elsewhere(&by_file, 8, None),
            "no record of the file"
        );
        // Records of other files, such as the rest of a pack, do not count.
        assert!(!imported_elsewhere(&by_file, 8, Some(ours)));
    }

    /// Our item at `/lib/2.mkv` was file 2; the Arr now holds file 9 there.
    #[test]
    fn a_newer_file_from_another_download_stays_unclaimed() {
        let (ours, theirs) = (JobId(Uuid::new_v4()), JobId(Uuid::new_v4()));
        let owners = [owner(1), owner(2)];
        let library = [file(1), LibraryFile { id: 9, ..file(2) }];
        let jobs = HashMap::from([(owners[1].item, ours)]);
        let import = |job: JobId, file| Import {
            download_id: job.to_string(),
            dropped: "/dl/tv/job/2.mkv".to_owned(),
            imported: "/lib/2.mkv".to_owned(),
            file_id: Some(file),
        };
        let follows = |jobs: &HashMap<ItemId, JobId>, history: &[Import]| {
            follow(moved(&owners, &library), &owners, jobs, &importers(history))
        };
        let adopts = |history: &[Import]| {
            adoptable(history, &library, &importers(history))
                .into_iter()
                .map(|(i, file, _)| (i.download_id.clone(), file))
                .collect::<Vec<_>>()
        };

        let replaced = [import(theirs, 9), import(ours, 2)];
        assert_eq!(
            follows(&jobs, &replaced),
            (vec![], 1),
            "the owner keeps file 2"
        );
        assert_eq!(
            follows(&HashMap::new(), &replaced),
            (vec![], 1),
            "an owner with no job"
        );
        assert_eq!(
            adopts(&replaced),
            [(theirs.to_string(), 9)],
            "our older import does not claim file 9"
        );

        let rescanned = [import(ours, 2)];
        assert_eq!(
            follows(&jobs, &rescanned),
            (vec![(1, 9)], 0),
            "a rescan is followed"
        );
        assert_eq!(adopts(&rescanned), [(ours.to_string(), 9)]);
    }

    #[test]
    fn maps_dropped_paths_into_content_nearest_the_file_first() {
        let cats = ["movies".to_owned()];
        assert_eq!(
            content_paths("/movies/completed-symlinks/Movies/Job/a/b.mkv", &cats),
            [
                (
                    "/content/Movies/Job".to_owned(),
                    "/content/Movies/Job/a/b.mkv".to_owned()
                ),
                (
                    "/content/movies/completed-symlinks".to_owned(),
                    "/content/movies/completed-symlinks/Movies/Job/a/b.mkv".to_owned()
                ),
            ]
        );
        assert_eq!(content_paths("Z:\\movies\\Job\\b.mkv", &cats).len(), 1);
        assert_eq!(
            content_paths("/data/movies/b.mkv", &cats),
            [],
            "no job folder"
        );
    }

    #[tokio::test]
    async fn adopt_linked_claims_pre_sweep_and_post_sweep_altmount_pointers_with_no_deletions() {
        check_imported_pointers(false).await;
    }

    #[tokio::test]
    async fn decypharr_adoption_resolves_old_aliases_and_native_links_without_deletion() {
        check_imported_pointers(true).await;
    }

    async fn check_imported_pointers(decypharr: bool) {
        use std::os::unix::fs::symlink;
        use std::sync::Arc;

        use infinidysk_arr::Profile;
        use infinidysk_db::{HealthStatus, Item};
        use infinidysk_nntp::Client;
        use infinidysk_queue::Queue;
        use tokio::sync::RwLock;

        use crate::arr::Probes;
        use crate::config::{ConfigStore, LibraryDir, Settings};
        use crate::upgrade::{
            ALTMOUNT_PATHS_KEY, ALTMOUNT_STRM_KEY, ALTMOUNT_STRM_VERSION, AltmountPaths,
            AltmountStrm,
        };

        struct TempDir(PathBuf);
        impl Drop for TempDir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        let tmp = TempDir(
            std::env::temp_dir().join(format!("infinidysk-reconcile-am-{}", ItemId::new())),
        );
        let lib = tmp.0.join("lib");
        let mount = tmp.0.join("mnt");
        let old_mount = tmp.0.join("old-mnt");
        std::fs::create_dir_all(lib.join("100")).unwrap();
        std::fs::create_dir_all(mount.join(".ids")).unwrap();
        std::fs::create_dir_all(&old_mount).unwrap();

        let db = Db::connect("sqlite::memory:").await.unwrap();
        let content = db.item(ItemId::CONTENT).await.unwrap().unwrap();
        let prefix = if decypharr { "__all__" } else { "complete/tv" };
        let pre_link = Item::child(&content, "1.mkv", ItemKind::NzbFile).unwrap();
        let pre_strm = Item::child(&content, "2.mkv", ItemKind::NzbFile).unwrap();
        let post_link = Item::child(&content, "3.mkv", ItemKind::NzbFile).unwrap();
        db.import_items_with_legacy_paths(
            &[
                (pre_link.clone(), HealthStatus::default()),
                (pre_strm.clone(), HealthStatus::default()),
                (post_link.clone(), HealthStatus::default()),
            ],
            &[],
            &[
                (format!("{prefix}/100/1.mkv"), pre_link.id),
                (format!("{prefix}/100/2.mkv"), pre_strm.id),
                (format!("{prefix}/100/3.mkv"), post_link.id),
            ],
        )
        .await
        .unwrap();

        let download_key = "1111111111111111111111111111111111111111111111111111111111111111";
        let verifier = infinidysk_webdav::altmount_download_key_verifier(download_key);
        let paths_json = serde_json::to_string(&AltmountPaths {
            mount_dir: old_mount.display().to_string(),
            uses: 0,
            last_used_ms: None,
        })
        .unwrap();
        let strm_json = serde_json::to_string(&AltmountStrm {
            decypharr_export: None,
            version: ALTMOUNT_STRM_VERSION,
            origin: "http://altmount:8080".to_owned(),
            key_hashes: vec![verifier],
            uses: 0,
            last_used_ms: None,
        })
        .unwrap();
        if decypharr {
            db.write_config(&[(crate::upgrade::DECYPHARR_PATHS_KEY, &paths_json)], &[])
                .await
                .unwrap();
        } else {
            db.write_config(
                &[
                    (ALTMOUNT_PATHS_KEY, &paths_json),
                    (ALTMOUNT_STRM_KEY, &strm_json),
                ],
                &[],
            )
            .await
            .unwrap();
        }

        let mut store = ConfigStore::load_in(
            db.clone(),
            std::iter::empty(),
            tmp.0.join("cache").display().to_string(),
        )
        .await
        .unwrap();
        let mut settings = Settings::default();
        settings.mount.dir = mount.display().to_string();
        settings.imports.library_dirs = vec![LibraryDir {
            path: lib.display().to_string(),
            arr_path: "/tv".to_owned(),
        }];
        settings.imports.library_dirs.push(LibraryDir {
            path: tmp.0.join("offline").display().to_string(),
            arr_path: "/offline".to_owned(),
        });
        store.save(settings).await.unwrap();

        symlink(
            old_mount.join(prefix).join("100/1.mkv"),
            lib.join("100/1.mkv"),
        )
        .unwrap();
        if decypharr {
            symlink(old_mount.join("nzbs/100/2.mkv"), lib.join("100/2.mkv")).unwrap();
        } else {
            std::fs::write(
                lib.join("100/2.strm"),
                format!(
                    "http://altmount:8080/api/files/stream?path=/complete/tv/100/2.mkv&download_key={download_key}"
                ),
            )
            .unwrap();
        }
        symlink(
            format!("{}/{}", mount.display(), post_link.id.ids_path()),
            lib.join("100/3.mkv"),
        )
        .unwrap();

        let client = Arc::new(Client::new(Vec::new()));
        let queue = Arc::new(Queue::new(db.clone(), client));
        let discovery = Discovery::new(
            Arc::new(RwLock::new(store)),
            Arc::new(Probes::default()),
            queue,
        )
        .unwrap();
        let arr = Arr {
            id: Uuid::now_v7(),
            name: "Sonarr".to_owned(),
            profile: Profile::Sonarr,
            url: "http://127.0.0.1:8989".to_owned(),
            api_key: "key".to_owned(),
        };
        // A regular file as a parent gives ENOTDIR even when tests run as root.
        std::fs::write(lib.join("blocked"), []).unwrap();
        let files = vec![
            LibraryFile {
                id: 10,
                path: "/tv/blocked/a.mkv".to_owned(),
            },
            LibraryFile {
                id: 11,
                path: "/tv/100/1.mkv".to_owned(),
            },
            LibraryFile {
                id: 12,
                path: if decypharr {
                    "/tv/100/2.mkv"
                } else {
                    "/tv/100/2.strm"
                }
                .to_owned(),
            },
            LibraryFile {
                id: 13,
                path: "/tv/100/3.mkv".to_owned(),
            },
            LibraryFile {
                id: 14,
                path: "/offline/a.mkv".to_owned(),
            },
        ];

        let adopted = discovery.adopt_linked(&arr, &files).await.unwrap();
        assert_eq!((adopted.recorded, adopted.unreadable), (3, 2));
        let owners = db.owners(arr.id).await.unwrap();
        assert_eq!(owners.len(), 3);
        // Every item still exists (zero deletions).
        for id in [pre_link.id, pre_strm.id, post_link.id] {
            assert!(db.item(id).await.unwrap().is_some());
            assert!(owners.iter().any(|o| o.item == id));
        }
    }
}
