//! Taking a torrent from a client or a person, and telling them at once when it is refused.

use std::sync::{Arc, Mutex, PoisonError};

use infinidysk_core::torrent::{self, Magnet, Manifest, Metainfo, Source};
use infinidysk_core::{JobId, blob, name::fold};
use infinidysk_db::now_ms;
use infinidysk_db::torrents::{NewTorrentJob, TorrentJob, TorrentOrigin, TorrentSubmission};
use infinidysk_debrid::Suspension;
use tokio::sync::oneshot;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::{TorrentState, Torrents, Working, sentence, stored_layout};
use crate::service::blocking;

pub(super) const NO_ACCOUNT: &str =
    "No debrid account is chosen for this download client. Choose one in the settings.";

/// What somebody submits. Untrusted.
#[derive(Clone, Copy)]
pub enum Input<'a> {
    Magnet(&'a str),
    /// The content of a torrent file.
    File(&'a [u8]),
}

/// A torrent to fetch, with what its client or a person decided about it.
#[derive(Clone, Copy)]
pub struct NewTorrent<'a> {
    pub input: Input<'a>,
    pub origin: TorrentOrigin,
    /// The client login it came through; `None` when added by hand.
    pub client: Option<Uuid>,
    /// The one Arr proved to use that login.
    pub arr_instance: Option<Uuid>,
    /// The debrid account to use. A client without one refuses every torrent.
    pub account: Option<Uuid>,
    /// Whether the service may download what it does not hold. Until somebody chose, every
    /// torrent is refused.
    pub downloads: Option<bool>,
    pub category: &'a str,
    /// Wanted torrent indexes, from a person; `None` leaves it to the rules.
    pub selection: Option<&'a [u32]>,
}

/// An accepted torrent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Submitted {
    pub job: TorrentJob,
    /// The client had this torrent already, so nothing new was started.
    pub existing: bool,
}

