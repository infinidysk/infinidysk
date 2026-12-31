//! Torrent jobs: a debrid service fetches a torrent, and its files are published beside
//! those of NZB jobs (`infinidysk-lab:plans/torrent-build.md` §6).
//!
//! The database holds everything a job needs to go on, so a restart continues at any point.
//! [`Torrents::drive`] looks at the stored state, does the next step and stores what came of
//! it. Only one task drives a job at a time. A pause, a removal or a retry changes the
//! stored job, and the result of a step that began before changes nothing any more.
//!
//! - `submit` takes a torrent and answers whether it was refused.
//! - `acquire` gets it into the account and has its files chosen there.
//! - `select` decides which files a job publishes, and under which names.
//! - `verify` reads a few bytes before anything is published.
//! - `publish` reserves the folder, writes the handoff, commits and reads back.

mod acquire;
mod publish;
mod select;
mod submit;
#[cfg(test)]
mod tests;
mod verify;

use std::collections::{HashMap, HashSet};
use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use futures_util::FutureExt as _;
use infinidysk_core::torrent::{Manifest, Metainfo, Source};
use infinidysk_core::{JobId, media};
use infinidysk_db::torrents::{AccountState, TorrentJob, TorrentStamp, TorrentState};
use infinidysk_db::{Change, Db, now_ms};
use infinidysk_debrid::{Account, Accounts, RemoteState, Service};
use tokio::sync::{Notify, Semaphore};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use uuid::Uuid;

pub use publish::{Committed, CommittedReader, PublishHold, ReadBackError};
pub use submit::{Input, NewTorrent, SubmitError, Submitted};

use crate::Queue;
use select::{Choice, Policy, choose};
use submit::Asked;

/// Config key holding the pause of all torrent work, `true` or absent.
const PAUSED_KEY: &str = "torrents.paused";
/// Jobs worked on at once. Most of the time they wait for a service.
const CONCURRENCY: usize = 4;
/// Upper bound on idle sleeps while there are unfinished jobs.
const POLL: Duration = Duration::from_secs(5);
/// Unfinished jobs looked at in one round.
// ponytail: jobs past this many wait until older ones finish. Page through them if anyone
// has that many downloads at once.
const SCAN: i64 = 2_000;
/// Jobs of one account that are asked about together, through a listing.
const LISTING_FROM: usize = 4;
/// A listing can be ten minutes old, so a job is looked up by itself this often.
const DIRECT_MS: i64 = 5 * 60 * 1000;
/// Attempts to read or publish the files before a person has to look: about a day.
const MAX_ATTEMPTS: u32 = 60;
/// Attempts with short waits, about two minutes together, for files that a service calls
/// complete before it can deliver them.
const SHOWING: u32 = 6;

/// How long the worker waits for what. Tests shorten it.
#[derive(Clone, Copy, Debug)]
struct Timing {
    /// How long a submission waits for the service's answer.
    answer: Duration,
    /// The first wait for something that is about to show, doubled up to a minute.
    glance: Duration,
    /// The wait after a failed attempt, doubled up to `backoff_most`.
    backoff: Duration,
    backoff_most: Duration,
    /// How long a new item may be unknown to the service that made it.
    settle: Duration,
    /// How long an add without a clear answer is searched for.
    search: Duration,
    /// A download without progress for this long has failed.
    stall: Duration,
    /// How long a job waits for an account that is suspended or not in the settings.
    held: Duration,
    /// How long new downloads wait when the account is full and names no time.
    full: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            answer: Duration::from_secs(20),
            glance: Duration::from_secs(2),
            backoff: Duration::from_secs(30),
            backoff_most: Duration::from_mins(30),
            settle: Duration::from_mins(2),
            search: Duration::from_mins(10),
            stall: Duration::from_hours(24),
            held: Duration::from_mins(1),
            full: Duration::from_mins(5),
        }
    }
}

fn ms(duration: Duration) -> i64 {
    i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)
}

/// `base`, doubled `attempts` times, up to `most`.
fn doubled(base: Duration, attempts: u32, most: Duration) -> Duration {
    base.saturating_mul(1_u32.checked_shl(attempts).unwrap_or(u32::MAX))
        .min(most)
}

