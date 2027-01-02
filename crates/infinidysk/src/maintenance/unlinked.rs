//! Remove unlinked files: downloads no library symlink or STRM file leads to.

use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::PathBuf;

use infinidysk_arr::Arr;
use infinidysk_core::ItemId;
use infinidysk_db::now_ms;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;
use tracing::info;

use super::{Maintenance, MaintenanceFile, MaintenanceReport, NO_LIBRARY, Order, Stop, TARGET};
use crate::config::{LibraryDir, Settings};

/// Fewer distinct pointers than this means the library folders are probably wrong.
pub(super) const MIN_POINTERS: usize = 5;
/// A run that finds more than this share of the files it checked newly unlinked waits for
/// review.
const HOLD_PERCENT: u64 = 90;
/// A file goes only once two runs at least this far apart saw it unlinked. Under a day, so a
/// daily window that starts its run a little earlier still removes it the next day.
pub(super) const UNLINKED_GRACE_MS: i64 = 20 * 60 * 60 * 1000;
/// A file no run saw unlinked for this long starts over: an old sighting says little now.
pub(super) const UNLINKED_EXPIRE_MS: i64 = 30 * 24 * 60 * 60 * 1000;
/// A run that finds more newly unlinked files than this share of the files the last run kept
/// waits for review, when they are more than [`SHRINK_MIN_FILES`]: part of the library is
/// probably out of view.
const SHRINK_PERCENT: u64 = 10;
const SHRINK_MIN_FILES: u64 = 20;
/// What the last remove unlinked files run that finished saw, to compare the next one with.
const UNLINKED_BASELINE_KEY: &str = "maintenance.unlinked_baseline";

/// What the last finished remove unlinked files run saw.
#[derive(Serialize, Deserialize)]
struct UnlinkedBaseline {
    /// Files outside the download history that a library pointer kept.
    kept: u64,
    /// The library folders it walked.
    library_dirs: Vec<String>,
}

