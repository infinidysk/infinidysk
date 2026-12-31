//! Keeping a replaced file until its replacement is proved
//! (`infinidysk-lab:docs/media-lifecycle.md` §3).
//!
//! With a torrent client an Arr can replace a file with one that only turns out unusable
//! later. So an Arr that has one, or still has work from one, lets go of a file in two steps.
//! The file is *held* the moment the Arr says it replaced it, in the transaction that takes
//! it from the Arr. The hold ends once the files the Arr has now cover every episode the old
//! one served. A file can be covered by several jobs, and by files that are not ours.
//!
//! An Arr without torrents keeps the rules of import policy §10.4 as they are.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use infinidysk_arr::library::Holder;
use infinidysk_arr::webhook::{File, Media};
use infinidysk_arr::{self as arr, Arr, Profile, library as arr_library, queue as arr_queue};
use infinidysk_core::{ItemId, JobId};
use infinidysk_db::{ArrOwner, Db, OwnedFile, ReplacementHold, Superseded, now_ms};
use uuid::Uuid;

use super::webhook::Failure;
use super::{Discovery, downloads};
use crate::config::Settings;
use crate::library::{self, PointerResolver};

/// Why an item is held.
pub(crate) const UPGRADE: &str = "upgrade";
/// Its Arr no longer lists it, and nobody told us why.
pub(crate) const MISSING: &str = "missing";

/// What a library path of an Arr holds, seen from here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Pointer {
    /// No library folder of the settings holds it.
    Unmapped,
    /// A link or STRM of ours to this item.
    Leads(ItemId),
    /// A file that is none of our pointers.
    Foreign,
    /// Nothing is there, or it cannot be read now.
    Unreadable,
}

/// How one episode or movie is covered now.
enum Cover {
    /// By a file of ours: its item and the Arr's file id.
    Ours(ItemId, i64),
    /// By a file that is proved not to be ours.
    Elsewhere,
    /// Still by the held file.
    Old,
    /// The Arr has no file for it.
    Nothing,
    Unproved(&'static str),
}

/// The downloads an Arr still works on, read in full.
pub(super) struct InFlight {
    media: HashSet<(&'static str, i64)>,
    any: bool,
}

/// The kind of media one file of `arr` covers. Albums and books have several files, which
/// nothing tells apart, so their Arrs hold nothing.
pub(super) const fn kind(arr: &Arr) -> Option<&'static str> {
    match arr.profile {
        Profile::Radarr => Some("movie"),
        Profile::Sonarr => Some("episode"),
        // Series before version 3 and movies from then on.
        Profile::Whisparr | Profile::Lidarr | Profile::Chaptarr | Profile::Sportarr => None,
    }
}

impl Discovery {
    /// Whether Arr `arr` signs in as one of our torrent clients, so a torrent can replace
    /// what it has. One that got a webhook secret counts as such until its clients were read
    /// since this app started, and while the test of one with our address fails.
    pub(crate) fn has_torrent_client(&self, arr: Uuid) -> bool {
        let had = self.hook_secrets.has(arr);
        self.lock()
            .get(&arr)
            .filter(|k| k.version.is_some())
            .map_or(had, |k| k.torrents.iter().any(|c| had || c.login.is_some()))
    }

    /// Whether files that `arr` replaces are held.
    pub(super) async fn protects(&self, db: &Db, arr: &Arr) -> Result<bool, infinidysk_db::Error> {
        Ok(kind(arr).is_some()
            && (self.has_torrent_client(arr.id) || db.has_torrent_work(arr.id).await?))
    }

    /// Holds `files`, which `arr` replaced, and takes them from it. Leaves out those of
    /// download `new`: an event that comes again must not take the new file. `media` is what
    /// the event says; `whole` when that is all the files covered.
    pub(super) async fn supersede(
        &self,
        db: &Db,
        arr: &Arr,
        files: &[File],
        new: Option<JobId>,
        media: Option<&Media>,
        whole: bool,
    ) -> Result<(), Failure> {
        for file in files {
            let which = super::webhook::which(file.id, &file.path);
            for (owner, job) in owned(db, arr.id, &which).await? {
                if job.is_some() && job == new {
                    continue;
                }
                // A path can hold a newer file by the time an event without an id arrives.
                if let (None, Some(id), Some(kind)) = (file.id, owner.file_id, kind(arr))
                    && arr_library::file_path(&self.http, arr, kind, id)
                        .await?
                        .is_some()
                {
                    continue;
                }
                let served = if whole && let Some(media) = media {
                    media.ids.clone()
                } else {
                    self.served(db, arr, &owner, job, media).await?
                };
                self.hold(db, arr, &owner, job, &served, UPGRADE).await?;
            }
        }
        Ok(())
    }

