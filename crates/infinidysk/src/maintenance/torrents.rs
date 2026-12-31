//! Remove unused torrent files: hosted files that an Arr had and let go, and that nothing
//! else uses. It removes them here only; nothing at the debrid service is ever deleted.
//!
//! A run does two things:
//!
//! 1. It closes imports that will not come. A download client's entry can go before its last
//!    member is imported, and no event says that it never will be. So a file that waits for an
//!    import for a day after its torrent left the client is closed as unowned, once the
//!    Arr's whole queue and history do not name it, no library pointer leads to it and nobody
//!    reads it. That can be undone: a late import takes the file back.
//! 2. It removes files. One goes when no Arr owns or awaits it, no list or hold names it, no
//!    pointer in the library folders leads to it and no reader has it open, and only when two
//!    runs at least 20 hours apart found it so. For that the library folders have to cover
//!    every root folder of every enabled Arr and be readable. Without it every file stays, and
//!    the report says which folder is missing.
//!
//! A file no Arr ever had is for a person to decide about: a run lists it, and only a
//! confirmed report removes it. A download that many Arr files lost at once needs no hold
//! here, because the daily Arr reconciliation already waits for a person then.

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use infinidysk_arr::Arr;
use infinidysk_core::{ItemId, JobId, media};
use infinidysk_db::now_ms;
use infinidysk_db::torrents::{HandoffState, SettledFile, TorrentFile, TorrentJob};
use tokio_util::sync::CancellationToken;
use tracing::info;
use uuid::Uuid;

use super::pointers::Pointers;
use super::unlinked::{MIN_POINTERS, UNLINKED_EXPIRE_MS, UNLINKED_GRACE_MS};
use super::{Maintenance, MaintenanceFile, MaintenanceReport, NO_LIBRARY, Order, Stop, TARGET};
use crate::config::Settings;

/// How long after its torrent left the client an import can still come.
const IMPORT_GRACE_MS: i64 = 24 * 60 * 60 * 1000;
/// Files read from the database at once.
const PAGE: i64 = 500;
/// The library folders the last run that removed or noted anything walked.
const FOLDERS_KEY: &str = "maintenance.torrent_library_dirs";

/// What an Arr still has to do with torrents.
struct ArrWork {
    /// Torrents in its queue, by info hash in lower case.
    queued: HashSet<String>,
    /// The torrent and the file name of everything it ever imported.
    imported: HashSet<(String, String)>,
}

/// What a member and the path an Arr imported it from have in common: the file name,
/// without the extension of a media file or of the STRM file handed off for it.
fn base(path: &str) -> String {
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    let name = infinidysk_core::name::fold(name);
    let name = name.strip_suffix(".strm").unwrap_or(&name);
    let stem = name.rsplit_once('.').filter(|_| media::is_analyzable(name));
    stem.map_or(name, |(stem, _)| stem).to_owned()
}

impl Maintenance {
    /// See the [module](self).
    pub(super) async fn remove_unused_torrents(
        &self,
        run: &Order,
        cancel: &CancellationToken,
        report: &mut MaintenanceReport,
    ) -> Result<(), Stop> {
        self.parts.live.step("Checking settings", None);
        let settings = self.settings().await;
        self.library_settled().await?;
        let over = self.close_imports(&settings, run, cancel, report).await?;
        if over > 0 && run.dry_run {
            report.warnings.push(format!(
                "{over} files wait for an import that will not come. A run closes that wait."
            ));
        } else if over > 0 {
            info!(target: TARGET, files = over, "no Arr will import these torrent files");
        }
        self.remove_settled(&settings, run, cancel, report).await
    }

