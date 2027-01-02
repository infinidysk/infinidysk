//! Taking a torrent from a client or a person, and telling them at once when it is refused.

use std::sync::{Arc, Mutex, PoisonError};

use infinidysk_core::torrent::{self, Magnet, Manifest, Metainfo, Source};
use infinidysk_core::{JobId, blob, name::fold};
use infinidysk_db::now_ms;
use infinidysk_db::torrents::{NewTorrentJob, TorrentJob, TorrentOrigin, TorrentSubmission};
use infinidysk_debrid::Suspension;
use tokio::sync::oneshot;
use tokio::time::Instant;
use uuid::Uuid;

use super::select::NEEDS_FILE;
use super::{Torrents, Working, can_be_refused, sentence, stored_layout};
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

/// Whether another submission of a new job's torrent was told yes about it. Locked while the
/// job's own submission waits for the service.
pub(super) type Told = Arc<tokio::sync::Mutex<bool>>;

/// An accepted torrent.
#[derive(Clone, Debug)]
pub struct Submitted {
    pub job: TorrentJob,
    /// The client had this torrent already, so nothing new was started.
    pub existing: bool,
    told: Told,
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

/// Reads a submission. A torrent file is up to 10 MB to hash and compress, so not on a
/// worker of the runtime.
async fn read(input: Input<'_>) -> Result<Parsed, SubmitError> {
    let parsed = match input {
        Input::Magnet(_) => parse(input),
        Input::File(bytes) => {
            let bytes = bytes.to_vec();
            blocking(move || parse(Input::File(&bytes))).await
        }
    };
    parsed.inspect_err(|error| tracing::warn!(reason = %error, "torrent refused"))
}

impl Parsed {
    /// The job of `new` for this torrent.
    fn job<'a>(&'a self, id: JobId, new: &NewTorrent<'a>) -> NewTorrentJob<'a> {
        let magnet = self.source.magnet();
        let files = self.layout.iter().flat_map(|layout| &layout.files);
        NewTorrentJob {
            id,
            created_at: now_ms(),
            origin: new.origin,
            client: new.client,
            arr_instance: new.arr_instance,
            info_hash: magnet.hash,
            account: new.account.unwrap_or_default(),
            // Without its trackers a download may never end. The service can still have the
            // torrent.
            downloads: new.downloads == Some(true) && !magnet.lost_trackers,
            category: new.category,
            name: &self.name,
            selection: new.selection,
            total_bytes: files.map(|f| f.size).sum(),
            source: &self.encoded,
        }
    }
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
    /// The same torrent with the same files again returns the job the client has, or the
    /// refusal when its first submission still waits and ends so. Never starts a download at
    /// the service unless `downloads` allows it.
    pub async fn submit(self: &Arc<Self>, new: NewTorrent<'_>) -> Result<Submitted, SubmitError> {
        let parsed = read(new.input).await?;
        let id = JobId::new();
        // The worker must not take the job before this call did.
        let working = self.busy.take_new(id);
        let told = Told::default();
        // Free when this call ends, however that is.
        let _waiting = Arc::clone(&told).lock_owned().await;
        {
            let mut open = self.submissions();
            // Those that nobody has any more.
            open.retain(|_, told| Arc::strong_count(told) > 1);
            open.insert(id, Arc::clone(&told));
        }
        let job = loop {
            let writing = self.db.write_permit().await;
            let stored = self.db.submit_torrent(&parsed.job(id, &new)).await?;
            drop(writing);
            match stored {
                TorrentSubmission::Created(job) => break job,
                TorrentSubmission::Existing(job) => {
                    if let Some(same) = self.same(job).await? {
                        return Ok(same);
                    }
                }
                TorrentSubmission::Conflict(job) => {
                    let reason = "This torrent is in the list already, with other files or on \
                                  another account. Remove it there first.";
                    tracing::warn!(job = %job.id, %reason, "torrent refused");
                    return Err(SubmitError::Conflict(reason));
                }
            }
        };
        if let Some(reason) = self.policy(&new, &job, parsed.layout.as_ref()).await {
            tracing::warn!(job = %id, %reason, "torrent refused");
            let _writing = self.db.write_permit().await;
            self.db
                .fail_torrent(&job.stamp(), &reason, true, now_ms())
                .await?;
            return Err(SubmitError::Refused { job: id, reason });
        }
        let job = if self.is_paused() {
            job
        } else {
            self.admit(job, parsed.layout, working).await?
        };
        Ok(Submitted {
            job,
            existing: false,
            told,
        })
    }