/// Why a step of a job did not get it further.
#[derive(Debug)]
enum Stop {
    /// Somebody changed the job, so what this step found no longer counts.
    Stale,
    /// Nothing is wrong. The service needs time.
    Rest,
    /// Again after this long, for this reason.
    Wait(Duration, String),
    /// The account cannot be used until somebody changes that. An accepted job waits.
    Held(String),
    /// Something failed. Each wait is longer than the last.
    Backoff(String),
    /// It cannot go on without a person.
    End(String),
    /// As [`Self::End`], and the remote item is of no more use.
    Lost(String),
    Db(infinidysk_db::Error),
}

impl From<infinidysk_db::Error> for Stop {
    fn from(error: infinidysk_db::Error) -> Self {
        Self::Db(error)
    }
}

impl From<crate::service::Error> for Stop {
    fn from(error: crate::service::Error) -> Self {
        match error {
            crate::service::Error::Db(error) => Self::Db(error),
            other => Self::Backoff(other.to_string()),
        }
    }
}

type Step<T = ()> = Result<T, Stop>;

/// What a running job shows beside its stored state. Lost at a restart without harm.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Live {
    /// Bytes per second and connected seeds of the service's download.
    pub speed: u64,
    pub seeds: u32,
    /// Files whose bytes were read so far before publishing, and how many will be.
    pub checked: usize,
    pub to_check: usize,
}

#[derive(Clone, Copy, Debug, Default)]
struct Watched {
    live: Live,
    /// Unix milliseconds before which the service is not asked about the job again.
    next: i64,
    /// When the job was last looked up by itself.
    direct: i64,
}

/// The jobs that are worked on right now.
#[derive(Clone, Default)]
struct Busy(Arc<Mutex<HashSet<JobId>>>);

/// Jobs one task works on. They are free again however the task ends.
struct Working {
    busy: Busy,
    ids: Vec<JobId>,
}

impl Busy {
    fn ids(&self) -> MutexGuard<'_, HashSet<JobId>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Takes those of `ids` that nobody works on; `None` when there are none.
    fn take(&self, ids: impl IntoIterator<Item = JobId>) -> Option<Working> {
        let mut busy = self.ids();
        let ids: Vec<JobId> = ids.into_iter().filter(|id| busy.insert(*id)).collect();
        drop(busy);
        (!ids.is_empty()).then(|| Working {
            busy: self.clone(),
            ids,
        })
    }
}

impl Drop for Working {
    fn drop(&mut self) {
        let mut busy = self.busy.ids();
        for id in &self.ids {
            busy.remove(id);
        }
    }
}

/// The torrent jobs and their worker.
pub struct Torrents {
    queue: Arc<Queue>,
    db: Db,
    accounts: Arc<Accounts>,
    reader: Arc<dyn CommittedReader>,
    wake: Notify,
    paused: AtomicBool,
    busy: Busy,
    watched: Mutex<HashMap<JobId, Watched>>,
    /// Media kinds the Arrs owning each lowercased category through a torrent client import.
    owners: Mutex<Arc<HashMap<String, Vec<media::Kind>>>>,
    /// Verification reads at once, over all jobs.
    probes: Semaphore,
    timing: Timing,
    /// Ends every task below for good.
    stopping: CancellationToken,
    tasks: TaskTracker,
    #[cfg(test)]
    crash: tests::Crash,
}

impl Torrents {
    /// Publishes through `queue`, whose folders and handoffs the jobs share. `reader` reads a
    /// published file the way a player does. Call [`Self::restore`], then [`Self::run`].
    pub fn new(
        queue: Arc<Queue>,
        accounts: Arc<Accounts>,
        reader: Arc<dyn CommittedReader>,
    ) -> Self {
        Self {
            db: queue.db().clone(),
            queue,
            accounts,
            reader,
            wake: Notify::new(),
            paused: AtomicBool::new(false),
            busy: Busy::default(),
            watched: Mutex::default(),
            owners: Mutex::default(),
            probes: Semaphore::new(verify::AT_ONCE),
            timing: Timing::default(),
            stopping: CancellationToken::new(),
            tasks: TaskTracker::new(),
            #[cfg(test)]
            crash: tests::Crash::default(),
        }
    }

    /// Loads the stored pause. Call before [`Self::run`] and before accepting submissions.
    pub async fn restore(&self) -> Result<(), infinidysk_db::Error> {
        let config = self.db.config().await?;
        let paused = config.iter().any(|(k, v)| k == PAUSED_KEY && v == "true");
        self.paused.store(paused, Ordering::Relaxed);
        Ok(())
    }

