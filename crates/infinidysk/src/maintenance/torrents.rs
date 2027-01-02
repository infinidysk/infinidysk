//! Remove unused torrent files: hosted files that an Arr had and let go, and that nothing
//! else uses. It removes them here only; nothing at the debrid service is ever deleted.
//!
//! A run does two things:
//!
//! 1. It closes imports that will not come. A download client's entry can go before its last
//!    member is imported, and no event says that it never will be. So a file that waits for an
//!    import for a day after its torrent left the client is closed as unowned, once the
//!    Arr's whole queue, history and library do not have it, no library pointer leads to it
//!    and nobody reads it. That can be undone: a late import takes the file back.
//! 2. It removes files. One goes when no Arr owns or awaits it, no list or hold names it, no
//!    pointer in the library folders leads to it and no reader has it open, and only when two
//!    runs at least 20 hours apart found it so. For that the library folders have to cover
//!    every root folder of every enabled Arr and be readable. Without it every file stays, and
//!    the report says which folder is missing.
//!
//! A run waits for a review when part of the library seems out of view: a folder left the
//! settings or lost most of its links since the last run, or too many files are unused at
//! once ([`hold`]). A file no Arr ever had is always for a person to decide about: a run
//! lists it, and only a confirmed report removes it.

use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;

use infinidysk_arr::{Arr, Import, inventory};
use infinidysk_core::{ItemId, JobId, media};
use infinidysk_db::now_ms;
use infinidysk_db::torrents::{HandoffState, SettledFile, TorrentFile, TorrentJob};
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;
use tracing::info;
use uuid::Uuid;

use super::pointers::Pointers;
use super::unlinked::{MIN_POINTERS, UNLINKED_EXPIRE_MS, UNLINKED_GRACE_MS, hold};
use super::{Maintenance, MaintenanceFile, MaintenanceReport, NO_LIBRARY, Order, Stop, TARGET};
use crate::config::{LibraryDir, Settings};

/// How long after its torrent left the client an import can still come.
const IMPORT_GRACE_MS: i64 = 24 * 60 * 60 * 1000;
/// Files read from the database at once.
const PAGE: i64 = 500;
/// What the last finished run saw, to compare the next one with.
const BASELINE_KEY: &str = "maintenance.torrent_baseline";

/// What the last finished run saw.
#[derive(Serialize, Deserialize)]
struct Baseline {
    /// Hosted files that a pointer led to.
    kept: u64,
    /// The library folders it walked, with the links and STRM files in each that lead here.
    links: BTreeMap<String, u64>,
}

/// Every pointer in the library folders and in the STRM folder.
struct Walk {
    folders: Vec<(String, Pointers)>,
    /// Files that still wait for an import protect their items too. Their number changes all
    /// the time, so it says nothing about the library.
    strm: Pointers,
}

impl Walk {
    fn keep(&self, id: ItemId, path: &str) -> bool {
        let folders = self.folders.iter().map(|(_, pointers)| pointers);
        folders
            .chain([&self.strm])
            .any(|pointers| pointers.keep(id, path))
    }

    fn links(&self) -> BTreeMap<String, u64> {
        let folders = self.folders.iter();
        folders
            .map(|(folder, pointers)| (folder.clone(), pointers.len() as u64))
            .collect()
    }
}

/// A library folder that is probably out of view.
struct Missing {
    folder: String,
    /// How many links it had.
    before: u64,
    /// What happened to it, as a sentence without its end.
    why: String,
}

/// The folders `last` saw that are gone or lost most of their links.
fn out_of_view(last: &Baseline, now: &BTreeMap<String, u64>) -> Vec<Missing> {
    let missing = last.links.iter().filter_map(|(folder, &before)| {
        let why = match now.get(folder) {
            None => format!("library folder {folder} was removed since the last run"),
            Some(&now) if before >= MIN_POINTERS as u64 && now * 2 < before => format!(
                "library folder {folder} has {now} of the {before} links and STRM files the \
                 last run found"
            ),
            Some(_) => return None,
        };
        Some(Missing {
            folder: folder.clone(),
            before,
            why,
        })
    });
    missing.collect()
}