    /// Closes files whose import will not come. Returns how many it closed, or would.
    async fn close_imports(
        &self,
        settings: &Settings,
        run: &Order,
        cancel: &CancellationToken,
        report: &mut MaintenanceReport,
    ) -> Result<u64, Stop> {
        let db = &self.parts.db;
        let before = report.at_ms - IMPORT_GRACE_MS;
        let mut open: Vec<TorrentFile> = Vec::new();
        loop {
            let after = open.last().map_or(ItemId::ROOT, |f| f.item);
            let page = db.open_torrent_handoffs(after, before, PAGE).await?;
            if page.is_empty() {
                break;
            }
            open.extend(page);
        }
        if open.is_empty() {
            return Ok(0);
        }
        // A handed-off STRM file is no library pointer: it is what waits for the import.
        let pointers = if settings.imports.library_dirs.is_empty() {
            None
        } else {
            self.parts.live.step("Reading library folders", None);
            match self.read_library(settings, false, cancel).await {
                Ok(pointers) => Some(pointers),
                Err(Stop::Reason(why)) => {
                    report.warnings.push(why);
                    return Ok(0);
                }
                Err(stop) => return Err(stop),
            }
        };
        self.parts.live.step("Asking the Arrs", None);
        let arrs = crate::app::arr_instances(&settings.arr_instances);
        let mut work: HashMap<Uuid, Result<ArrWork, String>> = HashMap::new();
        let mut jobs: HashMap<JobId, Option<TorrentJob>> = HashMap::new();
        let mut over = Vec::new();
        let mut silent: HashSet<String> = HashSet::new();
        for file in &open {
            if cancel.is_cancelled() {
                return Err(Stop::Cancelled);
            }
            let job = match jobs.entry(file.job) {
                Entry::Occupied(known) => known.into_mut(),
                Entry::Vacant(new) => new.insert(db.torrent_job(file.job).await?),
            };
            let Some(job) = job else {
                continue;
            };
            let Some(item) = db.item(file.item).await? else {
                continue;
            };
            if self.is_open(file.item)
                || pointers
                    .as_ref()
                    .is_some_and(|p| p.keep(item.id, &item.path))
            {
                continue;
            }
            // The Arr that sent the torrent, or any of them when that was never proved.
            let asked: Vec<&Arr> = arrs
                .iter()
                .filter(|a| job.arr_instance.is_none_or(|id| a.id == id))
                .collect();
            if job.arr_instance.is_some() && asked.is_empty() {
                silent.insert("The Arr of a torrent is not enabled".to_owned());
                continue;
            }
            let mut awaited = false;
            for arr in asked {
                let work = match work.entry(arr.id) {
                    Entry::Occupied(known) => known.into_mut(),
                    Entry::Vacant(new) => new.insert(self.arr_work(arr).await),
                };
                match work {
                    // Its history does not name downloads. Only the walk can speak for it.
                    Ok(_) if arr.profile.link_only() && pointers.is_none() => {
                        silent.insert(format!(
                            "{} does not say what it imported, and no library folder is set",
                            arr.name
                        ));
                        awaited = true;
                    }
                    Ok(work) => {
                        let hash = job.info_hash.to_string();
                        awaited |= work.queued.contains(&hash)
                            || work.imported.contains(&(hash, base(&file.path)));
                    }
                    Err(why) => {
                        silent.insert(why.clone());
                        awaited = true;
                    }
                }
            }
            if !awaited {
                over.push(file.item);
            }
        }
        let mut silent: Vec<String> = silent.into_iter().collect();
        silent.sort_unstable();
        report.warnings.extend(silent);
        if run.dry_run {
            return Ok(over.len() as u64);
        }
        Ok(db.close_torrent_handoffs(&over).await?)
    }

    /// The complete queue and import history of `arr`; an error when any of it is missing.
    async fn arr_work(&self, arr: &Arr) -> Result<ArrWork, String> {
        let http = self.parts.discovery.http();
        let silent = |e: infinidysk_arr::Error| format!("{} did not answer: {e}", arr.name);
        let queue = infinidysk_arr::queue::queue(http, arr)
            .await
            .map_err(silent)?;
        if !queue.completeness.is_complete() {
            return Err(format!("{} has a queue too long to read whole", arr.name));
        }
        let imports = infinidysk_arr::all_imports(http, arr)
            .await
            .map_err(silent)?;
        Ok(ArrWork {
            queued: queue
                .entries
                .into_iter()
                .map(|e| e.download_id.to_lowercase())
                .collect(),
            imported: imports
                .into_iter()
                .map(|i| (i.download_id.to_lowercase(), base(&i.dropped)))
                .collect(),
        })
    }