    /// Changes which media kinds a category must hold because of its torrent clients. The
    /// rules for NZBs apply to it as well.
    pub fn set_owners(&self, owners: HashMap<String, Vec<media::Kind>>) {
        *self.owners.lock().unwrap_or_else(PoisonError::into_inner) = Arc::new(owners);
    }

    // --- What people and clients change

    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Relaxed)
    }

    /// Holds or releases all local torrent work, stored before it takes effect. A download
    /// that runs at a service goes on there.
    pub async fn set_paused(&self, paused: bool) -> Result<(), infinidysk_db::Error> {
        if paused {
            self.db.write_config(&[(PAUSED_KEY, "true")], &[]).await?;
        } else {
            self.db.write_config(&[], &[PAUSED_KEY]).await?;
            if self.is_paused() {
                self.db.restart_torrent_clocks(now_ms()).await?;
            }
        }
        self.paused.store(paused, Ordering::Relaxed);
        self.db.notify(Change::Torrents);
        self.wake.notify_one();
        Ok(())
    }

    /// Holds or releases unfinished jobs; returns how many there were.
    pub async fn pause(&self, ids: &[JobId], paused: bool) -> Result<u64, infinidysk_db::Error> {
        let changed = self.db.pause_torrents(ids, paused, now_ms()).await?;
        self.wake.notify_one();
        Ok(changed)
    }

    /// Starts a failed job again where it can go on; `None` when it did not fail.
    pub async fn retry(&self, id: JobId) -> Result<Option<TorrentJob>, infinidysk_db::Error> {
        let job = self.db.retry_torrent(id, now_ms()).await?;
        self.watched().remove(&id);
        self.wake.notify_one();
        Ok(job)
    }

    /// Ends the offer of client `client`'s jobs among `ids`, as the client asked. One that is
    /// not published yet is cancelled and its outputs go. A published one keeps its files.
    /// Returns the jobs it changed; again for the same ids, none.
    pub async fn detach(
        &self,
        client: Uuid,
        ids: &[JobId],
    ) -> Result<Vec<TorrentJob>, infinidysk_db::Error> {
        // Publishing writes and commits under this lock, so a job is either cancelled before
        // its first output or detached after its commit.
        let _hold = self.queue.hold_publishing().await;
        let jobs = self.db.detach_torrents(client, ids, now_ms()).await?;
        self.undo_cancelled(&jobs).await;
        Ok(jobs)
    }

    /// Takes jobs off every list, as the admin asked. Otherwise as [`Self::detach`].
    pub async fn remove(&self, ids: &[JobId]) -> Result<Vec<TorrentJob>, infinidysk_db::Error> {
        let _hold = self.queue.hold_publishing().await;
        let jobs = self.db.remove_torrents(ids, now_ms()).await?;
        self.undo_cancelled(&jobs).await;
        Ok(jobs)
    }

    /// The caller holds the publish lock.
    async fn undo_cancelled(&self, jobs: &[TorrentJob]) {
        for job in jobs {
            self.watched().remove(&job.id);
            if job.state == TorrentState::Cancelled && job.reserved {
                self.undo(job).await;
            }
        }
        // For what could not be undone, and for changes at the service without an answer.
        self.wake.notify_one();
    }

    // --- What they show

    /// What the worker knows about a job right now beside its stored state.
    pub fn live(&self, id: JobId) -> Live {
        self.watched().get(&id).copied().unwrap_or_default().live
    }

    /// What is worth knowing about a job that is no failure, for a person.
    pub async fn notes(&self, job: &TorrentJob) -> Result<Vec<String>, infinidysk_db::Error> {
        let account = self.db.debrid_account(job.account).await?;
        let stored = account.and_then(|a| a.service.parse().ok());
        let service = self.accounts.get(job.account).map(|a| a.service());
        let (Some(service), Some(manifest)) = (service.or(stored), job.manifest) else {
            return Ok(Vec::new());
        };
        let manifest = self.db.torrent_manifest(manifest).await?;
        let Some(manifest) = manifest.and_then(|(_, data)| Manifest::decode(&data).ok()) else {
            return Ok(Vec::new());
        };
        let choice = self.choose(job, &manifest, service).await;
        let lost = choice.map_or(0, |c| c.lost_subtitles);
        Ok((lost > 0)
            .then(|| {
                format!(
                    "Published without the {lost} subtitle files of this torrent: Real-Debrid \
                     delivers only video and audio files."
                )
            })
            .into_iter()
            .collect())
    }

    // --- The worker

    /// Works on jobs as they become due, until [`Self::stop`].
    pub async fn run(self: &Arc<Self>) {
        let work = self.tasks.track_future(self.work());
        self.stopping.run_until_cancelled(work).await;
    }

    /// Ends the worker and every submission where they are, and waits until none of them
    /// uses the database any more. The next start goes on from what is stored.
    pub async fn stop(&self) {
        self.stopping.cancel();
        self.tasks.close();
        self.tasks.wait().await;
    }

    async fn work(self: &Arc<Self>) {
        let mut running = JoinSet::new();
        loop {
            self.settle_ended(now_ms()).await;
            let idle = self.start_due(&mut running).await;
            tokio::select! {
                Some(_) = running.join_next() => {}
                () = self.wake.notified() => {}
                () = tokio::time::sleep(idle) => {}
            }
        }
    }

    /// How long to sleep when no job is due. While every job ended and is settled, only a
    /// submission or a retry gives work, and both wake the worker.
    async fn idle(&self) -> Duration {
        const NOTHING: Duration = Duration::from_hours(1);
        let unsettled = self.db.unsettled_torrents(i64::MAX).await;
        let settled = unsettled.is_ok_and(|jobs| jobs.is_empty());
        let held = self.is_paused() || {
            let any = infinidysk_db::torrents::TorrentQuery::default();
            matches!(self.db.torrent_page(&any).await, Ok((_, 0)))
        };
        if settled && held { NOTHING } else { POLL }
    }

    /// Starts tasks for due jobs as far as there is room. Returns how long nothing is due.
    async fn start_due(self: &Arc<Self>, running: &mut JoinSet<()>) -> Duration {
        if self.is_paused() {
            return self.idle().await;
        }
        let now = now_ms();
        let due = match self.db.due_torrents(now, SCAN).await {
            Ok(due) => due,
            Err(error) => {
                tracing::warn!(reason = %error, "could not read the torrent jobs");
                return POLL;
            }
        };
        if due.is_empty() {
            return self.idle().await;
        }
        let mut idle = POLL;
        let mut polls: HashMap<Uuid, Vec<TorrentJob>> = HashMap::new();
        for job in due {
            let watched = self.watched().get(&job.id).copied().unwrap_or_default();
            if watched.next > now {
                let wait = Duration::from_millis((watched.next - now).cast_unsigned());
                idle = idle.min(wait);
                continue;
            }
            let recent = now - watched.direct < DIRECT_MS;
            if job.state == TorrentState::Downloading && recent {
                polls.entry(job.account).or_default().push(job);
            } else {
                self.start(running, vec![job]);
            }
        }
        for jobs in polls.into_values() {
            if jobs.len() < LISTING_FROM {
                for job in jobs {
                    self.start(running, vec![job]);
                }
            } else {
                self.start(running, jobs);
            }
        }
        idle
    }

    /// Works on one job, or asks about several downloads of one account, in a task of its
    /// own. Leaves out what is being worked on, and everything while there is no room.
    fn start(self: &Arc<Self>, running: &mut JoinSet<()>, mut jobs: Vec<TorrentJob>) {
        if running.len() >= CONCURRENCY {
            return;
        }
        let Some(working) = self.busy.take(jobs.iter().map(|job| job.id)) else {
            return;
        };
        jobs.retain(|job| working.ids.contains(&job.id));
        let torrents = Arc::clone(self);
        let work = self.tasks.track_future(async move {
            let _working = working;
            if jobs.len() > 1 {
                torrents.ask_together(jobs).await;
            } else {
                for job in jobs {
                    torrents.drive(job, None, None).await;
                }
            }
        });
        infinidysk_nntp::spawn_named_in(running, "torrent-job", work);
    }

    fn watched(&self) -> MutexGuard<'_, HashMap<JobId, Watched>> {
        self.watched.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Changes what a job shows. Only for a job that is worked on.
    fn show(&self, id: JobId, change: impl FnOnce(&mut Live)) {
        change(&mut self.watched().entry(id).or_default().live);
    }

    /// Does step after step until the job has to wait or ended. The caller marked it as
    /// worked on. `layout` is the torrent's own file list, when the caller has it. `asked`
    /// is told as soon as it is clear whether the job was accepted.
    async fn drive(&self, mut job: TorrentJob, layout: Option<Manifest>, asked: Option<&Asked>) {
        let _writing = self.db.write_permit().await;
        while job.state.is_active() && !job.paused && !self.is_paused() {
            let step = AssertUnwindSafe(self.step(&mut job, layout.as_ref()));
            let stop = match step.catch_unwind().await {
                Ok(Ok(())) => None,
                Ok(Err(stop)) => Some(stop),
                Err(_) => {
                    tracing::error!(job = %job.id, "a step of a torrent job crashed");
                    Some(Stop::End(
                        "Internal error while working on the torrent.".to_owned(),
                    ))
                }
            };
            if let Some(stop) = stop {
                self.stopped(&job, stop, asked).await;
                return;
            }
            // Its files are known and wanted: nothing can refuse it at once any more.
            if past(job.state, TorrentState::Resolving)
                && let Some(asked) = asked
            {
                asked.accept();
            }
            match self.db.torrent_job(job.id).await {
                Ok(Some(now)) => job = now,
                Ok(None) => return,
                Err(error) => {
                    self.stopped(&job, Stop::Db(error), asked).await;
                    return;
                }
            }
        }
        if !job.state.is_active() {
            self.watched().remove(&job.id);
        }
    }

    async fn step(&self, job: &mut TorrentJob, layout: Option<&Manifest>) -> Step {
        match job.state {
            TorrentState::Submitted | TorrentState::Adding => self.acquire(job, layout).await,
            TorrentState::Resolving => self.resolve(job, layout).await,
            TorrentState::Downloading => self.watch(job).await,
            TorrentState::Verifying | TorrentState::Publishing => self.publish(job).await,
            TorrentState::Completed | TorrentState::Failed | TorrentState::Cancelled => {
                Err(Stop::Stale)
            }
        }
    }

    /// Stores why a job does not go on now. `job` is as the last step left it, so nothing is
    /// stored once somebody else changed it.
    async fn stopped(&self, job: &TorrentJob, stop: Stop, asked: Option<&Asked>) {
        let (stamp, now) = (job.stamp(), now_ms());
        let stop = match stop {
            Stop::Backoff(reason)
                if past(job.state, TorrentState::Downloading) && job.attempts >= MAX_ATTEMPTS =>
            {
                Stop::End(reason)
            }
            // Nothing was started, so whoever asks may as well take another release now.
            Stop::Held(reason) if job.intent.is_none() && asked.is_some_and(Asked::is_waiting) => {
                Stop::End(reason)
            }
            Stop::Held(reason) => Stop::Wait(self.timing.held, reason),
            stop => stop,
        };
        let stored = match stop {
            Stop::Stale | Stop::Held(_) => return,
            Stop::Rest => {
                self.rest(job);
                if past(job.state, TorrentState::Adding)
                    && let Some(asked) = asked
                {
                    asked.accept();
                }
                return;
            }
            Stop::Wait(after, reason) => {
                let until = now.saturating_add(ms(after));
                self.db.delay_torrent(&stamp, until, &reason, now).await
            }
            Stop::Backoff(reason) => {
                if job.last_error.as_deref() != Some(&reason) {
                    tracing::warn!(job = %job.id, %reason, "torrent job interrupted; trying again later");
                }
                let failed = if past(job.state, TorrentState::Downloading) {
                    job.attempts.saturating_sub(SHOWING)
                } else {
                    job.attempts
                };
                let after = doubled(self.timing.backoff, failed, self.timing.backoff_most);
                let until = now.saturating_add(ms(after));
                self.db.delay_torrent(&stamp, until, &reason, now).await
            }
            Stop::End(ref reason) | Stop::Lost(ref reason) => {
                let answer = asked.and_then(Asked::take);
                tracing::warn!(job = %job.id, %reason, "torrent job failed");
                let ended = if matches!(stop, Stop::Lost(_)) && answer.is_none() {
                    self.db.lose_torrent(&stamp, reason, now).await
                } else {
                    let refused = answer.is_some();
                    self.db.fail_torrent(&stamp, reason, refused, now).await
                };
                // Whatever was sent before is settled: the answer to it is why this ends, or
                // the search for it is over.
                let ended = match (ended, job.intent) {
                    (Ok(true), Some((_, sent))) => {
                        self.db.settle_ended_torrent(job.id, sent, None).await
                    }
                    (ended, _) => ended,
                };
                self.watched().remove(&job.id);
                if let Some(answer) = answer {
                    // Nobody listens any more: the job is in the list with its reason.
                    let _ = answer.send(Err(reason.clone()));
                }
                ended
            }
            Stop::Db(error) => Err(error),
        };
        if let Err(error) = stored {
            // Nothing was stored, so this keeps the job from being tried again at once.
            tracing::warn!(job = %job.id, reason = %error, "could not store the state of a torrent job");
            let next = now.saturating_add(ms(self.timing.backoff));
            self.watched().entry(job.id).or_default().next = next;
        }
    }

    /// Asks about the job again later: often at first, seldom once it is old.
    fn rest(&self, job: &TorrentJob) {
        let now = now_ms();
        let after = match (now - job.generation) / 1000 {
            ..20 => self.timing.glance,
            20..120 => POLL,
            120..600 => Duration::from_secs(15),
            600..21_600 => Duration::from_mins(1),
            _ => Duration::from_mins(5),
        };
        self.watched().entry(job.id).or_default().next = now.saturating_add(ms(after));
    }

    /// Finishes what jobs that ended left open: outputs of a cancelled publication, and
    /// changes at a service whose outcome is unknown. `due` is the time to go by.
    async fn settle_ended(&self, due: i64) {
        let jobs = match self.db.unsettled_torrents(due).await {
            Ok(jobs) => jobs,
            Err(error) => {
                tracing::warn!(reason = %error, "could not read the ended torrent jobs");
                return;
            }
        };
        for job in jobs {
            let next = self.watched().get(&job.id).map_or(0, |w| w.next);
            if next > now_ms() {
                continue;
            }
            let Some(_working) = self.busy.take([job.id]) else {
                continue;
            };
            // Nobody can retry a job that no list shows.
            let given_up = job.state == TorrentState::Cancelled
                || !(job.client_visible || job.history_visible);
            let undone = !(job.reserved && given_up) || {
                let _hold = self.queue.hold_publishing().await;
                self.undo(&job).await
            };
            let settled = job.intent.is_none() || self.settle(&job).await;
            if undone && settled {
                self.watched().remove(&job.id);
            } else {
                let next = now_ms().saturating_add(ms(self.timing.backoff));
                self.watched().entry(job.id).or_default().next = next;
            }
        }
    }

    // --- Shared by the steps

    /// The account of a job, unless it is suspended or not in the settings.
    fn account(&self, job: &TorrentJob) -> Step<Account> {
        if job.account.is_nil() {
            return Err(Stop::End(submit::NO_ACCOUNT.to_owned()));
        }
        let Some(account) = self.accounts.get(job.account) else {
            let reason = "The debrid account of this job is not in the settings.";
            return Err(Stop::Held(reason.to_owned()));
        };
        match account.suspension() {
            Some(why) => Err(Stop::Held(sentence(&why.to_string()))),
            None => Ok(account),
        }
    }

    async fn source(&self, id: JobId) -> Step<Source> {
        let stored = self.db.torrent_source(id).await?;
        let source = match stored {
            Some(data) => crate::service::blocking(move || Source::decode(&data).ok()).await,
            None => None,
        };
        source.ok_or_else(|| Stop::End("The stored torrent of this job is damaged.".to_owned()))
    }

    /// Chooses the files of a job by the rules as they are now.
    async fn choose(
        &self,
        job: &TorrentJob,
        manifest: &Manifest,
        service: Service,
    ) -> Result<Choice, String> {
        let rules = self.queue.rules();
        let policy = Policy {
            service,
            selection: job.selection.as_deref(),
            kinds: &self.kinds(&job.category),
            blocklist: &rules.blocklist,
            release: &select::folder(&job.name),
        };
        choose(manifest, &policy).await
    }

    /// Media kinds the Arrs owning `category` import, through either kind of client.
    fn kinds(&self, category: &str) -> Vec<media::Kind> {
        let category = category.to_lowercase();
        let rules = self.queue.rules();
        let owners = Arc::clone(&self.owners.lock().unwrap_or_else(PoisonError::into_inner));
        let mut kinds: Vec<media::Kind> = [rules.owners.get(&category), owners.get(&category)]
            .into_iter()
            .flatten()
            .flatten()
            .copied()
            .collect();
        kinds.sort_unstable();
        kinds.dedup();
        kinds
    }

    /// What an error of the service means for a job. An error of an add or a selection goes
    /// through [`Self::refused_change`] first.
    fn on_error(&self, error: &infinidysk_debrid::Error) -> Stop {
        use infinidysk_debrid::Error as E;
        let reason = sentence(&error.to_string());
        match error {
            E::NotCached | E::Refused(_) => Stop::End(reason),
            E::Gone => Stop::Lost(reason),
            E::Unauthorized | E::Plan(_) | E::Suspended(_) => Stop::Held(reason),
            E::Throttled { after } => Stop::Wait(*after, reason),
            E::Quota { until } => Stop::Wait(self.until(*until), reason),
            E::Busy => Stop::Wait(self.timing.full, reason),
            E::Changed | E::Unavailable(_) | E::Timeout | E::Malformed(_) => Stop::Backoff(reason),
        }
    }

    /// How long until `at`, Unix seconds, or a usual time when nobody named one.
    fn until(&self, at: Option<i64>) -> Duration {
        let left = at.map_or(0, |at| at.saturating_mul(1000).saturating_sub(now_ms()));
        Duration::from_millis(left.max(0).cast_unsigned()).max(self.timing.full)
    }

    /// Holds the account's new downloads until `after` from now, which ends by itself. An
    /// account that is suspended or disabled stays as it is.
    // ponytail: `Db::hold_account_for_quota` does this in one statement. Call it here once
    // storage has it; until then a suspension at the same moment could be overwritten.
    async fn hold_account(&self, id: Uuid, after: Duration, reason: &str) -> Step {
        let state = self.db.debrid_account(id).await?.map(|a| a.state);
        if matches!(state, Some(AccountState::Ready | AccountState::Quota)) {
            let now = now_ms();
            let until = Some(now.saturating_add(ms(after)));
            self.db
                .set_debrid_account_state(id, AccountState::Quota, Some(reason), until, now)
                .await?;
        }
        Ok(())
    }
}