impl Maintenance {
    pub(super) async fn remove_unlinked(
        &self,
        run: &Order,
        cancel: &CancellationToken,
        report: &mut MaintenanceReport,
    ) -> Result<(), Stop> {
        let live = &self.parts.live;
        live.step("Checking settings", None);
        let settings = self.settings().await;
        let dirs = &settings.imports.library_dirs;
        if dirs.is_empty() {
            return Err(Stop::Reason(NO_LIBRARY.to_owned()));
        }
        self.library_settled().await?;
        // A real run stops at the first one.
        for problem in self
            .uncovered_roots(&settings, !run.dry_run, cancel)
            .await?
        {
            if !run.dry_run {
                return Err(Stop::Reason(problem));
            }
            report.warnings.push(problem);
        }

        live.step("Listing downloads", None);
        let files = self.parts.db.files_outside_history(report.at_ms).await?;
        report.checked = files.len() as u64;

        live.step("Reading library folders", None);
        let pointers = self.read_library(&settings, true, cancel).await?;
        // A file is seen unlinked when the walk ends, not when the run started, so a slow
        // walk does not shorten the wait.
        let seen_at = now_ms();
        if pointers.len() < MIN_POINTERS {
            return Err(Stop::Reason(format!(
                "found {} links or STRM files in your library folders; expected at least \
                 {MIN_POINTERS}",
                pointers.len()
            )));
        }
        let at = report.at_ms;
        let (last_kept, changed) = match self.unlinked_baseline().await? {
            Last::None => (None, None),
            Last::Unreadable(error) => (
                None,
                Some(format!("what the last run saw could not be read ({error})")),
            ),
            Last::Seen(last) => (Some(last.kept), removed_dir(&last, dirs)),
        };
        // Sightings made with library folders that are gone, or that cannot be compared,
        // prove nothing now: every file starts over.
        let sightings: HashMap<ItemId, i64> = if changed.is_some() {
            HashMap::new()
        } else {
            self.parts
                .db
                .unlinked_records()
                .await?
                .into_iter()
                .filter(|r| r.last_seen_at >= at - UNLINKED_EXPIRE_MS)
                .map(|r| (r.id, r.first_seen_at))
                .collect()
        };
        let mut unlinked: Vec<_> = files
            .into_iter()
            .filter(|f| !pointers.keep(f.id, &f.path))
            .collect();
        let new = unlinked
            .iter()
            .filter(|f| !sightings.contains_key(&f.id))
            .count() as u64;
        report.files = unlinked
            .iter()
            .filter(|f| {
                run.only
                    .as_ref()
                    .is_none_or(|only| only.contains(&(f.id, PathBuf::from(&f.path))))
            })
            .map(|f| MaintenanceFile {
                id: f.id.0,
                exact: PathBuf::from(&f.path),
                path: f.path.clone(),
                size_bytes: f.size.unwrap_or(0),
                created_ms: f.created_at,
                removed: false,
                removable_ms: sightings.get(&f.id).map(|first| first + UNLINKED_GRACE_MS),
                arrs: Vec::new(),
            })
            .collect();
        let due_at = run.due_by.map_or(at, |by| by.min(at));
        let due = |f: &MaintenanceFile| f.removable_ms.is_some_and(|ms| ms <= due_at);
        let count = |report: &mut MaintenanceReport| {
            report.unlinked = report.files.len() as u64;
            report.unlinked_bytes = report.files.iter().map(|f| f.size_bytes).sum();
            report.deferred = report.files.iter().filter(|f| !due(f)).count() as u64;
        };
        count(report);
        report.newly_unlinked = new;
        // A review accepts its files; the runs it confirmed held already.
        if run.only.is_none()
            && let Some(why) = hold(
                "unlinked",
                new,
                report.checked,
                last_kept,
                changed.as_deref(),
            )
        {
            report.reason = Some(why);
            return Err(Stop::Held);
        }
        // With no files left, a stopped run's empty folders still go.
        if run.dry_run {
            return Ok(());
        }
        self.library_settled().await?;

        // Files old enough to go are checked against a second walk, so a link put back
        // since the first one keeps its file and loses its sighting. The second walk only
        // keeps files: one that sees fewer links than the first changes nothing.
        if report.files.iter().any(due) {
            live.step("Reading library folders again", None);
            let again = self.read_library(&settings, true, cancel).await?;
            unlinked.retain(|f| !again.keep(f.id, &f.path));
            report.files.retain(|f| !again.keep(ItemId(f.id), &f.path));
            count(report);
            self.library_settled().await?;
        }
        if cancel.is_cancelled() {
            return Err(Stop::Cancelled);
        }
        // Only a run that passed every check records what it saw.
        for file in report.files.iter_mut().filter(|f| f.removable_ms.is_none()) {
            file.removable_ms = Some(seen_at + UNLINKED_GRACE_MS);
        }
        let all: Vec<ItemId> = unlinked.iter().map(|f| f.id).collect();
        let stale_before = if changed.is_some() {
            i64::MAX
        } else {
            at - UNLINKED_EXPIRE_MS
        };
        let seen: Vec<ItemId> = report.files.iter().map(|f| ItemId(f.id)).collect();
        self.parts
            .db
            .note_unlinked(&all, &seen, seen_at, stale_before)
            .await?;

        live.step("Removing files", Some(report.unlinked - report.deferred));
        let baseline = UnlinkedBaseline {
            kept: report.checked - all.len() as u64,
            library_dirs: dirs.iter().map(|d| d.path.clone()).collect(),
        };
        let mut n = 0;
        for file in report.files.iter_mut().filter(|f| due(f)) {
            if cancel.is_cancelled() {
                return Err(Stop::Cancelled);
            }
            n += 1;
            let id = ItemId(file.id);
            if self
                .parts
                .vfs
                .sessions()
                .open()
                .iter()
                .any(|s| s.item == id)
            {
                report.skipped_open += 1;
            } else if self
                .parts
                .db
                .delete_unlinked(id, at, due_at - UNLINKED_GRACE_MS)
                .await?
            {
                info!(target: TARGET, path = %file.path, "removed an unlinked file");
                file.removed = true;
                report.removed += 1;
                report.removed_bytes += file.size_bytes;
            }
            live.done(n);
        }
        live.step("Removing empty folders", None);
        loop {
            if cancel.is_cancelled() {
                return Err(Stop::Cancelled);
            }
            let removed = self.parts.db.delete_empty_dirs(report.at_ms).await?;
            if removed == 0 {
                break;
            }
            report.folders_removed += removed;
            live.done(report.folders_removed);
        }
        self.parts.handoff.sweep(&self.parts.db).await;
        // The baseline must be saved for a review to count: a run that cannot save it
        // fails, so the next run does not hold again on the old folder set.
        let value = serde_json::to_string(&baseline)
            .map_err(|e| Stop::Reason(format!("saving the unlinked baseline failed: {e}")))?;
        self.parts
            .db
            .write_config(&[(UNLINKED_BASELINE_KEY, &value)], &[])
            .await?;
        Ok(())
    }