    fn is_open(&self, id: ItemId) -> bool {
        self.parts
            .vfs
            .sessions()
            .open()
            .iter()
            .any(|s| s.item == id)
    }

    /// Every pointer in the library and the STRM folder, or why the walk cannot say that a
    /// file has none: a folder is missing or unreadable, a root folder of an Arr is outside
    /// all of them, or an Arr did not answer.
    async fn coverage(
        &self,
        settings: &Settings,
        cancel: &CancellationToken,
    ) -> Result<Result<Pointers, String>, Stop> {
        if settings.imports.library_dirs.is_empty() {
            return Ok(Err(NO_LIBRARY.to_owned()));
        }
        let walked = async {
            if let Some(problem) = self.uncovered_roots(settings, true).await?.pop() {
                return Err(Stop::Reason(problem));
            }
            self.read_library(settings, true, cancel).await
        };
        match walked.await {
            // Too few mean that the folders are probably wrong.
            Ok(pointers) if pointers.len() < MIN_POINTERS => Ok(Err(format!(
                "Found {} links or STRM files in your library folders; expected at least \
                 {MIN_POINTERS}",
                pointers.len()
            ))),
            Ok(pointers) => Ok(Ok(pointers)),
            Err(Stop::Reason(why)) => Ok(Err(why)),
            Err(stop) => Err(stop),
        }
    }