    /// Holds the item of `owner`, which `arr` no longer lists, and takes it from the Arr.
    pub(super) async fn hold_missing(
        &self,
        db: &Db,
        arr: &Arr,
        owner: &ArrOwner,
    ) -> Result<(), Failure> {
        let jobs = db.owner_jobs(owner.item).await?;
        let job = jobs.into_iter().find(|(id, _)| *id == arr.id);
        let job = job.map(|(_, job)| job);
        let served = self.served(db, arr, owner, job, None).await?;
        self.hold(db, arr, owner, job, &served, MISSING).await
    }

    async fn hold(
        &self,
        db: &Db,
        arr: &Arr,
        owner: &ArrOwner,
        job: Option<JobId>,
        media: &[i64],
        reason: &str,
    ) -> Result<(), Failure> {
        let why = Superseded {
            kind: kind(arr).unwrap_or_default(),
            media,
            reason,
            at: now_ms(),
        };
        if db.hold_owner(arr.id, owner, job, &why).await?.is_some() {
            tracing::info!(
                arr = %arr.name, item = %owner.item, reason,
                "keeping a file its Arr let go until what replaces it is proved"
            );
        }
        Ok(())
    }

    /// Every episode or movie the file of `owner` covered: what the event names, what its
    /// import named, and what the Arr's history says of that import.
    async fn served(
        &self,
        db: &Db,
        arr: &Arr,
        owner: &ArrOwner,
        job: Option<JobId>,
        media: Option<&Media>,
    ) -> Result<Vec<i64>, Failure> {
        let Some(kind) = kind(arr) else {
            return Ok(Vec::new());
        };
        let named = media.filter(|media| media.kind == kind);
        let mut ids: BTreeSet<i64> = named.into_iter().flat_map(|m| m.ids.clone()).collect();
        ids.extend(db.imported_media(arr.id, owner.item, kind).await?);
        if let Some(job) = job {
            let download = match db.torrent_job(job).await? {
                Some(torrent) => torrent.info_hash.to_string().to_uppercase(),
                None => job.to_string(),
            };
            let found = arr::media_of(&self.http, arr, kind, &download, &owner.path).await?;
            ids.extend(found);
        }
        Ok(ids.into_iter().collect())
    }

    /// Ends the holds of `arr` whose media other files cover now, and deletes what nobody
    /// needs any more. With `touched`, only holds that share some of its media. `flight` says
    /// what is still on its way, for files that went without a replacement. Returns how many
    /// holds are left of those looked at.
    pub(super) async fn settle_holds(
        &self,
        db: &Db,
        arr: &Arr,
        touched: Option<&Media>,
        flight: Option<&InFlight>,
    ) -> Result<usize, Failure> {
        let mut holds = db.holds_of(arr.id).await?;
        if let Some(touched) = touched {
            holds.retain(|hold| {
                hold.kind == touched.kind && hold.media.iter().any(|id| touched.ids.contains(id))
            });
        }
        if holds.is_empty() {
            return Ok(0);
        }
        // One read for all of them, so that one file can cover several holds.
        let mut now: BTreeMap<&str, BTreeMap<i64, Holder>> = BTreeMap::new();
        for kind in ["episode", "movie"] {
            let of_kind = holds.iter().filter(|hold| hold.kind == kind);
            let ids: BTreeSet<i64> = of_kind.flat_map(|hold| hold.media.clone()).collect();
            let ids: Vec<i64> = ids.into_iter().collect();
            if !ids.is_empty() {
                let found = arr_library::holders(&self.http, arr, kind, &ids).await?;
                now.insert(kind, found);
            }
        }
        let owners = db.owners(arr.id).await?;
        let mut left = 0;
        for hold in &holds {
            let holders = now.get(hold.kind.as_str());
            if !self
                .settle_hold(db, arr, hold, holders, &owners, flight)
                .await?
            {
                left += 1;
            }
        }
        Ok(left)
    }