/// What an Arr still has to do with torrents.
struct ArrWork {
    /// Torrents in its queue, by info hash in lower case.
    queued: HashSet<String>,
    /// The torrent and the file name of each import whose file it still has.
    imported: HashSet<(String, String)>,
    /// The file names in its library that no import in its history accounts for: that history
    /// may be gone.
    library: HashSet<String>,
    /// Why it cannot say that a file was not imported.
    blind: Option<String>,
}

/// What a member and the path an Arr imported it from have in common: the file name,
/// without the extension of a media file or of the STRM file handed off for it.
fn base(path: &str) -> String {
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    let name = infinidysk_core::name::fold(name);
    let name = name.trim_suffix(".strm");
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
            report.warnings.push(if over == 1 {
                "1 file is still waiting for an import that will not happen. A real run marks it \
                 unowned, so a later review can remove it."
                    .to_owned()
            } else {
                format!(
                    "{over} files are still waiting for an import that will not happen. A real \
                     run marks them unowned, so a later review can remove them."
                )
            });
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
        let walked = pointers.is_some();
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
            // The Arr that sent the torrent, or any of them when that was never proved or when
            // another entry took its place in the settings.
            let known = |id: &Uuid| settings.arr_instances.iter().any(|a| a.id == *id);
            let sender = job.arr_instance.filter(known);
            let asked: Vec<&Arr> = arrs
                .iter()
                .filter(|a| sender.is_none_or(|id| a.id == id))
                .collect();
            // A torrent an Arr sent stays open while nobody can say what became of it.
            if asked.is_empty() && (sender.is_some() || job.client.is_some()) {
                silent.insert(
                    "No enabled Arr can say whether it still imports some torrent files".to_owned(),
                );
                continue;
            }
            let mut awaited = false;
            for arr in asked {
                let work = match work.entry(arr.id) {
                    Entry::Occupied(known) => known.into_mut(),
                    Entry::Vacant(new) => {
                        new.insert(self.arr_work(settings, arr, walked, cancel).await?)
                    }
                };
                match work {
                    Ok(work) => {
                        let (hash, name) = (job.info_hash.to_string(), base(&item.name));
                        awaited |= work.queued.contains(&hash)
                            || work.library.contains(&name)
                            || work.imported.contains(&(hash, name));
                        if let Some(why) = &work.blind {
                            silent.insert(why.clone());
                            awaited = true;
                        }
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

    /// The complete queue, import history and library of `arr`, or why any of it is missing.
    /// `walked`: the library folders were read.
    async fn arr_work(
        &self,
        settings: &Settings,
        arr: &Arr,
        walked: bool,
        cancel: &CancellationToken,
    ) -> Result<Result<ArrWork, String>, Stop> {
        // ponytail: Scryer has one queue and one history for movies and one for shows, each at
        // its own address. Read both if this keeps too many files.
        if arr.profile == infinidysk_arr::Profile::Scryer {
            return Ok(Err(format!(
                "infinidysk cannot ask {} which torrent files it still needs",
                arr.name
            )));
        }
        let http = self.parts.discovery.http();
        let read = async {
            let queue = infinidysk_arr::queue::queue(http, arr).await?;
            let imports = infinidysk_arr::all_imports(http, arr).await?;
            let files = if arr.profile.link_only() {
                inventory::link_candidates(http, arr).await?
            } else {
                inventory::files(http, arr).await?.unwrap_or_default()
            };
            Ok::<_, infinidysk_arr::Error>((queue, imports, files))
        };
        let (queue, imports, files) = match read.await {
            Ok(read) => read,
            Err(e) => return Ok(Err(format!("{} did not answer: {e}", arr.name))),
        };
        if !queue.completeness.is_complete() {
            return Ok(Err(format!(
                "{} has a queue too long to read whole",
                arr.name
            )));
        }
        // Its history does not name downloads, so only the walk can speak for it, and only
        // when that saw every place it keeps files in.
        let blind = if !arr.profile.link_only() {
            None
        } else if !walked {
            Some(format!(
                "{} does not say what it imported, and no library folder is set",
                arr.name
            ))
        } else {
            match self.uncovered_by(settings, arr, cancel).await {
                Ok(problems) => problems.into_iter().next(),
                Err(Stop::Reason(why)) => Some(why),
                Err(stop) => return Err(stop),
            }
        };
        let ids: HashSet<i64> = files.iter().map(|f| f.id).collect();
        let paths: HashSet<&str> = files.iter().map(|f| f.path.as_str()).collect();
        let kept = |i: &Import| {
            i.file_id.is_some_and(|id| ids.contains(&id)) || paths.contains(i.imported.as_str())
        };
        let named: HashSet<i64> = imports.iter().filter_map(|i| i.file_id).collect();
        let named_paths: HashSet<&str> = imports.iter().map(|i| i.imported.as_str()).collect();
        Ok(Ok(ArrWork {
            queued: queue
                .entries
                .into_iter()
                .map(|e| e.download_id.to_lowercase())
                .collect(),
            imported: imports
                .iter()
                .filter(|i| kept(i))
                .map(|i| (i.download_id.to_lowercase(), base(&i.dropped)))
                .collect(),
            library: files
                .iter()
                .filter(|f| !named.contains(&f.id) && !named_paths.contains(f.path.as_str()))
                .map(|f| base(&f.path))
                .collect(),
            blind,
        }))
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
    ) -> Result<Result<Walk, String>, Stop> {
        if settings.imports.library_dirs.is_empty() {
            return Ok(Err(NO_LIBRARY.to_owned()));
        }
        let walked = async {
            if let Some(problem) = self.uncovered_roots(settings, true, cancel).await?.pop() {
                return Err(Stop::Reason(problem));
            }
            let walk = async |folders: &[LibraryDir], strm: bool| {
                let mut part = settings.clone();
                part.imports.library_dirs = folders.to_vec();
                self.read_library(&part, strm, cancel).await
            };
            let mut folders = Vec::new();
            for folder in &settings.imports.library_dirs {
                let pointers = walk(std::slice::from_ref(folder), false).await?;
                folders.push((folder.path.clone(), pointers));
            }
            let strm = walk(&[], true).await?;
            Ok(Walk { folders, strm })
        };
        match walked.await {
            Ok(walk) => {
                let found: u64 = walk.links().values().sum();
                // Too few mean that the folders are probably wrong.
                Ok(if found < MIN_POINTERS as u64 {
                    Err(format!(
                        "Found {found} links or STRM files in your library folders; expected at \
                         least {MIN_POINTERS}"
                    ))
                } else {
                    Ok(walk)
                })
            }
            Err(Stop::Reason(why)) => Ok(Err(why)),
            Err(stop) => Err(stop),
        }
    }

    /// The last finished run's [`Baseline`], or why it cannot be read.
    async fn torrent_baseline(&self) -> Result<Result<Option<Baseline>, String>, Stop> {
        let config = self.parts.db.config().await?;
        let last = config.into_iter().find(|(key, _)| key == BASELINE_KEY);
        Ok(last
            .map(|(_, last)| serde_json::from_str(&last))
            .transpose()
            .map_err(|error| format!("what the last run saw could not be read ({error})")))
    }

    async fn save_baseline(&self, baseline: &Baseline) -> Result<(), Stop> {
        let value = serde_json::to_string(baseline)
            .map_err(|e| Stop::Reason(format!("saving what this run saw failed: {e}")))?;
        let config = [(BASELINE_KEY, value.as_str())];
        Ok(self.parts.db.write_config(&config, &[]).await?)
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
        let all = db.hosted_paths().await?;
        report.checked = all.len() as u64;
        if settled.is_empty() && run.dry_run {
            return Ok(());
        }
        live.step("Reading library folders", None);
        let pointers = match self.coverage(settings, cancel).await? {
            Ok(pointers) => pointers,
            Err(why) => {
                keep_all(report, settled.len() as u64, &why);
                return Ok(());
            }
        };
        // A file is seen unused when the walk ends, not when the run started.
        let seen_at = now_ms();
        let mut baseline = Baseline {
            kept: all
                .iter()
                .filter(|(id, path)| pointers.keep(*id, path))
                .count() as u64,
            links: pointers.links(),
        };
        let (last_kept, missing, unreadable) = match self.torrent_baseline().await? {
            Ok(Some(last)) => (Some(last.kept), out_of_view(&last, &baseline.links), None),
            Ok(None) => (None, Vec::new(), None),
            Err(why) => (None, Vec::new(), Some(why)),
        };
        // A folder out of view keeps its number, whatever this run does, until a person has
        // confirmed a report that names it. Else the next run would not miss anything.
        let known = |why: &str| run.reviewed.as_ref().is_some_and(|r| r.contains(why));
        for m in missing.iter().filter(|m| !known(&m.why)) {
            baseline.links.insert(m.folder.clone(), m.before);
        }
        if settled.is_empty() {
            return self.save_baseline(&baseline).await;
        }
        settled.retain(|f| !pointers.keep(f.item.id, &f.item.path));
        let changed = unreadable.or_else(|| {
            let whys: Vec<&str> = missing.iter().map(|m| m.why.as_str()).collect();
            (!whys.is_empty()).then(|| whys.join("; "))
        });

        // Findings made with a library that is out of view now, or that cannot be compared,
        // prove nothing: every file starts over.
        let at = report.at_ms;
        let stale_before = if changed.is_some() {
            i64::MAX
        } else {
            at - UNLINKED_EXPIRE_MS
        };
        let first_seen = |f: &SettledFile| {
            f.unused
                .filter(|(_, last)| *last >= stale_before)
                .map(|(first, _)| first)
        };
        let new = settled.iter().filter(|f| first_seen(f).is_none()).count() as u64;
        report.newly_unlinked = new;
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
        let held = run
            .only
            .is_none()
            .then(|| hold("unused", new, report.checked, last_kept, changed.as_deref()))
            .flatten();
        let reader = if run.only.is_some() {
            Reader::Confirmed
        } else if run.dry_run || held.is_some() {
            Reader::CanConfirm
        } else {
            Reader::Nobody
        };
        // A report that a person can confirm counts what confirming it removes now.
        let confirmed = reader != Reader::Nobody;
        let unowned: HashSet<Uuid> = settled
            .iter()
            .filter(|f| f.file.handoff == HandoffState::Unowned)
            .map(|f| f.item.id.0)
            .collect();
        let due_at = run.due_by.map_or(at, |by| by.min(at));
        let waited = |f: &MaintenanceFile| f.removable_ms.is_some_and(|ms| ms <= due_at);
        // A file no Arr ever had also waits for a person, which is no matter of time.
        let due = |f: &MaintenanceFile| waited(f) && (confirmed || !unowned.contains(&f.id));
        let count = |report: &mut MaintenanceReport| {
            report.unlinked = report.files.len() as u64;
            report.unlinked_bytes = report.files.iter().map(|f| f.size_bytes).sum();
            report.deferred = report.files.iter().filter(|f| !waited(f)).count() as u64;
        };
        count(report);
        let unowned_files = report.files.iter().filter(|f| unowned.contains(&f.id));
        let (ready, waiting): (Vec<_>, Vec<_>) = unowned_files.partition(|f| waited(f));
        let notes = unowned_notes(reader, ready.len(), waiting.len());
        report.warnings.extend(notes);
        if let Some(why) = held {
            report.reason = Some(why);
            return Err(Stop::Held);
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
                    keep_all(report, settled.len() as u64, &why);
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
        // Only what this run lists: a file a review did not show starts its wait later.
        let shown: HashSet<Uuid> = report.files.iter().map(|f| f.id).collect();
        let unused: Vec<(ItemId, i64)> = settled
            .iter()
            .filter(|f| shown.contains(&f.item.id.0))
            .map(|f| (f.item.id, f.file.generation))
            .collect();
        db.note_unused_torrent_files(&unused, seen_at, stale_before)
            .await?;
        // After the findings, so that a run that ends in between starts them over again.
        self.save_baseline(&baseline).await?;
        let generations: HashMap<ItemId, i64> = unused.into_iter().collect();

        let going = report.files.iter().filter(|f| due(f)).count() as u64;
        live.step("Removing files", Some(going));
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
                    .delete_settled_torrent_file(id, generation, due_at - UNLINKED_GRACE_MS, || {
                        self.is_open(id)
                    })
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

/// What a person can do with a report.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Reader {
    /// Nothing: a plain run did its work.
    Nobody,
    /// Confirm it.
    CanConfirm,
    /// This run is that confirmation.
    Confirmed,
}

/// What a report says about files no Arr ever had: `ready` of them can go with a confirmation
/// now, `waiting` not yet.
fn unowned_notes(reader: Reader, ready: usize, waiting: usize) -> Vec<String> {
    let mut notes = Vec::new();
    let all = ready + waiting;
    let until = match reader {
        Reader::Nobody => Some("a dry run"),
        Reader::CanConfirm => Some("this report"),
        Reader::Confirmed => None,
    };
    if let Some(until) = until.filter(|_| all > 0) {
        notes.push(if all == 1 {
            format!("No Arr ever had 1 of these files. It stays until you confirm {until}.")
        } else {
            format!("No Arr ever had {all} of these files. They stay until you confirm {until}.")
        });
    }
    if reader != Reader::Nobody && waiting == 1 {
        notes.push(
            "1 file that no Arr ever had has not waited 20 hours yet. It needs another review \
             later."
                .to_owned(),
        );
    } else if reader != Reader::Nobody && waiting > 1 {
        notes.push(format!(
            "{waiting} files that no Arr ever had have not waited 20 hours yet. They need \
             another review later."
        ));
    }
    notes
}

/// Without a complete walk none of `files` goes, and the report says what it takes.
fn keep_all(report: &mut MaintenanceReport, files: u64, why: &str) {
    // They do not wait for a time, so none counts as deferred.
    report.deferred = 0;
    let stay = match files {
        0 => return,
        1 => "1 torrent file that no Arr has stays".to_owned(),
        _ => format!("{files} torrent files that no Arr has stay"),
    };
    report.warnings.push(format!(
        "{}. {stay} until every library folder can be checked.",
        why.trim_end_matches('.')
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

    #[test]
    fn a_library_that_shrank_is_out_of_view() {
        let links = |folders: &[(&str, u64)]| -> BTreeMap<String, u64> {
            let folders = folders.iter();
            folders.map(|(name, n)| ((*name).to_owned(), *n)).collect()
        };
        let last = Baseline {
            kept: 100,
            links: links(&[("/tv", 1000), ("/movies", 10), ("/new", 4)]),
        };
        let why = |now: &[(&str, u64)]| -> String {
            let missing = out_of_view(&last, &links(now));
            missing.iter().map(|m| m.why.as_str()).collect()
        };
        assert_eq!(
            why(&[("/tv", 500), ("/movies", 5), ("/new", 0), ("/more", 1)]),
            ""
        );
        assert!(why(&[("/tv", 1000), ("/new", 4)]).contains("/movies was removed"));
        assert!(why(&[("/tv", 1000), ("/movies", 4), ("/new", 4)]).contains("4 of the 10"));
    }

    #[test]
    fn a_report_says_what_a_confirmation_leaves_for_later() {
        use Reader::{CanConfirm, Confirmed, Nobody};
        assert_eq!(unowned_notes(Nobody, 0, 0), Vec::<String>::new());
        assert_eq!(
            unowned_notes(Nobody, 0, 1),
            ["No Arr ever had 1 of these files. It stays until you confirm a dry run."]
        );
        let dry = unowned_notes(CanConfirm, 2, 1);
        assert_eq!(
            dry[0],
            "No Arr ever had 3 of these files. They stay until you confirm this report."
        );
        assert!(dry[1].contains("another review"), "{dry:?}");
        assert_eq!(unowned_notes(Confirmed, 2, 0), Vec::<String>::new());
    }
}
