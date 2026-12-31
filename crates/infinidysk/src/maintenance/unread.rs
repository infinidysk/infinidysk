//! Remove unread downloads: whole downloads that nothing read during the retention window.

use std::collections::HashSet;
use std::path::PathBuf;

use infinidysk_core::ItemId;
use infinidysk_db::{UnreadMember, UnreadRoot};
use jiff::Timestamp;
use jiff::tz::TimeZone;
use tokio_util::sync::CancellationToken;
use tracing::info;
use uuid::Uuid;

use super::{Maintenance, MaintenanceFile, MaintenanceReport, Order, RunTrigger, Stop, TARGET};
use crate::config::{MaintenanceJob, Settings};
use crate::metrics::unread::{Activity, DAY_MS, Ready};

/// Downloads one remove unread downloads run removes at most; the next run goes on.
const UNREAD_LIMIT: usize = 100;
const UNREAD_UNSAVED: &str = "read times could not be saved, so recent playback is unknown; \
                              the job runs once they are saved again";
const UNREAD_SCOPE_CHANGED: &str = "settings were saved or the categories the Arrs use \
                                    changed during the run, so it stopped; run it again";
const UNREAD_UNSCHEDULED: &str = "it was taken off the schedule as the window started it, so it \
                                  removed nothing";
const UNREAD_OWNERS: &str = "not every enabled Arr was checked since its settings changed, or \
                             a check is still running, so the categories they use are unknown; \
                             run it again once the Arrs page shows them checked";

impl Maintenance {
    /// Removes eligible downloads once none of their files
    /// was read through FUSE or `WebDAV` for `maintenance.unread_days`, with their history.
    /// A download any library pointer, Arr owner or other job's history leads into stays
    /// whole. At most [`UNREAD_LIMIT`] per run, oldest first.
    pub(super) async fn remove_unread_downloads(
        &self,
        run: &Order,
        cancel: &CancellationToken,
        report: &mut MaintenanceReport,
    ) -> Result<(), Stop> {
        let live = &self.parts.live;
        live.step("Checking settings", None);
        let (settings, revision) = {
            let store = self.parts.config.read().await;
            (store.settings().clone(), store.revision())
        };
        // The window chose this job with an earlier read of the settings.
        if run.trigger == RunTrigger::Window
            && (settings.maintenance.window.minutes().is_none()
                || !settings
                    .maintenance
                    .scheduled
                    .contains(&MaintenanceJob::RemoveUnreadDownloads))
        {
            return Err(Stop::Reason(UNREAD_UNSCHEDULED.to_owned()));
        }
        let days = settings.maintenance.unread_days;
        let at = run.due_by.map_or(report.at_ms, |by| by.min(report.at_ms));
        let cutoff = at.saturating_sub(i64::from(days) * DAY_MS);
        let unread = &self.parts.metrics.unread;
        if let ready @ (Ready::WarmingUp { .. } | Ready::Unsaved) = unread.ready(cutoff) {
            return not_ready(ready, days, report);
        }
        let scope = self.unread_scope(&settings)?;

        // Handoff STRM files are not library pointers: they wait for an Arr to import them.
        let pointers = if settings.imports.library_dirs.is_empty() {
            None
        } else {
            self.library_settled().await?;
            live.step("Reading library folders", None);
            let pointers = self.read_library(&settings, false, cancel).await?;
            self.library_settled().await?;
            Some(pointers)
        };

        live.step("Listing downloads", None);
        let roots = self.parts.db.unread_roots(cutoff).await?;
        report.checked = roots.len() as u64;
        let read_by = cutoff.saturating_sub(DAY_MS);
        let sessions = self.parts.vfs.sessions();
        // Published to the report only once collection ends, so a run that stops on the
        // way lists nothing to confirm.
        let (mut found, mut files) = (Vec::new(), Vec::new());
        for root in roots {
            if found.len() == UNREAD_LIMIT {
                break;
            }
            if cancel.is_cancelled() {
                return Err(Stop::Cancelled);
            }
            if !scope.allows(&root) {
                continue;
            }
            if run
                .only
                .as_ref()
                .is_some_and(|only| !only.contains(&(root.dir, PathBuf::from(&root.path))))
            {
                continue;
            }
            let members = self.parts.db.unread_members(&root).await?;
            let pointed =
                |m: &UnreadMember| pointers.as_ref().is_some_and(|p| p.keep(m.id, &m.path));
            let kept = members.iter().any(|m| {
                m.owned
                    || m.other_history
                    || m.kept
                    || m.read_ms.is_some_and(|ms| ms > read_by)
                    || pointed(m)
            });
            if kept || members.iter().all(|m| m.is_dir) {
                continue;
            }
            let ids: HashSet<ItemId> = members.iter().map(|m| m.id).collect();
            match unread.activity(sessions, &ids, cutoff) {
                Activity::Clear => {}
                Activity::Busy => {
                    report.skipped_open += 1;
                    continue;
                }
                Activity::NotReady(ready) => return not_ready(ready, days, report),
            }
            files.push(MaintenanceFile {
                id: root.dir.0,
                path: root.path.clone(),
                exact: PathBuf::from(&root.path),
                size_bytes: members.iter().map(|m| m.size_bytes).sum(),
                created_ms: root.completed_ms,
                removed: false,
                removable_ms: None,
                arrs: Vec::new(),
            });
            found.push((root, members));
        }
        report.files = files;
        report.unlinked = report.files.len() as u64;
        report.unlinked_bytes = report.files.iter().map(|f| f.size_bytes).sum();
        if run.dry_run || found.is_empty() {
            return Ok(());
        }
        // A link made since the first walk keeps its download: a second walk, as remove
        // unlinked does, only drops downloads. One made after it is not seen; no walk can
        // be atomic with the removals, so protection is as of the last walk.
        if pointers.is_some() {
            // The walk below uses `settings`; a save since would walk old folders.
            self.unread_unchanged(revision, &scope).await?;
            live.step("Reading library folders again", None);
            let again = self.read_library(&settings, false, cancel).await?;
            self.library_settled().await?;
            let linked =
                |members: &[UnreadMember]| members.iter().any(|m| again.keep(m.id, &m.path));
            (found, report.files) = found
                .into_iter()
                .zip(std::mem::take(&mut report.files))
                .filter(|((_, members), _)| !linked(members))
                .unzip();
            report.unlinked = report.files.len() as u64;
            report.unlinked_bytes = report.files.iter().map(|f| f.size_bytes).sum();
        }

        let removed = self
            .remove_unread(&found, (revision, &scope), cutoff, days, cancel, report)
            .await;
        // Also when the run stopped after a removal: its STRM handoffs go now, not at the
        // daily sweep.
        if report.removed > 0 {
            self.parts.handoff.sweep(&self.parts.db).await;
        }
        removed
    }