    /// Whether `hold` ended.
    async fn settle_hold(
        &self,
        db: &Db,
        arr: &Arr,
        hold: &ReplacementHold,
        holders: Option<&BTreeMap<i64, Holder>>,
        owners: &[ArrOwner],
        flight: Option<&InFlight>,
    ) -> Result<bool, Failure> {
        // Without a word why the file went, it was removed unless something may replace it.
        let removed = hold.reason == MISSING
            && flight.is_some_and(|flight| flight.nothing_for(&hold.kind, &hold.media));
        if hold.media.is_empty() && !removed {
            return Ok(false);
        }
        let (mut covers, mut old) = (Vec::new(), 0);
        for id in &hold.media {
            let holder = holders.and_then(|holders| holders.get(id));
            match self.cover(db, arr, hold, *id, holder, owners).await? {
                Cover::Ours(item, file) => covers.push((item, file)),
                Cover::Elsewhere => {}
                Cover::Nothing if removed => {}
                Cover::Old => old += 1,
                Cover::Nothing => return Ok(false),
                Cover::Unproved(why) => {
                    tracing::debug!(arr = %arr.name, item = %hold.item, reason = why, "a held file waits for its replacement");
                    return Ok(false);
                }
            }
        }
        if old > 0 {
            return self.keep_old(db, hold, old, owners).await;
        }
        if !db.release_covered(hold, &covers).await? {
            return Ok(false);
        }
        self.dropped(db, arr, hold.item).await?;
        Ok(true)
    }

    /// Ends a hold whose file the Arr has after all, as when a repair was stopped before its
    /// delete. A repair that still runs can send the delete any time, so its hold stays.
    async fn keep_old(
        &self,
        db: &Db,
        hold: &ReplacementHold,
        old: usize,
        owners: &[ArrOwner],
    ) -> Result<bool, Failure> {
        let owned = owners.iter().any(|owner| owner.item == hold.item);
        let state = db.health(hold.item).await?.map(|(_, status)| status.state);
        let repairing = matches!(
            state,
            Some(infinidysk_db::HealthState::Hidden | infinidysk_db::HealthState::Repairing)
        );
        Ok(old == hold.media.len() && owned && !repairing && db.release_hold(hold.id).await?)
    }

    async fn cover(
        &self,
        db: &Db,
        arr: &Arr,
        hold: &ReplacementHold,
        media: i64,
        holder: Option<&Holder>,
        owners: &[ArrOwner],
    ) -> Result<Cover, Failure> {
        let (file, path) = match holder {
            Some(Holder::File { id, path }) => (*id, path),
            Some(Holder::NoFile | Holder::NoMedia) => return Ok(Cover::Nothing),
            None => return Ok(Cover::Unproved("the Arr was not asked")),
        };
        if hold.file_id == Some(file) {
            return Ok(Cover::Old);
        }
        if let Some(owner) = owners.iter().find(|owner| owner.file_id == Some(file)) {
            return Ok(if owner.item == hold.item {
                Cover::Old
            } else {
                Cover::Ours(owner.item, file)
            });
        }
        // A file of another client, or one somebody added by hand. Only a path that can be
        // read here proves it is there and does not lead to us.
        let settings = self.config.read().await.settings().clone();
        match self.pointer(db, &settings, path).await? {
            Pointer::Leads(item) if item == hold.item => return Ok(Cover::Old),
            Pointer::Leads(_) => return Ok(Cover::Unproved("its import is not recorded yet")),
            Pointer::Unmapped => {
                return Ok(Cover::Unproved("no library folder shows the new file"));
            }
            Pointer::Unreadable => return Ok(Cover::Unproved("the new file cannot be read")),
            Pointer::Foreign => {}
        }
        let import = arr::import_of(&self.http, arr, &hold.kind, media, file, path).await?;
        let ours = match import {
            Some(import) => {
                let dropped = Some(import.dropped.as_str());
                downloads::job_of(db, arr.id, &import.download_id, dropped).await?
            }
            None => None,
        };
        let known = match ours {
            Some(job) => {
                db.torrent_job(job).await?.is_some()
                    || db.history_entry(job).await?.is_some()
                    || db.job_dir(job).await?.is_some()
            }
            None => false,
        };
        Ok(if known {
            Cover::Unproved("its import is not recorded yet")
        } else {
            Cover::Elsewhere
        })
    }