/// Why a torrent was not accepted. The text tells a person what to do.
#[derive(Debug, thiserror::Error)]
pub enum SubmitError {
    /// Not a torrent we can read. No job was stored.
    #[error("{}", sentence(&.0.to_string()))]
    Invalid(#[from] torrent::Error),
    /// The client is still offered this torrent with other files. No job was stored.
    #[error("{0}")]
    Conflict(&'static str),
    /// The policy or the service refused it. Job `job` keeps the reason in the history, and
    /// no client sees it.
    #[error("{reason}")]
    Refused { job: JobId, reason: String },
    #[error("The torrent could not be stored.")]
    Blob(#[from] blob::Error),
    #[error(transparent)]
    Db(#[from] infinidysk_db::Error),
}

/// A submission that waits for the outcome. Whoever takes the sender answers it. After that,
/// or once the submission stopped waiting, the job was accepted.
pub(super) struct Asked(Mutex<Option<oneshot::Sender<Result<(), String>>>>);

impl Asked {
    pub(super) fn take(&self) -> Option<oneshot::Sender<Result<(), String>>> {
        let mut waiting = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        waiting.take().filter(|answer| !answer.is_closed())
    }

    pub(super) fn accept(&self) {
        if let Some(answer) = self.take() {
            let _ = answer.send(Ok(()));
        }
    }

    pub(super) fn is_waiting(&self) -> bool {
        let waiting = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        waiting.as_ref().is_some_and(|answer| !answer.is_closed())
    }
}

/// A submission after parsing.
struct Parsed {
    source: Source,
    encoded: Vec<u8>,
    name: String,
    layout: Option<Manifest>,
}

fn parse(input: Input<'_>) -> Result<Parsed, SubmitError> {
    let (source, name, layout) = match input {
        Input::Magnet(link) => {
            let source = Source::from(Magnet::parse(link)?);
            let name = source.magnet().name.clone();
            (source, name, None)
        }
        Input::File(bytes) => {
            let metainfo = Metainfo::parse(bytes)?;
            let layout = metainfo.manifest();
            (Source::from(&metainfo), Some(metainfo.name), Some(layout))
        }
    };
    let encoded = source.encode()?;
    let name = name.unwrap_or_else(|| source.magnet().hash.to_string());
    Ok(Parsed {
        source,
        encoded,
        name,
        layout,
    })
}

impl Torrents {
    /// Stores a torrent and asks the service for it. Waits up to 20 seconds, so a definite
    /// refusal is the answer and the client can take another release. A job whose outcome is
    /// not known by then is accepted, and any later refusal stays visible as a failure.
    ///
    /// The same torrent with the same files again returns the job the client has. Never
    /// starts a download at the service unless `downloads` allows it.
    pub async fn submit(self: &Arc<Self>, new: NewTorrent<'_>) -> Result<Submitted, SubmitError> {
        let parsed = match new.input {
            Input::Magnet(_) => parse(new.input),
            // Up to 10 MB to hash and compress.
            Input::File(bytes) => {
                let bytes = bytes.to_vec();
                blocking(move || parse(Input::File(&bytes))).await
            }
        };
        let parsed = match parsed {
            Ok(parsed) => parsed,
            Err(error) => {
                tracing::warn!(reason = %error, "torrent refused");
                return Err(error);
            }
        };
        let id = JobId::new();
        // The worker must not take the job before this call did.
        let working = self.busy.take([id]);
        let lost_trackers = parsed.source.magnet().lost_trackers;
        let stored = self
            .db
            .submit_torrent(&NewTorrentJob {
                id,
                created_at: now_ms(),
                origin: new.origin,
                client: new.client,
                arr_instance: new.arr_instance,
                info_hash: parsed.source.magnet().hash,
                account: new.account.unwrap_or_default(),
                // Without its trackers a download may never end. The service can still have
                // the torrent.
                downloads: new.downloads == Some(true) && !lost_trackers,
                category: new.category,
                name: &parsed.name,
                selection: new.selection,
                total_bytes: parsed
                    .layout
                    .iter()
                    .flat_map(|l| &l.files)
                    .map(|f| f.size)
                    .sum(),
                source: &parsed.encoded,
                change: None,
            })
            .await?;
        let job = match stored {
            TorrentSubmission::Created(job) => job,
            TorrentSubmission::Existing(job) => {
                return Ok(Submitted {
                    job,
                    existing: true,
                });
            }
            TorrentSubmission::Conflict(job) => {
                let reason = "This torrent is in the list already, with other files or on \
                              another account. Remove it there first.";
                tracing::warn!(job = %job.id, %reason, "torrent refused");
                return Err(SubmitError::Conflict(reason));
            }
        };
        if let Some(reason) = self.policy(&new, &job, parsed.layout.as_ref()).await {
            tracing::warn!(job = %id, %reason, "torrent refused");
            self.db
                .fail_torrent(&job.stamp(), &reason, true, now_ms())
                .await?;
            return Err(SubmitError::Refused { job: id, reason });
        }
        if self.is_paused() {
            return Ok(Submitted {
                job,
                existing: false,
            });
        }
        self.admit(job, parsed.layout, working).await
    }

    /// Why this torrent is refused, whatever the service would say, and also while all torrent
    /// work is paused.
    async fn policy(
        &self,
        new: &NewTorrent<'_>,
        job: &TorrentJob,
        layout: Option<&Manifest>,
    ) -> Option<String> {
        let Some(id) = new.account else {
            return Some(NO_ACCOUNT.to_owned());
        };
        if new.downloads.is_none() {
            return Some(
                "Choose in the settings whether this download client may start downloads at \
                 the debrid service. Until then it refuses every torrent."
                    .to_owned(),
            );
        }
        let Some(account) = self.accounts.get(id) else {
            return Some(
                "The debrid account of this download client is not in the settings.".to_owned(),
            );
        };
        match account.suspension() {
            // Checked in a moment, and the job can wait for that.
            None | Some(Suspension::Unchecked) => {}
            Some(why) => return Some(sentence(&why.to_string())),
        }
        self.choose(job, layout?, account.service()).await.err()
    }

    /// Asks the service in a task of its own, so an add that takes long is not cut off when
    /// the submission stops waiting.
    async fn admit(
        self: &Arc<Self>,
        job: TorrentJob,
        layout: Option<Manifest>,
        working: Option<Working>,
    ) -> Result<Submitted, SubmitError> {
        let (answer, mut outcome) = oneshot::channel();
        let asked = Arc::new(Asked(Mutex::new(Some(answer))));
        let id = job.id;
        let until = Instant::now() + self.timing.answer;
        // A new id, so nobody else works on it.
        let ended = match &working {
            Some(working) => working.ended.clone(),
            None => CancellationToken::new(),
        };
        let torrents = Arc::clone(self);
        let task = Arc::clone(&asked);
        let work = async move {
            if let Some(working) = &working {
                working.run(torrents.ask(job, layout, &task, until)).await;
            }
            drop(working);
            task.accept();
            torrents.wake.notify_one();
        };
        let work = self.stopping.clone().run_until_cancelled_owned(work);
        infinidysk_nntp::spawn_named("torrent-submission", self.tasks.track_future(work));
        let given_up = async {
            tokio::select! {
                () = tokio::time::sleep_until(until) => {}
                () = self.stopping.cancelled() => {}
                () = ended.cancelled() => {}
            }
        };
        let refused = tokio::select! {
            // The task ended without an answer only when it crashed.
            outcome = &mut outcome => outcome.unwrap_or(Ok(())),
            () = given_up => match asked.take() {
                Some(_) => Ok(()),
                // A refusal is being stored right now.
                None => outcome.await.unwrap_or(Ok(())),
            },
        };
        if let Err(reason) = refused {
            return Err(SubmitError::Refused { job: id, reason });
        }
        let job = self.db.torrent_job(id).await?;
        let job = job.ok_or(infinidysk_db::Error::Corrupt("a new torrent job is gone"))?;
        Ok(Submitted {
            job,
            existing: false,
        })
    }

    /// Drives a new job. While the submission waits, tries again as soon as the job is due.
    async fn ask(&self, job: TorrentJob, layout: Option<Manifest>, asked: &Asked, until: Instant) {
        let id = job.id;
        let mut next = Some(job);
        while let Some(job) = next.take() {
            self.drive(job, layout.clone(), Some(asked)).await;
            let Ok(Some(job)) = self.db.torrent_job(id).await else {
                return;
            };
            // Until its files are known, any of these can still end in a refusal.
            let open = matches!(
                job.state,
                TorrentState::Submitted | TorrentState::Adding | TorrentState::Resolving
            );
            if !open || job.paused || !asked.is_waiting() {
                return;
            }
            let watched = self.watched().get(&id).map_or(0, |w| w.next);
            let wait = job.retry_at.unwrap_or(0).max(watched) - now_ms();
            let wait = std::time::Duration::from_millis(wait.max(0).cast_unsigned());
            if Instant::now() + wait >= until {
                return;
            }
            tokio::time::sleep(wait).await;
            next = Some(job);
        }
    }
}

/// The torrent's own file list, from what the caller has or what was stored.
pub(super) async fn layout_from(given: Option<&Manifest>, source: &Source) -> Option<Manifest> {
    match given {
        Some(layout) => Some(layout.clone()),
        None => stored_layout(source).await,
    }
}

/// Whether a job still has the name it got because its magnet link had none.
pub(super) fn is_unnamed(job: &TorrentJob) -> bool {
    fold(&job.name) == job.info_hash.to_string()
}