    async fn remove_settled(
        &self,
        settings: &Settings,
        run: &Order,
        cancel: &CancellationToken,
        report: &mut MaintenanceReport,
    ) -> Result<(), Stop> {
        let (db, live) = (&self.parts.db, &self.parts.live);
        live.step("Listing torrent files", None);
        let mut settled: Vec<SettledFile> = Vec::new();
        loop {
            let after = settled.last().map_or(ItemId::ROOT, |f| f.item.id);
            let page = db.settled_torrent_files(after, PAGE).await?;
            if page.is_empty() {
                break;
            }
            settled.extend(page);
        }
        report.checked = settled.len() as u64;
        if settled.is_empty() {
            return Ok(());
        }
        live.step("Reading library folders", None);
        let pointers = match self.coverage(settings, cancel).await? {
            Ok(pointers) => pointers,
            Err(why) => {
                keep_all(report, &why);
                return Ok(());
            }
        };
        // A file is seen unused when the walk ends, not when the run started.
        let seen_at = now_ms();
        settled.retain(|f| !pointers.keep(f.item.id, &f.item.path));

        // Findings made with a folder that is gone since say nothing now.
        let folders: Vec<&str> = settings
            .imports
            .library_dirs
            .iter()
            .map(|d| d.path.as_str())
            .collect();
        let config = db.config().await?;
        let last = config.into_iter().find(|(key, _)| key == FOLDERS_KEY);
        // A list that cannot be read may name a folder that is gone.
        let same = last.is_none_or(|(_, last)| {
            serde_json::from_str::<Vec<String>>(&last)
                .is_ok_and(|last| last.iter().all(|f| folders.contains(&f.as_str())))
        });
        let at = report.at_ms;
        let stale_before = if same {
            at - UNLINKED_EXPIRE_MS
        } else {
            i64::MAX
        };
        let first_seen = |f: &SettledFile| {
            f.unused
                .filter(|(_, last)| *last >= stale_before)
                .map(|(first, _)| first)
        };
        report.newly_unlinked = settled.iter().filter(|f| first_seen(f).is_none()).count() as u64;
        let listed = |f: &SettledFile| {
            let named = (f.item.id, PathBuf::from(&f.item.path));
            run.only.as_ref().is_none_or(|only| only.contains(&named))
        };
        report.files = settled
            .iter()
            .filter(|f| listed(f))
            .map(|f| MaintenanceFile {
                id: f.item.id.0,
                exact: PathBuf::from(&f.item.path),
                path: f.item.path.clone(),
                size_bytes: f.file.size,
                created_ms: f.item.created_at,
                removed: false,
                removable_ms: first_seen(f).map(|first| first + UNLINKED_GRACE_MS),
                arrs: Vec::new(),
            })
            .collect();
        let reviewed = run.only.is_some();
        let unowned: HashSet<Uuid> = settled
            .iter()
            .filter(|f| f.file.handoff == HandoffState::Unowned)
            .map(|f| f.item.id.0)
            .collect();
        let due_at = run.due_by.map_or(at, |by| by.min(at));
        let due = |f: &MaintenanceFile| {
            f.removable_ms.is_some_and(|ms| ms <= due_at) && (reviewed || !unowned.contains(&f.id))
        };
        let count = |report: &mut MaintenanceReport| {
            report.unlinked = report.files.len() as u64;
            report.unlinked_bytes = report.files.iter().map(|f| f.size_bytes).sum();
            report.deferred = report.files.iter().filter(|f| !due(f)).count() as u64;
        };
        count(report);
        if !reviewed && !unowned.is_empty() {
            report.warnings.push(format!(
                "No Arr ever had {} of these files. They stay until you confirm a dry run.",
                unowned.len()
            ));
        }
        if run.dry_run {
            return Ok(());
        }
        self.library_settled().await?;
        // As for Usenet files: a link put back since the first walk keeps its file.
        if report.files.iter().any(due) {
            live.step("Reading library folders again", None);
            let again = match self.coverage(settings, cancel).await? {
                Ok(again) => again,
                Err(why) => {
                    keep_all(report, &why);
                    return Ok(());
                }
            };
            settled.retain(|f| !again.keep(f.item.id, &f.item.path));
            report.files.retain(|f| !again.keep(ItemId(f.id), &f.path));
            count(report);
            self.library_settled().await?;
        }
        if cancel.is_cancelled() {
            return Err(Stop::Cancelled);
        }
        for file in report.files.iter_mut().filter(|f| f.removable_ms.is_none()) {
            file.removable_ms = Some(seen_at + UNLINKED_GRACE_MS);
        }
        let generations: HashMap<ItemId, i64> = settled
            .iter()
            .map(|f| (f.item.id, f.file.generation))
            .collect();
        let unused: Vec<(ItemId, i64)> = generations.iter().map(|(id, g)| (*id, *g)).collect();
        db.note_unused_torrent_files(&unused, seen_at, stale_before)
            .await?;
        // After the findings, so that a run that ends in between starts them over again.
        let walked = serde_json::to_string(&folders)
            .map_err(|e| Stop::Reason(format!("saving the library folders failed: {e}")))?;
        db.write_config(&[(FOLDERS_KEY, &walked)], &[]).await?;

        live.step("Removing files", Some(report.unlinked - report.deferred));
        let mut n = 0;
        for file in report.files.iter_mut().filter(|f| due(f)) {
            if cancel.is_cancelled() {
                return Err(Stop::Cancelled);
            }
            n += 1;
            let id = ItemId(file.id);
            if self.is_open(id) {
                report.skipped_open += 1;
            } else if let Some(&generation) = generations.get(&id)
                && db
                    .delete_settled_torrent_file(id, generation, || self.is_open(id))
                    .await?
            {
                info!(target: TARGET, path = %file.path, "removed an unused torrent file; nothing was deleted at the debrid service");
                file.removed = true;
                report.removed += 1;
                report.removed_bytes += file.size_bytes;
            }
            live.done(n);
        }
        Ok(())
    }
}

/// Without a complete walk nothing goes, and the report says what it takes.
fn keep_all(report: &mut MaintenanceReport, why: &str) {
    report.deferred = report.checked;
    report.warnings.push(format!(
        "{}. {} torrent files that no Arr has stay until every library folder can be checked.",
        why.trim_end_matches('.'),
        report.checked
    ));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_dropped_path_names_its_file_whatever_the_system() {
        let member = base("pack/Show.S01E01.mkv");
        for path in [
            "/mnt/tv/pack/show.s01e01.mkv",
            r"C:\tv\pack\Show.S01E01.mkv",
            "/strm/tv/pack/Show.S01E01.strm",
            "/strm/tv/pack/Show.S01E01.mkv.strm",
        ] {
            assert_eq!(base(path), member, "{path}");
        }
        for other in [
            "pack/Show.S01E02.mkv",
            "pack/Show.mkv",
            "pack/Show.S01E01.srt",
        ] {
            assert_ne!(base(other), member, "{other}");
        }
    }
}
