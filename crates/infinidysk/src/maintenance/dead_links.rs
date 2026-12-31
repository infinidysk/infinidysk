//! Remove dead links: library symlinks and STRM files whose download is gone.

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use infinidysk_arr::Arr;
use infinidysk_arr::library::{self as arr_library, Media, MediaFile};
use infinidysk_core::ItemId;
use infinidysk_db::{Db, now_ms};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use uuid::Uuid;

use super::{Maintenance, MaintenanceFile, MaintenanceReport, NO_LIBRARY, Order, Stop, TARGET};
use crate::config::{ConfigStore, LibraryDir, MaintenanceJob};
use crate::library;

/// A remove dead links run that finds more than this share of the links dead waits for
/// review.
const DEAD_HOLD_PERCENT: u64 = 5;
const DEAD_LINKS_REVIEW: &str = "Some may point at files the import from 1.x skipped, so nothing \
                                 is removed until you review the list.";

/// Config key set once remove dead links was scheduled; turning it off afterwards sticks.
const DEAD_LINKS_SCHEDULED_KEY: &str = "maintenance.dead_links_scheduled";
/// Config key set while remove dead links holds every dead link it finds for review.
/// An import from 1.x that skips files sets it with its done state, and migration 0015
/// sets it on installs whose import skipped files or never finished bringing them back:
/// library links to those files look dead, and removing them would delete the Arr's
/// records and search for the media again.
pub(crate) const DEAD_LINKS_REVIEW_KEY: &str = "maintenance.dead_links_review";

/// Schedules remove dead links once on installs that saved their own job list before
/// it existed; new installs have it by default.
pub async fn schedule_dead_links(db: &Db, store: &mut ConfigStore) {
    match db.config().await {
        Ok(stored) if stored.iter().any(|(k, _)| k == DEAD_LINKS_SCHEDULED_KEY) => return,
        Ok(_) => {}
        Err(error) => {
            warn!(target: TARGET, reason = %error, "could not read the maintenance schedule");
            return;
        }
    }
    let mut next = store.settings().clone();
    if !next
        .maintenance
        .scheduled
        .contains(&MaintenanceJob::RemoveDeadLinks)
    {
        next.maintenance
            .scheduled
            .push(MaintenanceJob::RemoveDeadLinks);
        match store.save(next).await {
            Ok(()) => {
                info!(target: TARGET, "scheduled removing dead library links in the maintenance window");
            }
            Err(error @ crate::config::Error::Locked(_)) => {
                info!(target: TARGET, reason = %error, "kept the configured maintenance schedule");
            }
            Err(error) => {
                warn!(target: TARGET, reason = %error, "could not schedule removing dead library links");
                return;
            }
        }
    }
    if let Err(error) = db
        .write_config(&[(DEAD_LINKS_SCHEDULED_KEY, "true")], &[])
        .await
    {
        warn!(target: TARGET, reason = %error, "could not record the maintenance schedule change");
    }
}