    /// The root folders of enabled Arrs that the walk may not read, as sentences; only the
    /// first one when `first`.
    pub(super) async fn uncovered_roots(
        &self,
        settings: &Settings,
        first: bool,
        cancel: &CancellationToken,
    ) -> Result<Vec<String>, Stop> {
        let mut problems = Vec::new();
        for arr in crate::app::arr_instances(&settings.arr_instances) {
            problems.extend(self.uncovered_by(settings, &arr, cancel).await?);
            if first && !problems.is_empty() {
                problems.truncate(1);
                break;
            }
        }
        Ok(problems)
    }

    /// The root folders of `arr` that the walk may not read, as sentences.
    pub(super) async fn uncovered_by(
        &self,
        settings: &Settings,
        arr: &Arr,
        cancel: &CancellationToken,
    ) -> Result<Vec<String>, Stop> {
        let roots = infinidysk_arr::library::root_folders(self.parts.discovery.http(), arr)
            .await
            .map_err(|e| Stop::Reason(format!("{} did not answer: {e}", arr.name)))?;
        let (dirs, name) = (settings.imports.library_dirs.clone(), arr.name.clone());
        let look = tokio::task::spawn_blocking(move || {
            let outside = roots.iter().filter_map(|root| uncovered(&dirs, root));
            outside
                .map(|why| format!("{name}'s root folder {why}"))
                .collect()
        });
        let looked = tokio::select! {
            looked = look => looked,
            // A disk that hangs must not keep maintenance busy for good.
            () = cancel.cancelled() => return Err(Stop::Cancelled),
        };
        looked.map_err(|e| Stop::Reason(format!("checking the root folders failed: {e}")))
    }

    /// The last finished remove unlinked files run's baseline. A database error stops the
    /// run; a value that does not parse holds it, since nothing can be compared.
    async fn unlinked_baseline(&self) -> Result<Last, Stop> {
        let config = self.parts.db.config().await?;
        Ok(
            match config.into_iter().find(|(k, _)| k == UNLINKED_BASELINE_KEY) {
                None => Last::None,
                Some((_, value)) => match serde_json::from_str(&value) {
                    Ok(last) => Last::Seen(last),
                    Err(error) => Last::Unreadable(error),
                },
            },
        )
    }
}

/// What the last finished remove unlinked files run saw, as far as it can be read.
enum Last {
    None,
    Seen(UnlinkedBaseline),
    Unreadable(serde_json::Error),
}

/// Why the walk may not read the Arr's root folder `root`, starting with its path. The walk
/// does not enter linked folders, so a root counts by where it leads, and a missing one by
/// where the last part of its path that is there leads: in every library folder that can
/// hold it.
fn uncovered(dirs: &[LibraryDir], root: &str) -> Option<String> {
    let walked: Vec<PathBuf> = dirs
        .iter()
        .filter_map(|dir| fs::canonicalize(&dir.path).ok())
        .collect();
    let mut inside = false;
    for dir in dirs {
        let Some(local) = crate::library::local(std::slice::from_ref(dir), root) else {
            continue;
        };
        inside = true;
        let there = local
            .ancestors()
            .take_while(|at| at.starts_with(&dir.path))
            .find(|at| {
                let looked = at.symlink_metadata();
                !looked.is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
            });
        let Some(there) = there else {
            return Some(format!(
                "{root} cannot be checked: library folder {} is missing",
                dir.path
            ));
        };
        match fs::canonicalize(there) {
            Ok(real) if walked.iter().any(|dir| real.starts_with(dir)) => {}
            Ok(real) => {
                return Some(format!(
                    "{root} leads into {}, which is not inside a library folder",
                    real.display()
                ));
            }
            Err(error) => {
                return Some(format!(
                    "{root} leads through {}, which infinidysk cannot follow: {error}",
                    there.display()
                ));
            }
        }
    }
    (!inside).then(|| format!("{root} is not inside a library folder"))
}

/// A library folder `last` walked that is no longer set, as a reason to hold.
fn removed_dir(last: &UnlinkedBaseline, dirs: &[LibraryDir]) -> Option<String> {
    let gone = last
        .library_dirs
        .iter()
        .find(|old| !dirs.iter().any(|d| &d.path == *old))?;
    Some(format!(
        "library folder {gone} was removed since the last run"
    ))
}