    /// The scope remove unread downloads works in with `settings`, or why it cannot run.
    fn unread_scope(&self, settings: &Settings) -> Result<UnreadScope, Stop> {
        let enabled = crate::app::arr_instances(&settings.arr_instances);
        let owned = self
            .parts
            .discovery
            .unread_categories(&enabled, &settings.sab.api_key.0)
            .ok_or_else(|| Stop::Reason(UNREAD_OWNERS.to_owned()))?;
        Ok(UnreadScope {
            protected: crate::arr::protected_folders(&owned, &settings.sab.manual_category),
            targets: settings
                .maintenance
                .unread_categories
                .iter()
                .map(|c| c.to_lowercase())
                .collect(),
        })
    }

    /// Stops when settings were saved since `revision` was read, or the Arr categories
    /// changed since `scope` was built: the run chose its downloads with the old ones.
    async fn unread_unchanged(&self, revision: Uuid, scope: &UnreadScope) -> Result<(), Stop> {
        let settings = {
            let store = self.parts.config.read().await;
            if store.revision() != revision {
                return Err(Stop::Reason(UNREAD_SCOPE_CHANGED.to_owned()));
            }
            store.settings().clone()
        };
        if self.unread_scope(&settings)? == *scope {
            Ok(())
        } else {
            Err(Stop::Reason(UNREAD_SCOPE_CHANGED.to_owned()))
        }
    }