impl Maintenance {
    /// Removes library links and STRM files whose download is gone. An Arr listing one as
    /// a library file gets that record deleted and its monitored media searched; the link
    /// goes first, so the Arr never deletes a real file at that path.
    // ponytail: a crash between removing a link and telling the Arr leaves the media in
    // its Missing list without a search; journal the step if that shows up in practice.
    pub(super) async fn remove_dead_links(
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
        let review = self
            .parts
            .db
            .config()
            .await?
            .iter()
            .any(|(k, _)| k == DEAD_LINKS_REVIEW_KEY);
        // An unmounted volume often leaves an empty folder behind. Finding no links there
        // would end the review, and the links would come back unreviewed with the volume.
        if review && let Some(empty) = empty_folder(dirs).await {
            return Err(Stop::Reason(format!(
                "library folder {empty} is empty; dead links wait for review until it has files"
            )));
        }

        live.step("Reading library folders", None);
        let links = self
            .parts
            .library
            // A pointer skipped while dead links wait for review could end the review
            // and come back unreviewed once it reads again.
            .pointers(&settings, review)
            .await
            .map_err(Stop::Reason)?;
        report.checked = links.len() as u64;
        if cancel.is_cancelled() {
            return Err(Stop::Cancelled);
        }
        let items: HashSet<ItemId> = self.parts.db.item_ids().await?.into_iter().collect();
        // Links to torrent files stay out of all that follows, also out of the count the hold
        // below compares with. One whose file is gone is only named: its media can still come
        // back the way it came.
        let mut hosted: HashSet<ItemId> = self.parts.db.hosted_items().await?.into_iter().collect();
        hosted.extend(self.parts.db.retired_hosted_items().await?);
        let (mut hosted, links): (Vec<library::Found>, Vec<library::Found>) =
            links.into_iter().partition(|l| hosted.contains(&l.item));
        report.checked = links.len() as u64;
        hosted.retain(|l| !items.contains(&l.item));
        report.warnings.extend(retired_links(&hosted));
        let (dead, unseen): (Vec<library::Found>, Vec<library::Found>) = links
            .into_iter()
            .filter(|l| !items.contains(&l.item))
            .partition(|l| {
                run.only
                    .as_ref()
                    .is_none_or(|only| only.contains(&(l.item, l.path.clone())))
            });
        // A confirmed run ends the review only when no dead link it did not list is left;
        // otherwise a later run would remove links no one reviewed.
        let review_ends = review && unseen.is_empty();
        report.unlinked = dead.len() as u64;
        if dead.is_empty() {
            return if run.dry_run {
                Ok(())
            } else {
                self.end_review(review_ends).await
            };
        }

        live.step("Reading the Arr libraries", None);
        let http = self.parts.discovery.http();
        let wanted: HashSet<&Path> = dead.iter().map(|l| l.path.as_path()).collect();
        let mut listed: HashMap<PathBuf, Vec<(Arr, MediaFile)>> = HashMap::new();
        let arrs = crate::app::arr_instances(&settings.arr_instances);
        for arr in arrs.into_iter().filter(arr_library::converts) {
            let files = arr_library::media_files(http, &arr)
                .await
                .map_err(|e| Stop::Reason(format!("{} did not answer: {e}", arr.name)))?;
            for file in files {
                if let Some(local) = library::local(dirs, &file.path)
                    && wanted.contains(local.as_path())
                {
                    listed.entry(local).or_default().push((arr.clone(), file));
                }
            }
        }
        report.files = dead
            .iter()
            .map(|l| MaintenanceFile {
                id: l.item.0,
                path: l.path.display().to_string(),
                exact: l.path.clone(),
                size_bytes: 0,
                created_ms: 0,
                removed: false,
                removable_ms: None,
                arrs: listed
                    .get(&l.path)
                    .into_iter()
                    .flatten()
                    .map(|(arr, _)| arr.name.clone())
                    .collect(),
            })
            .collect();
        if run.only.is_none() && review {
            report.reason = Some(DEAD_LINKS_REVIEW.to_owned());
            return Err(Stop::Held);
        }
        if run.only.is_none() && report.unlinked * 100 > report.checked * DEAD_HOLD_PERCENT {
            return Err(Stop::Held);
        }
        if run.dry_run {
            return Ok(());
        }

        self.library_settled().await?;
        live.step("Removing links", Some(report.unlinked));
        let mut monitored: HashMap<(Uuid, Media), Vec<(i64, i64)>> = HashMap::new();
        'links: for (n, (link, file)) in (1..).zip(dead.into_iter().zip(report.files.iter_mut())) {
            if cancel.is_cancelled() {
                return Err(Stop::Cancelled);
            }
            live.done(n);
            // Searches are reserved before anything changes; without one the link waits.
            let mut replace = Vec::new();
            for (arr, arr_file) in listed.get(&link.path).into_iter().flatten() {
                let all = match monitored.entry((arr.id, arr_file.media)) {
                    Entry::Occupied(e) => e.into_mut(),
                    Entry::Vacant(e) => e.insert(
                        arr_library::monitored(http, arr, arr_file.media)
                            .await
                            .map_err(|e| {
                                Stop::Reason(format!("{} did not answer: {e}", arr.name))
                            })?,
                    ),
                };
                let ids: Vec<i64> = all
                    .iter()
                    .filter(|(_, f)| *f == arr_file.id)
                    .map(|(id, _)| *id)
                    .collect();
                let kind = match arr_file.media {
                    Media::Series(_) => "episode",
                    Media::Movie(_) => "movie",
                };
                if !self
                    .parts
                    .db
                    .reserve_searches(arr.id, kind, &ids, now_ms())
                    .await?
                {
                    report.skipped_open += 1;
                    continue 'links;
                }
                replace.push((arr, arr_file, ids));
            }
            let removed = tokio::task::spawn_blocking({
                let (link, folders) = (link.clone(), library::folders(&settings));
                move || library::unlink(&link, &folders)
            })
            .await
            .map_err(|e| Stop::Reason(format!("removing a library link failed: {e}")))?;
            match removed {
                Ok(true) => {}
                // Replaced or removed since the folders were read.
                Ok(false) => continue,
                Err(error) => {
                    warn!(target: TARGET, path = %file.path, reason = %error, "could not remove a dead library link");
                    continue;
                }
            }
            info!(target: TARGET, path = %file.path, "removed a dead library link");
            file.removed = true;
            report.removed += 1;
            for (arr, arr_file, ids) in replace {
                match arr_library::replace_file(http, arr, arr_file, &ids).await {
                    Ok(true) => info!(
                        target: TARGET,
                        arr = %arr.name,
                        path = %arr_file.path,
                        "removed the Arr's record of a dead library link and searched again"
                    ),
                    Ok(false) => {}
                    Err(error) => warn!(
                        target: TARGET,
                        arr = %arr.name,
                        path = %arr_file.path,
                        reason = %error,
                        "could not remove the Arr's record of a dead library link"
                    ),
                }
            }
        }
        self.end_review(review_ends).await
    }

    /// Lets remove dead links act on its own again after a run the admin reviewed, or
    /// one that found nothing dead. `review` is whether [`DEAD_LINKS_REVIEW_KEY`] was set
    /// and no dead link outside the run's list is left.
    async fn end_review(&self, review: bool) -> Result<(), Stop> {
        if review {
            self.parts
                .db
                .write_config(&[], &[DEAD_LINKS_REVIEW_KEY])
                .await?;
            info!(target: TARGET, "dead library links no longer wait for review");
        }
        Ok(())
    }
}

/// What to tell about library links to torrent files that are gone, if there are any.
fn retired_links(links: &[library::Found]) -> Option<String> {
    const NAMED: usize = 10;
    if links.is_empty() {
        return None;
    }
    let named: Vec<String> = links
        .iter()
        .take(NAMED)
        .map(|l| l.path.display().to_string())
        .collect();
    let more = links.len().saturating_sub(NAMED);
    let more = if more > 0 {
        format!(" and {more} more")
    } else {
        String::new()
    };
    Some(format!(
        "{} library link(s) lead to torrent files that were removed. infinidysk never removes \
         these links. Delete them yourself if you do not need them: {}{more}",
        links.len(),
        named.join(", ")
    ))
}

/// The first library folder that reads as empty, as configured. One that cannot be read
/// is left to the walk, which stops on it.
async fn empty_folder(dirs: &[LibraryDir]) -> Option<String> {
    let paths: Vec<String> = dirs.iter().map(|d| d.path.clone()).collect();
    tokio::task::spawn_blocking(move || {
        paths
            .into_iter()
            .find(|p| fs::read_dir(p).is_ok_and(|mut entries| entries.next().is_none()))
    })
    .await
    .ok()
    .flatten()
}