    /// Ends the holds of files below library folder `folder`, which `arr` deleted with all
    /// its files.
    pub(super) async fn drop_holds_under(
        &self,
        db: &Db,
        arr: &Arr,
        folder: &str,
    ) -> Result<(), Failure> {
        let folder = format!("{}/", folder.trim_end_matches('/'));
        for hold in db.holds_of(arr.id).await? {
            if hold.path.starts_with(&folder) && db.release_hold(hold.id).await? {
                self.dropped(db, arr, hold.item).await?;
            }
        }
        Ok(())
    }

    /// Deletes `item` if nobody needs it any more. A hosted one is left to its own cleanup.
    async fn dropped(&self, db: &Db, arr: &Arr, item: ItemId) -> Result<(), Failure> {
        if db.delete_unowned(item).await? {
            tracing::info!(arr = %arr.name, item = %item, "deleted a file its Arr replaced");
        }
        Ok(())
    }

    /// Looks at every hold of `arrs` again.
    pub(super) async fn settle_all(&self, arrs: &[&Arr]) {
        let db = self.queue.db();
        for arr in arrs {
            match db.holds_of(arr.id).await {
                Ok(holds) if holds.is_empty() => continue,
                Ok(_) => {}
                Err(error) => {
                    tracing::warn!(reason = %error, "reading files held for a replacement failed");
                    return;
                }
            }
            let _writing = db.write_permit().await;
            let settled = match self.in_flight(arr).await {
                Ok(flight) => self.settle_holds(db, arr, None, flight.as_ref()).await,
                Err(error) => Err(error.into()),
            };
            match settled {
                Ok(0) => {}
                Ok(left) => {
                    tracing::debug!(arr = %arr.name, files = left, "files wait for the proof of their replacement");
                }
                Err(Failure::Retry(reason) | Failure::Drop(reason)) => {
                    tracing::debug!(arr = %arr.name, reason, "could not check what replaced the held files");
                }
            }
        }
    }

    /// What `arr` still works on; `None` when its queue is too long to read in full.
    pub(super) async fn in_flight(&self, arr: &Arr) -> Result<Option<InFlight>, arr::Error> {
        let queue = arr_queue::queue(&self.http, arr).await?;
        Ok(queue.completeness.is_complete().then(|| InFlight {
            any: !queue.entries.is_empty(),
            media: queue.entries.into_iter().flat_map(|e| e.media).collect(),
        }))
    }

    /// What `path`, as an Arr names it, holds.
    pub(super) async fn pointer(
        &self,
        db: &Db,
        settings: &Settings,
        path: &str,
    ) -> Result<Pointer, Failure> {
        let Some(local) = library::local(&settings.imports.library_dirs, path) else {
            return Ok(Pointer::Unmapped);
        };
        let resolver = PointerResolver::load(db, settings)
            .await
            .map_err(Failure::Retry)?;
        let read = tokio::task::spawn_blocking(move || match resolver.pointed(&local) {
            Ok(Some(item)) => Pointer::Leads(item),
            // It answers the same for a path where nothing is.
            Ok(None) if std::fs::metadata(&local).is_ok_and(|m| m.is_file()) => Pointer::Foreign,
            Ok(None) | Err(_) => Pointer::Unreadable,
        });
        read.await.map_err(|e| Failure::Retry(e.to_string()))
    }
}

impl InFlight {
    /// Whether nothing on its way can be for `media`.
    fn nothing_for(&self, kind: &str, media: &[i64]) -> bool {
        if media.is_empty() {
            return !self.any;
        }
        !self
            .media
            .iter()
            .any(|(k, id)| *k == kind && media.contains(id))
    }
}

/// The files of Arr `arr` that `which` names, with the download each came from.
async fn owned(
    db: &Db,
    arr: Uuid,
    which: &OwnedFile,
) -> Result<Vec<(ArrOwner, Option<JobId>)>, infinidysk_db::Error> {
    let mut found = Vec::new();
    for owner in db.owners(arr).await? {
        let named = match which {
            OwnedFile::File { id, path } => match owner.file_id {
                Some(own) => own == *id,
                None => owner.path == *path,
            },
            OwnedFile::Path(path) => owner.path == *path,
            OwnedFile::Under(_) => false,
        };
        if named {
            let jobs = db.owner_jobs(owner.item).await?;
            let job = jobs.into_iter().find(|(id, _)| *id == arr);
            found.push((owner, job.map(|(_, job)| job)));
        }
    }
    Ok(found)
}
