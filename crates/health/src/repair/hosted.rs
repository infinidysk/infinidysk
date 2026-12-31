//! Repairs through an Arr that can replace a file with a torrent
//! (`infinidysk-lab:docs/media-lifecycle.md` §3).
//!
//! Such a repair holds the broken file before its first call that can make the Arr let it
//! go. The Arr then reports a delete by hand, and without the hold that would take the file
//! before its replacement is proved. The wait for a torrent job ends with that job: while it
//! may still arrive nothing more is asked of the Arr, once it failed for good nothing else is
//! tried. Either way the file comes back into view and a person decides.

use infinidysk_arr as arr;
use infinidysk_core::{InfoHash, JobId};
use infinidysk_db::replacements::{Awaited, Download};
use infinidysk_db::torrents::{TorrentJob, TorrentState};
use infinidysk_db::{ArrOwner, HELD_BY_REPAIR, HealthStatus, Item, Superseded, now_ms};

use super::HIDDEN_WAIT_MS;
use crate::{Arr, Error, Health, Writing};

/// How the torrent a hidden file waits for stands.
pub(super) enum Wait {
    /// It waits for none, or something else is on its way as well.
    NoTorrent,
    /// It may still arrive.
    Pending,
    /// It will not, for this reason.
    Failed(String),
}

fn failed(job: &TorrentJob) -> bool {
    matches!(job.state, TorrentState::Failed | TorrentState::Cancelled)
}

/// Whether the Arr can still import `job`: it is worked on, or its client is still offered it.
/// One that a person took out of the queue brings nothing any more.
fn may_arrive(job: &TorrentJob) -> bool {
    !failed(job) && (job.state.is_active() || job.client_visible)
}

/// What a person reads about a replacement that failed.
fn why_failed(job: &TorrentJob, arr: &Arr) -> String {
    // A job that a person removed can still name what it last waited for.
    let error = job.last_error.as_deref();
    let error = error.filter(|_| job.state == TorrentState::Failed);
    let reason = error.unwrap_or("it was removed");
    format!(
        "the replacement torrent failed: {} Retry it, or remove it from the queue of {} and \
         choose another release",
        reason.trim_end_matches('.').to_owned() + ".",
        arr.name
    )
}

impl Health {
    /// Whether what replaces a file of `arr` can be a torrent.
    async fn can_get_torrents(&self, arr: &Arr) -> Result<bool, Error> {
        Ok((self.torrent_client)(arr.id) || self.db.has_torrent_work(arr.id).await?)
    }

    /// Holds `item` for its replacement, before a call that can take it from `arr`.
    pub(super) async fn protect(
        &self,
        item: &Item,
        arr: &Arr,
        owner: &arr::Owner,
        job: Option<JobId>,
    ) -> Result<(), Error> {
        let (kind, media) = owner.searches();
        if !matches!(kind, "episode" | "movie") || !self.can_get_torrents(arr).await? {
            return Ok(());
        }
        let owners = self.db.item_owners(item.id).await?;
        let recorded = owners.into_iter().find(|(id, _)| *id == arr.id);
        let file = recorded.map_or_else(
            || {
                let (id, path) = owner.file();
                ArrOwner {
                    item: item.id,
                    file_id: id,
                    path: path.to_owned(),
                    remap_pending: false,
                }
            },
            |(_, owner)| owner,
        );
        let why = Superseded {
            kind,
            media,
            reason: HELD_BY_REPAIR,
            at: now_ms(),
        };
        self.db.hold_before(arr.id, &file, job, &why).await?;
        Ok(())
    }

    /// Whether `item` is held because `arr` replaced it, not because of a repair: whatever
    /// that Arr holds now is not this file, so a repair must not delete it. Another Arr can
    /// still have the file and want a repair.
    pub(super) async fn is_superseded(&self, item: &Item, arr: &Arr) -> Result<bool, Error> {
        let holds = self
            .db
            .replacement_holds(Some(item.id), Some(arr.id))
            .await?;
        Ok(holds.iter().any(|hold| hold.reason != HELD_BY_REPAIR))
    }