/// Why a run that found `new` newly `unused` files (its word for them) out of `checked` waits
/// for review, if it does. `last_kept` is how many files the last finished run found linked;
/// `changed` says why the last run's sightings no longer count. Files earlier runs or a review
/// accepted do not count, so a run with nothing new never holds.
pub(super) fn hold(
    unused: &str,
    new: u64,
    checked: u64,
    last_kept: Option<u64>,
    changed: Option<&str>,
) -> Option<String> {
    if new == 0 {
        return None;
    }
    let (are, files) = if new == 1 {
        ("is", "1 file is".to_owned())
    } else {
        ("are", format!("{new} files are"))
    };
    if let Some(why) = changed {
        return Some(format!("{why}; {files} newly {unused}"));
    }
    if new * 100 > checked * HOLD_PERCENT {
        return Some(format!(
            "{new} of the {checked} files checked {are} newly {unused}, more than \
             {HOLD_PERCENT}%"
        ));
    }
    let kept = last_kept?;
    (new > SHRINK_MIN_FILES && new * 100 > kept * SHRINK_PERCENT).then(|| {
        format!(
            "{files} newly {unused}, more than {SHRINK_PERCENT}% of the {kept} the last run \
             found linked; part of a library folder may be out of view"
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unlinked_runs_hold_when_the_library_looks_partly_out_of_view() {
        let held =
            |new, checked, kept, changed| hold("unlinked", new, checked, kept, changed).is_some();
        let gone = Some("library folder /movies was removed since the last run");
        assert!(!held(0, 10, Some(1000), gone), "nothing new never holds");
        assert!(
            held(1, 2000, Some(1000), gone),
            "a removed folder holds any new file"
        );
        assert!(held(91, 100, None, None), "most files checked are new");
        assert!(!held(90, 100, None, None));
        assert!(
            !held(500, 2000, None, None),
            "no earlier run to compare with"
        );
        assert!(
            held(101, 2000, Some(1000), None),
            "over 10% of what was linked"
        );
        assert!(!held(100, 2000, Some(1000), None));
        assert!(!held(20, 2000, Some(50), None), "a few files never hold");
        assert!(held(21, 2000, Some(50), None));
        let one = hold("unused", 1, 1, None, None).expect("all of them");
        assert!(
            one.starts_with("1 of the 1 files checked is newly unused"),
            "{one}"
        );
        let one = hold("unused", 1, 9, None, gone).expect("a folder went");
        assert!(one.ends_with("; 1 file is newly unused"), "{one}");

        let dir = |path: &str| LibraryDir {
            path: path.to_owned(),
            arr_path: String::new(),
        };
        let last = UnlinkedBaseline {
            kept: 1000,
            library_dirs: vec!["/tv".to_owned(), "/movies".to_owned()],
        };
        let why = removed_dir(&last, &[dir("/tv")]).expect("a library folder went");
        assert!(why.contains("/movies"), "{why}");
        assert_eq!(
            removed_dir(&last, &[dir("/movies"), dir("/tv"), dir("/new")]),
            None
        );
    }

    #[test]
    fn a_root_folder_counts_by_where_it_leads() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let at = |path: &str| tmp.path().join(path);
        for dir in ["media/movies", "media/.pool/anime", "disk/tv", "other"] {
            fs::create_dir_all(at(dir)).unwrap();
        }
        symlink(at("media/.pool/anime"), at("media/anime")).unwrap();
        symlink(at("disk/tv"), at("media/tv")).unwrap();
        symlink(at("unmounted/tv"), at("media/shows")).unwrap();
        symlink(at("media"), at("alias")).unwrap();
        let dir = |path: &str, arr_path: &str| LibraryDir {
            path: at(path).display().to_string(),
            arr_path: arr_path.to_owned(),
        };
        // A library folder may be a link itself.
        for dirs in [[dir("media", "/data")], [dir("alias", "/data")]] {
            for root in ["/data", "/data/movies/", "/data/anime", "/data/anime/new"] {
                assert_eq!(uncovered(&dirs, root), None, "{root}");
            }
            for root in ["/data/shows/", "/data/shows/en"] {
                let why = uncovered(&dirs, root).expect("the link leads nowhere");
                let through = format!("{root} leads through {}/shows, which", dirs[0].path);
                assert!(why.starts_with(&through), "{why}");
            }
            for root in ["/other", "/data/../other"] {
                let why = uncovered(&dirs, root);
                assert_eq!(why, Some(format!("{root} is not inside a library folder")));
            }
            assert!(uncovered(&dirs, "/data/tv").is_some());
            let both = [dirs[0].clone(), dir("disk/tv", "")];
            assert_eq!(uncovered(&both, "/data/tv"), None);
            // The Arr can mean either folder, also when only one of them is there.
            for other in ["other", "gone"] {
                let shared = [dir(other, "/data"), dirs[0].clone()];
                assert!(uncovered(&shared, "/data/tv").is_some(), "{other}");
            }
        }
    }
}
