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
use std::sync::{Arc, PoisonError};

use infinidysk_arr::library::Holder;
use infinidysk_arr::webhook::{File, Media};
use infinidysk_arr::{self as arr, Arr, Profile, library as arr_library, queue as arr_queue};
use infinidysk_core::{ItemId, JobId};
use infinidysk_db::{ArrOwner, Db, HELD_BY_REPAIR, OwnedFile, ReplacementHold, Superseded, now_ms};
use tokio::sync::OnceCell;
use uuid::Uuid;

use super::reconcile::{Linked, made_by, root_populated};
use super::webhook::Failure;
use super::{Discovery, MISSING, UPGRADE, downloads};
use crate::config::Settings;
use crate::library::{self, PointerResolver};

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

/// What the library folders of the settings show. What reads a pointer is loaded once for an
/// event or a look at many files.
pub(super) struct Links<'a> {
    pub db: &'a Db,
    settings: Settings,
    resolver: OnceCell<Arc<PointerResolver>>,
}

impl Links<'_> {
    /// What `path`, as an Arr names it, holds.
    pub(super) async fn at(&self, path: &str) -> Result<Pointer, Failure> {
        let Some(local) = library::local(&self.settings.imports.library_dirs, path) else {
            return Ok(Pointer::Unmapped);
        };
        let load = async || {
            let resolver = PointerResolver::load(self.db, &self.settings).await;
            resolver.map(Arc::new).map_err(Failure::Retry)
        };
        let resolver = Arc::clone(self.resolver.get_or_try_init(load).await?);
        let read = tokio::task::spawn_blocking(move || match resolver.pointed(&local) {
            Ok(Some(item)) => Pointer::Leads(item),
            // It answers the same for a path where nothing is.
            Ok(None) if std::fs::metadata(&local).is_ok_and(|m| m.is_file()) => Pointer::Foreign,
            Ok(None) | Err(_) => Pointer::Unreadable,
        });
        read.await.map_err(|e| Failure::Retry(e.to_string()))
    }

    /// Whether nothing is at `path`, in a library folder that is there.
    pub(super) async fn is_gone(&self, path: &str) -> bool {
        let dirs = &self.settings.imports.library_dirs;
        let Some(local) = library::local(dirs, path) else {
            return false;
        };
        let found = tokio::fs::symlink_metadata(&local).await;
        found.is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
            && root_populated(dirs, &local).await
    }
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
    /// The Arr does not know the episode or movie any more.
    Gone,
    Unproved(&'static str),
}