/// Where an item is, for the worker.
enum Phase {
    /// The service does not know the files yet.
    Unknown,
    Unselected,
    Running {
        done: u64,
        total: u64,
        speed: u64,
        seeds: u32,
    },
    Ready,
    /// It will never be ready, in the service's words.
    Ended(String),
}

/// The one place that reads [`RemoteState`]. Only these two ends are bad: anything else can
/// still become ready, also when it went back.
fn phase(state: &RemoteState) -> Phase {
    match *state {
        RemoteState::Resolving => Phase::Unknown,
        RemoteState::NeedsSelection => Phase::Unselected,
        RemoteState::Downloading {
            done,
            total,
            speed,
            seeds,
        } => Phase::Running {
            done,
            total,
            speed,
            seeds,
        },
        RemoteState::Complete => Phase::Ready,
        RemoteState::Expired => {
            Phase::Ended("the debrid service no longer keeps the files of this torrent".to_owned())
        }
        RemoteState::Failed(ref why) => Phase::Ended(why.clone()),
    }
}

/// `text` as a sentence of its own.
fn sentence(text: &str) -> String {
    let mut chars = text.chars();
    let first: String = chars
        .next()
        .into_iter()
        .flat_map(char::to_uppercase)
        .collect();
    let end = if text.ends_with(['.', '!', '?']) {
        ""
    } else {
        "."
    };
    format!("{first}{}{end}", chars.as_str())
}

/// The file list of a stored torrent, when it holds one.
async fn stored_layout(source: &Source) -> Option<Manifest> {
    let torrent = source.torrent()?.to_vec();
    crate::service::blocking(move || Some(layout_of(&Metainfo::parse(&torrent).ok()?))).await
}

fn layout_of(metainfo: &Metainfo) -> Manifest {
    Manifest {
        hash: metainfo.hash,
        name: metainfo.name.clone(),
        files: metainfo.files.clone(),
        indexed: true,
    }
}

/// Whether an active job is further than `state`.
const fn past(now: TorrentState, state: TorrentState) -> bool {
    now as i16 > state as i16
}

/// Takes over the stamp a write of this step returned.
fn moved(job: &mut TorrentJob, to: TorrentStamp) {
    job.state = to.state;
    job.generation = to.generation;
}