    /// Answers for a torrent that is `job` already. While the submission of that job waits for
    /// the service, so does this one, or its client would be told yes about a torrent that is
    /// refused a moment later. `None` when the job is no longer offered after that.
    async fn same(&self, job: TorrentJob) -> Result<Option<Submitted>, SubmitError> {
        let open = self.submissions().get(&job.id).cloned();
        let told = open.unwrap_or_default();
        let mut yes = told.lock().await;
        let Some(job) = self.db.torrent_job(job.id).await? else {
            return Ok(None);
        };
        if job.is_refused() {
            let reason = job.last_error.unwrap_or_default();
            return Err(SubmitError::Refused {
                job: job.id,
                reason,
            });
        }
        if !job.client_visible {
            return Ok(None);
        }
        *yes = true;
        drop(yes);
        Ok(Some(Submitted {
            job,
            existing: true,
            told,
        }))
    }

    /// Takes a new job back whose client did not wait for the answer. Returns whether it did:
    /// not once another submission of the same torrent was told yes.
    pub async fn take_back(
        &self,
        client: Uuid,
        new: &Submitted,
    ) -> Result<bool, infinidysk_db::Error> {
        // Another submission waits for this, and then finds no job and makes its own.
        let told = new.told.lock().await;
        if new.existing || *told {
            return Ok(false);
        }
        let _writing = self.db.write_permit().await;
        let gone = self.detach(client, &[new.job.id]).await?;
        drop(told);
        Ok(!gone.is_empty())
    }

    /// Refuses a torrent for a `reason` of its client, and keeps it in the history with it.
    /// The error says so, or why it could not be kept.
    pub async fn refuse(&self, new: NewTorrent<'_>, reason: String) -> SubmitError {
        let parsed = match read(new.input).await {
            Ok(parsed) => parsed,
            Err(error) => return error,
        };
        let id = JobId::new();
        let _writing = self.db.write_permit().await;
        if let Err(error) = self.db.refuse_torrent(&parsed.job(id, &new), &reason).await {
            return error.into();
        }
        tracing::warn!(job = %id, %reason, "torrent refused");
        SubmitError::Refused { job: id, reason }
    }

    /// Why debrid account `id` gets no torrents now; `None` when it does, or is about to be
    /// checked.
    fn account_fault(&self, id: Uuid) -> Option<String> {
        let Some(account) = self.accounts.get(id) else {
            return Some("The chosen debrid account is not in the settings.".to_owned());
        };
        match account.suspension() {
            // Checked in a moment, and the job can wait for that.
            None | Some(Suspension::Unchecked) => None,
            Some(why) => Some(sentence(&why.to_string())),
        }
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
        if let Some(fault) = self.account_fault(id) {
            return Some(fault);
        }
        let service = self.accounts.get(id)?.service();
        match layout {
            Some(layout) => self.choose(job, layout, service).await.err(),
            None => new.selection.map(|_| NEEDS_FILE.to_owned()),
        }
    }

    /// Asks the service in a task of its own, so an add that takes long is not cut off when
    /// the submission stops waiting.
    async fn admit(
        self: &Arc<Self>,
        job: TorrentJob,
        layout: Option<Manifest>,
        working: Working,
    ) -> Result<TorrentJob, SubmitError> {
        let (answer, mut outcome) = oneshot::channel();
        let asked = Arc::new(Asked(Mutex::new(Some(answer))));
        let id = job.id;
        let until = Instant::now() + self.timing.answer;
        let ended = working.ended.clone();
        let torrents = Arc::clone(self);
        let task = Arc::clone(&asked);
        let work = async move {
            let ask = Box::pin(torrents.ask(job, layout, &task, until));
            working.run(ask).await;
            drop(working);
            task.accept();
            torrents.wake.notify_one();
        };
        let stopping = self.stopping.clone();
        let work = async move { super::until(&stopping, Box::pin(work)).await };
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
        Ok(job.ok_or(infinidysk_db::Error::Corrupt("a new torrent job is gone"))?)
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
            if !can_be_refused(&job) || job.paused || self.is_paused() || !asked.is_waiting() {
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