/// The downloads an Arr still works on, read in full.
struct InFlight {
    media: HashSet<(&'static str, i64)>,
    any: bool,
    linked: Option<Linked>,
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

/// Why a hold waits while nothing here shows the new file of the Arr, and while it cannot be
/// read.
const UNSEEN: &str = "no library folder shows the new file";
const UNREADABLE: &str = "the new file cannot be read";

/// What a person can do about a hold that waits because of `why`.
fn advice(why: &str) -> Option<&'static str> {
    match why {
        UNSEEN => Some(
            "infinidysk cannot see the new file, because its folder is not in your library \
             folders. Add it in the settings.",
        ),
        UNREADABLE => Some(
            "infinidysk cannot read the new file. Check that your library folder is mounted and \
             readable.",
        ),
        _ => None,
    }
}

impl Discovery {
    /// The library folders as the settings are now.
    pub(super) async fn links<'a>(&self, db: &'a Db) -> Links<'a> {
        Links {
            db,
            settings: self.config.read().await.settings().clone(),
            resolver: OnceCell::new(),
        }
    }

    /// What a person can do about hold `id`, where the last look at it tells.
    pub(crate) fn advice(&self, id: Uuid) -> Option<&'static str> {
        self.advised
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&id)
            .copied()
    }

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
            self.unmix(db, arr, file.id, &file.path).await?;
            let which = super::webhook::which(file.id, &file.path);
            for (owner, job) in db.owners_named(arr.id, &which).await? {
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
                if !self.hold(db, arr, &owner, job, &served, UPGRADE).await? {
                    return Err(Failure::Retry("the owner of a file changed".to_owned()));
                }
            }
        }
        Ok(())
    }

    /// Holds the item of `owner`, which `arr` no longer lists, and takes it from the Arr,
    /// unless the owner changed since.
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
        self.hold(db, arr, owner, job, &served, MISSING)
            .await
            .map(drop)
    }

    /// `false`, changing nothing, when the owner changed since it was read.
    async fn hold(
        &self,
        db: &Db,
        arr: &Arr,
        owner: &ArrOwner,
        job: Option<JobId>,
        media: &[i64],
        reason: &str,
    ) -> Result<bool, Failure> {
        let why = Superseded {
            kind: kind(arr).unwrap_or_default(),
            media,
            reason,
            at: now_ms(),
        };
        let writing = db.write_permit().await;
        let held = db.hold_owner(arr.id, owner, job, &why).await?.is_some();
        drop(writing);
        if held {
            tracing::info!(
                arr = %arr.name, item = %owner.item, reason,
                "keeping a file its Arr let go until what replaces it is proved"
            );
        }
        Ok(held)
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
            let (file, path) = (owner.file_id, &owner.path);
            let found = arr::media_of(&self.http, arr, kind, &download, file, path).await?;
            ids.extend(found);
        }
        Ok(ids.into_iter().collect())
    }

    /// Looks at the holds that an import for `media` can end. What is not proved now is
    /// looked at again after every discovery.
    pub(super) async fn settle_now(&self, arr: &Arr, media: &Media, links: &Links<'_>) {
        let settled = async {
            let mut holds = links.db.replacement_holds(None, Some(arr.id)).await?;
            holds.retain(|hold| {
                hold.kind == media.kind && hold.media.iter().any(|id| media.ids.contains(id))
            });
            self.settle_holds(arr, &holds, None, links).await
        };
        if let Err(reason) = settled.await {
            tracing::debug!(arr = %arr.name, %reason, "could not check what an import replaced");
        }
    }

    /// Looks at every hold of `arr`; returns how many are left. `linked` is what its library
    /// links lead to, where the caller read them.
    pub(super) async fn settle_every(
        &self,
        db: &Db,
        arr: &Arr,
        linked: Option<Linked>,
    ) -> Result<usize, Failure> {
        let holds = db.replacement_holds(None, Some(arr.id)).await?;
        if holds.is_empty() {
            return Ok(0);
        }
        let flight = self.in_flight(arr, linked).await?;
        self.settle_holds(arr, &holds, flight.as_ref(), &self.links(db).await)
            .await
    }

    /// Ends those of `holds`, all of `arr`, whose media other files cover now, and deletes what
    /// nobody needs any more. `flight` says what is still on its way, for files that went
    /// without a replacement. Returns how many are left.
    async fn settle_holds(
        &self,
        arr: &Arr,
        holds: &[ReplacementHold],
        flight: Option<&InFlight>,
        links: &Links<'_>,
    ) -> Result<usize, Failure> {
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
        let mut left = 0;
        for hold in holds {
            let holders = now.get(hold.kind.as_str());
            if !self.settle_hold(arr, hold, holders, flight, links).await? {
                left += 1;
            }
        }
        Ok(left)
    }

    /// Whether `hold` ended.
    async fn settle_hold(
        &self,
        arr: &Arr,
        hold: &ReplacementHold,
        holders: Option<&BTreeMap<i64, Holder>>,
        flight: Option<&InFlight>,
        links: &Links<'_>,
    ) -> Result<bool, Failure> {
        let db = links.db;
        let advised = || self.advised.lock().unwrap_or_else(PoisonError::into_inner);
        advised().remove(&hold.id);
        // Without an episode or movie to ask for, only the links tell that the Arr has the file
        // after all.
        if hold.media.is_empty()
            && let Some(file) = flight.and_then(|flight| flight.linked.as_ref()?.get(&hold.item))
        {
            let _writing = db.write_permit().await;
            let (id, path) = (file.id, &file.path);
            return Ok(!self.is_disputed(arr.id, id)
                && db.link_owner(arr.id, hold.item, id, path, None).await?
                && db.end_idle_hold(hold).await?);
        }
        // Without a word why the file went, it was removed unless something may replace it.
        let removed =
            hold.reason == MISSING && flight.is_some_and(|flight| flight.nothing_for(hold));
        if hold.media.is_empty() && !removed {
            return Ok(false);
        }
        let (mut covers, mut old, mut gone) = (Vec::new(), 0, 0);
        for id in &hold.media {
            let holder = holders.and_then(|holders| holders.get(id));
            match self.cover(arr, hold, *id, holder, links).await? {
                Cover::Ours(item, file) => covers.push((item, file)),
                Cover::Elsewhere => {}
                Cover::Nothing if removed => {}
                // Nothing can replace it any more, as far as its whole queue shows.
                Cover::Gone if flight.is_some() => gone += 1,
                Cover::Old => old += 1,
                Cover::Nothing | Cover::Gone => return Ok(false),
                Cover::Unproved(why) => {
                    if let Some(advice) = advice(why) {
                        advised().insert(hold.id, advice);
                    }
                    tracing::debug!(arr = %arr.name, item = %hold.item, reason = why, "a held file waits for its replacement");
                    return Ok(false);
                }
            }
        }
        // A repair holds a file its Arr still has. The Arr can have forgotten just the episode,
        // such as after a new numbering.
        if gone > 0
            && hold.reason == HELD_BY_REPAIR
            && let Some(file) = hold.file_id
            && arr_library::file_path(&self.http, arr, &hold.kind, file)
                .await?
                .is_some()
        {
            (old, gone) = (old + gone, 0);
        }
        let _writing = db.write_permit().await;
        if old > 0 {
            // The Arr has the file after all, as when a repair was stopped before its delete.
            // A repair that still runs can send the delete any time, so its hold stays.
            return Ok(old + gone == hold.media.len() && db.end_idle_hold(hold).await?);
        }
        if !db.release_covered(hold, &covers).await? {
            return Ok(false);
        }
        if db.delete_unowned(hold.item).await? {
            tracing::info!(arr = %arr.name, item = %hold.item, "deleted a file its Arr replaced");
        }
        Ok(true)
    }

    async fn cover(
        &self,
        arr: &Arr,
        hold: &ReplacementHold,
        media: i64,
        holder: Option<&Holder>,
        links: &Links<'_>,
    ) -> Result<Cover, Failure> {
        let db = links.db;
        let (file, path) = match holder {
            Some(Holder::File { id, path }) => (*id, path),
            Some(Holder::NoFile) => return Ok(Cover::Nothing),
            Some(Holder::NoMedia) => return Ok(Cover::Gone),
            None => return Ok(Cover::Unproved("the Arr was not asked")),
        };
        let which = OwnedFile::File {
            id: file,
            path: path.clone(),
        };
        let owners = db.owners_named(arr.id, &which).await?;
        let recorded = owners.iter().find(|(o, _)| o.file_id == Some(file));
        let recorded = recorded.map(|(owner, _)| owner.item);
        let ours = |item| {
            if item == hold.item {
                Cover::Old
            } else {
                Cover::Ours(item, file)
            }
        };
        // Where the link can be seen it comes first. An event can be lost, the Arr can lose its
        // record of a file and find it again, and our record can name another file: none of
        // that may cost the file the library entry leads to.
        match (links.at(path).await?, recorded) {
            (Pointer::Leads(item), Some(recorded)) if item == recorded => return Ok(ours(item)),
            (Pointer::Leads(_), _) if self.is_disputed(arr.id, file) => {
                return Ok(Cover::Unproved("its import is not confirmed yet"));
            }
            (Pointer::Leads(item), _) => {
                let Some(item) = db.item(item).await? else {
                    return Ok(Cover::Unproved("the new file leads to nothing"));
                };
                let made = made_by(db, &item).await?;
                let _writing = db.write_permit().await;
                let linked = db.link_owner(arr.id, item.id, file, path, made).await?;
                return Ok(if linked {
                    ours(item.id)
                } else {
                    Cover::Unproved("the library is being converted")
                });
            }
            // It may lead to the held file as well.
            (Pointer::Unreadable, _) => {
                return Ok(Cover::Unproved(UNREADABLE));
            }
            // No link shows more than the records: there is no library folder here, or the Arr
            // copied the file.
            (Pointer::Unmapped | Pointer::Foreign, _) if hold.file_id == Some(file) => {
                return Ok(Cover::Old);
            }
            (Pointer::Unmapped | Pointer::Foreign, Some(recorded)) => return Ok(ours(recorded)),
            (Pointer::Unmapped, None) => return Ok(Cover::Unproved(UNSEEN)),
            // A file of another client, or one somebody added by hand.
            (Pointer::Foreign, None) => {}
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
        for hold in db.replacement_holds(None, Some(arr.id)).await? {
            if hold.path.starts_with(&folder) {
                let _writing = db.write_permit().await;
                db.end_hold(hold.id, true).await?;
            }
        }
        Ok(())
    }

    /// Looks at every hold of `arrs` again.
    pub(super) async fn settle_all(&self, arrs: &[&Arr]) {
        let db = self.queue.db();
        for arr in arrs {
            match self.settle_every(db, arr, None).await {
                Ok(0) => {}
                Ok(left) => {
                    tracing::debug!(arr = %arr.name, files = left, "files wait for the proof of their replacement");
                }
                Err(reason) => {
                    tracing::debug!(arr = %arr.name, %reason, "could not check what replaced the held files");
                }
            }
        }
    }

    /// What `arr` still works on; `None` when its queue is too long to read in full.
    async fn in_flight(
        &self,
        arr: &Arr,
        linked: Option<Linked>,
    ) -> Result<Option<InFlight>, arr::Error> {
        let queue = arr_queue::queue(&self.http, arr).await?;
        Ok(queue.completeness.is_complete().then(|| InFlight {
            any: !queue.entries.is_empty(),
            media: queue.entries.into_iter().flat_map(|e| e.media).collect(),
            linked,
        }))
    }
}

impl InFlight {
    /// Whether nothing on its way can be for what `hold` keeps. Without an episode or movie
    /// that takes a look at the library links as well, see `settle_hold`.
    fn nothing_for(&self, hold: &ReplacementHold) -> bool {
        if hold.media.is_empty() {
            return !self.any && self.linked.is_some();
        }
        !self
            .media
            .iter()
            .any(|(kind, id)| *kind == hold.kind && hold.media.contains(id))
    }
}