    /// Whether a delete that went to an Arr which holds `item` still waits for its search.
    pub(super) async fn has_fallback(&self, item: &Item) -> Result<bool, Error> {
        for hold in self.db.replacement_holds(Some(item.id), None).await? {
            let pending = self.db.pending_fallback(item.id, hold.instance).await?;
            if pending.is_some() {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The torrent job `arr` means by `download`: the one in its queue, else the only one it
    /// can have imported from.
    async fn torrent_of(&self, arr: &Arr, download: &str) -> Result<Option<TorrentJob>, Error> {
        let download = download.trim();
        let hash: Option<InfoHash> = (download.len() == 40)
            .then(|| download.parse().ok())
            .flatten();
        let Some(hash) = hash else {
            return Ok(None);
        };
        Ok(match self.db.torrent_in_queue(arr.id, hash).await? {
            Some(job) => Some(job),
            None => self.db.torrent_for_arr(arr.id, hash, None).await?,
        })
    }

    /// `download` with the torrent job it means.
    pub(super) async fn awaited<'a>(
        &self,
        arr: &Arr,
        download: Option<&'a str>,
    ) -> Result<Awaited<'a>, Error> {
        let Some(id) = download else {
            return Ok(Awaited(None));
        };
        let job = self.torrent_of(arr, id).await?.map(|job| job.id);
        Ok(Awaited(Some(Download { id, job })))
    }

    /// Why a repair must not wait for `download`, which `arr` has queued for `item`: that
    /// torrent failed, or an earlier request waited for it already.
    pub(super) async fn no_wait_for(
        &self,
        item: &Item,
        arr: &Arr,
        download: Option<&str>,
        waits: bool,
    ) -> Result<Option<String>, Error> {
        let Some(download) = download else {
            return Ok(None);
        };
        let Some(job) = self.torrent_of(arr, download).await? else {
            return Ok(None);
        };
        if failed(&job) {
            return Ok(Some(why_failed(&job, arr)));
        }
        if !waits && self.db.waited_for_torrent(item.id, arr.id, job.id).await? {
            return Ok(Some(format!(
                "the replacement torrent in the queue of {} did not finish in time; it can \
                 still arrive",
                arr.name
            )));
        }
        Ok(None)
    }

    /// How the torrent hidden `item` waits for stands. Notes the one `arr` took since.
    pub(super) async fn torrent_wait(
        &self,
        item: &Item,
        status: HealthStatus,
        arr: &Arr,
        owner: &arr::Owner,
        job: Option<JobId>,
        writing: &mut Writing,
    ) -> Result<Wait, Error> {
        let Some(hidden_until) = status.hidden_until else {
            return Ok(Wait::NoTorrent);
        };
        if !self.can_get_torrents(arr).await? {
            return Ok(Wait::NoTorrent);
        }
        let requested = hidden_until.saturating_sub(HIDDEN_WAIT_MS);
        let attempt = self
            .db
            .hiding_replacement(item.id, arr.id, requested)
            .await?;
        let known = match attempt {
            Some(attempt) => self.db.awaited_torrent(attempt).await?,
            None => None,
        };
        let known = match known {
            Some(job) => self.db.torrent_job(job).await?,
            None => None,
        };
        if known.as_ref().is_some_and(may_arrive) {
            return Ok(Wait::Pending);
        }
        // What else the Arr has for the file decides.
        let broken = job.map(|job| job.to_string());
        let queued = self
            .released(writing, async {
                arr::Replacement::open(&self.http, arr, broken.as_deref(), owner, self.arr_wait)
                    .await?
                    .underway()
                    .await
            })
            .await;
        let download = match queued {
            Ok(None) => None,
            Ok(Some(arr::Underway::Queued { download: Some(id) })) => Some(id),
            // Several, or it has another file already.
            Ok(Some(_)) => return Ok(Wait::NoTorrent),
            Err(error) => {
                tracing::debug!(target: crate::TARGET, path = %item.path, arr = %arr.name, reason = %error, "could not read what the Arr has queued");
                // Nothing is asked of the Arr for a file whose replacement is not known.
                return Ok(Wait::Pending);
            }
        };
        let queued = match &download {
            Some(id) => self.torrent_of(arr, id).await?,
            None => None,
        };
        match (queued, download, known) {
            (Some(job), Some(id), _) if may_arrive(&job) => {
                if let Some(attempt) = attempt {
                    let awaited = Awaited(Some(Download {
                        id: &id,
                        job: Some(job.id),
                    }));
                    self.db.await_download(attempt, awaited).await?;
                }
                Ok(Wait::Pending)
            }
            (Some(job), ..) | (None, None, Some(job)) if failed(&job) => {
                Ok(Wait::Failed(why_failed(&job, arr)))
            }
            // A download of another client, one that was taken out of the queue, or nothing.
            _ => Ok(Wait::NoTorrent),
        }
    }
}