    /// Removes the `found` downloads `report.files` lists, in order, while the settings
    /// at `revision` and the Arr categories in `scope` hold.
    async fn remove_unread(
        &self,
        found: &[(UnreadRoot, Vec<UnreadMember>)],
        (revision, scope): (Uuid, &UnreadScope),
        cutoff: i64,
        days: u16,
        cancel: &CancellationToken,
        report: &mut MaintenanceReport,
    ) -> Result<(), Stop> {
        let (live, unread) = (&self.parts.live, &self.parts.metrics.unread);
        let sessions = self.parts.vfs.sessions();
        // Settings saved or Arr categories found since the candidates were chosen. The
        // first check comes before the step shows, so a run shown removing passed it.
        self.unread_unchanged(revision, scope).await?;
        live.step("Removing downloads", Some(report.unlinked));
        let mut files = std::mem::take(&mut report.files);
        let mut result = Ok(());
        for (n, ((root, members), file)) in (1..).zip(found.iter().zip(files.iter_mut())) {
            if n > 1
                && let Err(stop) = self.unread_unchanged(revision, scope).await
            {
                result = Err(stop);
                break;
            }
            // After the check, which can wait for a settings save.
            if cancel.is_cancelled() {
                result = Err(Stop::Cancelled);
                break;
            }
            let ids: HashSet<ItemId> = members.iter().map(|m| m.id).collect();
            // ponytail: a file opened between this check and the delete's commit loses
            // its download under the reader, the same check-then-act as remove unlinked
            // and health's `in_use`. The window is one transaction. Upgrade path: a
            // reservation in `Sessions` that opens wait on while a delete holds it.
            match unread.activity(sessions, &ids, cutoff) {
                Activity::Clear => {}
                Activity::Busy => {
                    report.skipped_open += 1;
                    continue;
                }
                Activity::NotReady(ready) => {
                    result = not_ready(ready, days, report);
                    break;
                }
            }
            match self
                .parts
                .db
                .delete_unread_download(root, members, cutoff)
                .await
            {
                Ok(true) => {
                    info!(target: TARGET, id = %root.dir.0, files = members.iter().filter(|m| !m.is_dir).count(),
                        bytes = file.size_bytes, "removed an unread download");
                    file.removed = true;
                    report.removed += 1;
                    report.removed_bytes += file.size_bytes;
                }
                Ok(false) => {}
                Err(error) => {
                    result = Err(error.into());
                    break;
                }
            }
            live.done(n);
        }
        report.files = files;
        result
    }
}

/// The category folders remove unread downloads may work in.
#[derive(Debug, PartialEq, Eq)]
struct UnreadScope {
    /// Lowercased folders an Arr may download into; see [`crate::arr::protected_folders`].
    protected: HashSet<String>,
    /// Lowercased folders chosen for the job; empty for every folder.
    targets: HashSet<String>,
}

impl UnreadScope {
    /// Shared category folders require explicit consent from every submitter.
    fn allows(&self, root: &UnreadRoot) -> bool {
        let folder = root.folder_category.to_lowercase();
        let arr_folder = self.protected.contains(&folder)
            || root
                .history_category
                .as_ref()
                .is_some_and(|c| self.protected.contains(&c.to_lowercase()));
        (!arr_folder || root.unread_consent)
            && (self.targets.is_empty() || self.targets.contains(&folder))
    }
}

/// Ends a remove unread downloads run whose read times cannot be trusted for its window:
/// still warming up finishes with a warning that says from when it can remove; unsaved
/// reads stop it.
fn not_ready(ready: Ready, days: u16, report: &mut MaintenanceReport) -> Result<(), Stop> {
    match ready {
        Ready::Yes => Ok(()),
        Ready::Unsaved => Err(Stop::Reason(UNREAD_UNSAVED.to_owned())),
        Ready::WarmingUp { since_ms } => {
            let date = |ms: i64| {
                Timestamp::from_millisecond(ms)
                    .map_or_default(|t| t.to_zoned_datetime(TimeZone::system()).date().to_string())
            };
            let from = since_ms.saturating_add(i64::from(days) * DAY_MS);
            report.warnings.push(format!(
                "Playback is recorded since {}; downloads can be removed from {} on, once \
                 {days} days of playback are known.",
                date(since_ms),
                date(from)
            ));
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The delete loop compares the scope before each removal; a narrower target list or
    /// a newly found Arr category changes it and leaves the download alone.
    #[test]
    fn unread_scope_follows_targets_and_arr_categories() {
        let root = |folder: &str, history: Option<&str>| UnreadRoot {
            dir: ItemId(Uuid::nil()),
            job: infinidysk_core::JobId::new(),
            path: format!("/content/{folder}/job"),
            folder_category: folder.to_owned(),
            unread_consent: false,
            history_category: history.map(str::to_owned),
            completed_ms: 1,
        };
        let scope = |owned: &[&str], targets: &[&str]| {
            let owned: Vec<String> = owned.iter().map(|&c| c.to_owned()).collect();
            UnreadScope {
                protected: crate::arr::protected_folders(&owned, "manual"),
                targets: targets.iter().map(|&c| c.to_owned()).collect(),
            }
        };
        let all = scope(&["TV"], &[]);
        assert!(all.allows(&root("Old", None)));
        assert!(!all.allows(&root("tv", None)));
        assert!(
            !all.allows(&root("old", Some("TV"))),
            "its SAB category is an Arr's"
        );
        let mut opted_in = root("TV", Some("TV"));
        opted_in.unread_consent = true;
        assert!(all.allows(&opted_in));
        assert_eq!(scope(&["TV"], &[]), all);

        let narrowed = scope(&["TV"], &["other"]);
        assert_ne!(narrowed, all);
        assert!(!narrowed.allows(&root("old", None)));
        let owned = scope(&["TV", "Old"], &[]);
        assert_ne!(owned, all);
        assert!(!owned.allows(&root("old", None)));
    }
}
