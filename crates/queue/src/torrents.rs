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

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use futures_util::FutureExt as _;
use infinidysk_core::torrent::{Manifest, Metainfo, Source};
use infinidysk_core::{JobId, media};
use infinidysk_db::torrents::{TorrentJob, TorrentStamp, TorrentState};
use infinidysk_db::{Change, Db, now_ms};
use infinidysk_debrid::{Account, Accounts, RemoteId, Service, Suspension};
use tokio::sync::{Notify, Semaphore};
use tokio::task::{AbortHandle, JoinSet};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use uuid::Uuid;

pub use publish::{Committed, CommittedReader, CommittedStrm, ReadBackError};
pub use submit::{Input, NewTorrent, SubmitError, Submitted};
pub use verify::places;

use crate::Queue;
use crate::service::{ImportReport, UNNAMED};
use select::{Choice, Policy, choose};
use submit::{Asked, Told};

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
/// Downloads of one account from which on one listing asks about all of them.
const LISTING_FROM: usize = 4;
/// Failed listings in a row after which one download is looked up by itself, to tell a
/// broken list from a service that is down.
const LISTING_TRIES: u32 = 3;
/// Failed attempts in a row before a person has to look: about a day.
const MAX_ATTEMPTS: u32 = 55;

/// How long the worker waits for what. Tests shorten it.
#[derive(Clone, Copy, Debug)]
struct Timing {
    /// How long a submission waits for the service's answer.
    answer: Duration,
    /// The first wait for something that is about to show. Later ones grow with the time it
    /// takes, up to a minute.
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
    /// The time Real-Debrid wants between two adds.
    between_adds: Duration,
    /// How long one read before or after publishing may take: a sample, or a whole file that a
    /// handoff copies.
    sample: Duration,
    copy: Duration,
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
            full: Duration::from_mins(15),
            between_adds: Duration::from_secs(20),
            sample: Duration::from_mins(2),
            copy: Duration::from_mins(5),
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
    /// The service took the torrent and starts it when it likes.
    Queued(String),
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
    /// The look that first found a download with neither new bytes nor a speed, Unix
    /// milliseconds, and how long it stood still at the last one. Between looks nobody knows.
    still_since: Option<i64>,
    pub idle_ms: u64,
    /// Files whose bytes were read so far before publishing, and how many will be.
    pub checked: usize,
    pub to_check: usize,
}

#[derive(Clone, Copy, Debug, Default)]
struct Watched {
    live: Live,
    /// Unix milliseconds before which the service is not asked about the job again.
    next: i64,
    /// The last listing did not settle the job, so it is looked up by itself.
    alone: bool,
}

/// How listing an account goes.
#[derive(Clone, Copy, Debug, Default)]
struct Listing {
    /// In a row.
    failures: u32,
    /// Until this time, Unix milliseconds, each download is looked up by itself.
    next: i64,
}

/// The jobs that are worked on right now, with what ends that work.
#[derive(Clone, Default)]
struct Busy(Arc<Mutex<HashMap<JobId, CancellationToken>>>);

/// Jobs one task works on. They are free again however the task ends.
struct Working {
    busy: Busy,
    ids: Vec<JobId>,
    /// Somebody ended one of the jobs, so the work on them ends where it is.
    ended: CancellationToken,
}

impl Busy {
    fn jobs(&self) -> MutexGuard<'_, HashMap<JobId, CancellationToken>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Takes those of `ids` that nobody works on; `None` when there are none.
    fn take(&self, ids: impl IntoIterator<Item = JobId>) -> Option<Working> {
        let ended = CancellationToken::new();
        let mut busy = self.jobs();
        let mut taken = Vec::new();
        for id in ids {
            if let Entry::Vacant(free) = busy.entry(id) {
                free.insert(ended.clone());
                taken.push(id);
            }
        }
        drop(busy);
        (!taken.is_empty()).then(|| Working {
            busy: self.clone(),
            ids: taken,
            ended,
        })
    }

    /// Takes a new id, which nobody else can know yet.
    fn take_new(&self, id: JobId) -> Working {
        let ended = CancellationToken::new();
        self.jobs().insert(id, ended.clone());
        Working {
            busy: self.clone(),
            ids: vec![id],
            ended,
        }
    }

    /// Ends the work on a job where it is. What was sent to a service stays recorded.
    fn end(&self, id: JobId) {
        if let Some(work) = self.jobs().get(&id) {
            work.cancel();
        }
    }
}

impl Working {
    /// Does `work` on these jobs until somebody ends one of them.
    async fn run(&self, work: impl Future<Output = ()>) {
        until(&self.ended, work).await;
    }
}

/// Does `work` until `end` is cancelled. It looks at that first each time, so nothing is sent
/// that got its turn in the same moment.
async fn until(end: &CancellationToken, work: impl Future<Output = ()>) {
    tokio::select! {
        biased;
        () = end.cancelled() => {}
        () = work => {}
    }
}

impl Drop for Working {
    fn drop(&mut self) {
        let mut busy = self.busy.jobs();
        for id in &self.ids {
            busy.remove(id);
        }
    }
}

/// The torrent jobs and their worker.
/// Torrents since start.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Stats {
    pub completed: u64,
    /// Refused ones are left out: nobody accepted them.
    pub failed: u64,
    /// Size of the completed ones.
    pub bytes: u64,
}

pub struct Torrents {
    queue: Arc<Queue>,
    db: Db,
    accounts: Arc<Accounts>,
    reader: Arc<dyn CommittedReader>,
    wake: Notify,
    paused: AtomicBool,
    busy: Busy,
    /// Submissions by their job, as long as somebody has them.
    submissions: Mutex<HashMap<JobId, Told>>,
    watched: Mutex<HashMap<JobId, Watched>>,
    /// Media kinds the Arrs owning each lowercased category through a torrent client import.
    owners: Mutex<Arc<HashMap<String, Vec<media::Kind>>>>,
    /// Verification reads at once, over all jobs.
    probes: Semaphore,
    /// When each Real-Debrid account takes the next add, Unix milliseconds.
    turns: Mutex<HashMap<Uuid, i64>>,
    /// Unix milliseconds. The last process may have added something right before it ended.
    started: i64,
    /// Accounts whose last listing failed.
    listings: Mutex<HashMap<Uuid, Listing>>,
    stats: Mutex<Stats>,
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
            submissions: Mutex::default(),
            watched: Mutex::default(),
            owners: Mutex::default(),
            probes: Semaphore::new(verify::AT_ONCE),
            turns: Mutex::default(),
            started: now_ms(),
            listings: Mutex::default(),
            stats: Mutex::default(),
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

    pub fn stats(&self) -> Stats {
        *self.counted()
    }

    fn counted(&self) -> MutexGuard<'_, Stats> {
        self.stats.lock().unwrap_or_else(PoisonError::into_inner)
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
            // The clocks first: with the pause gone and the clocks as they were, the time spent
            // paused would count as torrents that stand still.
            if self.is_paused() {
                self.db.restart_torrent_clocks(now_ms()).await?;
            }
            self.db.write_config(&[], &[PAUSED_KEY]).await?;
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
        self.withdrawn(&jobs).await;
        Ok(jobs)
    }

    /// Takes jobs off every list, as the admin asked. Otherwise as [`Self::detach`].
    pub async fn remove(&self, ids: &[JobId]) -> Result<Vec<TorrentJob>, infinidysk_db::Error> {
        let _hold = self.queue.hold_publishing().await;
        let jobs = self.db.remove_torrents(ids, now_ms()).await?;
        self.withdrawn(&jobs).await;
        Ok(jobs)
    }

    /// Ends the work on jobs that were just taken away, and takes back what a cancelled one
    /// wrote. The caller holds the publish lock.
    async fn withdrawn(&self, jobs: &[TorrentJob]) {
        // First all of them: an add that still waits for its turn is then never sent. A
        // published job is read back again, where it is now.
        for job in jobs {
            self.busy.end(job.id);
            self.watched().remove(&job.id);
        }
        for job in jobs {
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
        let mut service = self.accounts.get(job.account).map(|a| a.service());
        if service.is_none() {
            let stored = self.db.debrid_account(job.account).await?;
            service = stored.and_then(|a| a.service.parse().ok());
        }
        // TorBox delivers every file.
        let (Some(Service::RealDebrid), Some(manifest)) = (service, job.manifest) else {
            return Ok(Vec::new());
        };
        let manifest = self.db.torrent_manifest(manifest).await?;
        let manifest = manifest.and_then(|(_, data)| Manifest::decode(&data).ok());
        let choice = match &manifest {
            Some(manifest) => self.choose(job, manifest, Service::RealDebrid).await.ok(),
            None => None,
        };
        let lost = choice.map_or((0, 0), |c| (c.lost_subtitles, c.lost_media));
        let note = |count: usize, one: &str, many: &str, delivers: &str| {
            let files = if count == 1 { one } else { many };
            let text = format!(
                "Without {count} {files} of this torrent: Real-Debrid delivers only \
                 {delivers}."
            );
            (count > 0).then_some(text)
        };
        let subtitles = note(
            lost.0,
            "subtitle file",
            "subtitle files",
            "video and audio files",
        );
        let media = note(
            lost.1,
            "media file",
            "media files",
            "common video files and MP3, FLAC and M4A audio",
        );
        Ok(subtitles.into_iter().chain(media).collect())
    }

    // --- The worker

    /// Works on jobs as they become due, until [`Self::stop`].
    pub async fn run(self: &Arc<Self>) {
        until(&self.stopping, self.tasks.track_future(self.work())).await;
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
        let mut settling: Option<AbortHandle> = None;
        loop {
            if settling.as_ref().is_none_or(AbortHandle::is_finished) {
                settling = self.start_settling(&mut running).await;
            }
            let idle = self.start_due(&mut running).await;
            tokio::select! {
                Some(_) = running.join_next() => {}
                () = self.wake.notified() => {}
                () = tokio::time::sleep(idle) => {}
            }
        }
    }

    /// Starts one task that settles what ended jobs left open, if anything is due.
    async fn start_settling(self: &Arc<Self>, running: &mut JoinSet<()>) -> Option<AbortHandle> {
        let jobs = self.db.unsettled_torrents(now_ms()).await;
        let mut jobs = jobs
            .inspect_err(|error| {
                tracing::warn!(reason = %error, "could not read the ended torrent jobs");
            })
            .ok()?;
        jobs.retain(|job| {
            self.watched()
                .get(&job.id)
                .is_none_or(|w| w.next <= now_ms())
        });
        if jobs.is_empty() {
            return None;
        }
        let torrents = Arc::clone(self);
        let work = async move { torrents.settle_ended(jobs).await };
        let work = self.tasks.track_future(work);
        let task = infinidysk_nntp::spawn_named_in(running, "torrent-settle", work);
        Some(task)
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
        let mut downloads: HashMap<Uuid, Vec<(TorrentJob, bool)>> = HashMap::new();
        for job in due {
            let watched = self.watched().get(&job.id).copied().unwrap_or_default();
            let is_due = watched.next <= now;
            if !is_due {
                let wait = Duration::from_millis((watched.next - now).cast_unsigned());
                idle = idle.min(wait);
            }
            if job.state == TorrentState::Downloading && !watched.alone {
                let same = downloads.entry(job.account).or_default();
                same.push((job, is_due));
            } else if is_due {
                self.start(running, job);
            }
        }
        for (account, jobs) in downloads {
            let without_list = self.listings().get(&account).map_or(0, |l| l.next);
            let together = jobs.len() >= LISTING_FROM && without_list <= now;
            let (due, others): (Vec<_>, Vec<_>) = jobs.into_iter().partition(|(_, due)| *due);
            let due: Vec<TorrentJob> = due.into_iter().map(|(job, _)| job).collect();
            if together && !due.is_empty() {
                let others = others.into_iter().map(|(job, _)| job).collect();
                self.start_together(running, due, others);
            } else {
                for job in due {
                    self.start(running, job);
                }
            }
        }
        idle
    }

    /// Works on one job in a task of its own, unless somebody does or there is no room.
    fn start(self: &Arc<Self>, running: &mut JoinSet<()>, job: TorrentJob) {
        if running.len() >= CONCURRENCY {
            return;
        }
        let Some(working) = self.busy.take([job.id]) else {
            return;
        };
        let torrents = Arc::clone(self);
        let work = self.tasks.track_future(async move {
            working.run(torrents.drive(job, None, None)).await;
        });
        infinidysk_nntp::spawn_named_in(running, "torrent-job", work);
    }

    /// The same for the downloads of one account, of which only those of `due` need a look.
    fn start_together(
        self: &Arc<Self>,
        running: &mut JoinSet<()>,
        mut due: Vec<TorrentJob>,
        mut others: Vec<TorrentJob>,
    ) {
        if running.len() >= CONCURRENCY {
            return;
        }
        let Some(working) = self.busy.take(due.iter().chain(&others).map(|job| job.id)) else {
            return;
        };
        due.retain(|job| working.ids.contains(&job.id));
        others.retain(|job| working.ids.contains(&job.id));
        if due.is_empty() {
            return;
        }
        let torrents = Arc::clone(self);
        let work = self.tasks.track_future(async move {
            working.run(torrents.ask_together(due, others)).await;
        });
        infinidysk_nntp::spawn_named_in(running, "torrent-list", work);
    }

    fn listings(&self) -> MutexGuard<'_, HashMap<Uuid, Listing>> {
        self.listings.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn submissions(&self) -> MutexGuard<'_, HashMap<JobId, Told>> {
        self.submissions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn watched(&self) -> MutexGuard<'_, HashMap<JobId, Watched>> {
        self.watched.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Changes what a job shows. Only for a job that is worked on.
    fn show(&self, id: JobId, change: impl FnOnce(&mut Live)) {
        change(&mut self.watched().entry(id).or_default().live);
    }

    /// Does step after step until the job has to wait or ended. The caller marked it as
    /// worked on. `layout` is the torrent's own file list, when the caller has it. For a
    /// submission, `asked` is told as soon as it is clear whether the job was accepted. From
    /// then on the worker takes its turn with the job.
    async fn drive(&self, mut job: TorrentJob, layout: Option<Manifest>, asked: Option<&Asked>) {
        while job.state.is_active() && !job.paused && !self.is_paused() {
            // Boxed, so a task holds the state of a step only while it runs.
            let step = Box::pin(self.step(&mut job, layout.as_ref()));
            let step = AssertUnwindSafe(step);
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
            match self.db.torrent_job(job.id).await {
                Ok(Some(now)) => job = now,
                Ok(None) => return,
                Err(error) => {
                    self.stopped(&job, Stop::Db(error), asked).await;
                    return;
                }
            }
            if let Some(asked) = asked {
                if !can_be_refused(&job) {
                    asked.accept();
                }
                if !asked.is_waiting() {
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
        let stop = match stop {
            Stop::Backoff(reason) if job.attempts >= MAX_ATTEMPTS => {
                let id = job.remote_id.clone().map(RemoteId::from);
                // What left the service's own queue without a trace has to be added again.
                if id.is_some_and(|id| id.is_queued()) {
                    Stop::Lost(reason)
                } else {
                    Stop::End(reason)
                }
            }
            // Nothing was started, so whoever asks may as well take another release now.
            Stop::Held(reason) if job.intent.is_none() && asked.is_some_and(Asked::is_waiting) => {
                Stop::End(reason)
            }
            Stop::Held(reason) => Stop::Wait(self.timing.held, reason),
            Stop::Queued(reason) => {
                if let Some(asked) = asked {
                    asked.accept();
                }
                self.answered(job).await;
                Stop::Wait(self.timing.full, reason)
            }
            stop => stop,
        };
        if let Stop::Rest = stop {
            self.answered(job).await;
            let next = now_ms().saturating_add(ms(self.between_looks(job)));
            self.watched().entry(job.id).or_default().next = next;
            return;
        }
        if let Err(error) = self.store_stop(job, stop, asked).await {
            // Nothing was stored, so this keeps the job from being tried again at once.
            tracing::warn!(job = %job.id, reason = %error, "could not store the state of a torrent job");
            let next = now_ms().saturating_add(ms(self.timing.backoff));
            self.watched().entry(job.id).or_default().next = next;
        }
    }

    async fn store_stop(
        &self,
        job: &TorrentJob,
        stop: Stop,
        asked: Option<&Asked>,
    ) -> Result<(), infinidysk_db::Error> {
        let _writing = self.db.write_permit().await;
        let (stamp, now) = (job.stamp(), now_ms());
        match stop {
            Stop::Stale | Stop::Rest | Stop::Held(_) | Stop::Queued(_) => {}
            Stop::Wait(after, reason) => {
                let until = now.saturating_add(ms(after));
                self.db.wait_torrent(&stamp, until, &reason, now).await?;
            }
            Stop::Backoff(reason) => {
                if job.last_error.as_deref() != Some(&reason) {
                    tracing::warn!(job = %job.id, %reason, "torrent job interrupted; trying again later");
                }
                // What came of a change is usually clear soon.
                let first = if job.intent.is_some() {
                    self.timing.glance
                } else {
                    self.timing.backoff
                };
                let after = doubled(first, job.attempts, self.timing.backoff_most);
                let until = now.saturating_add(ms(after));
                self.db.delay_torrent(&stamp, until, &reason, now).await?;
            }
            Stop::End(ref reason) | Stop::Lost(ref reason) => {
                let answer = asked.and_then(Asked::take);
                tracing::warn!(job = %job.id, %reason, "torrent job failed");
                // A change without a clear answer stays recorded, and is looked for after this.
                let failed = if matches!(stop, Stop::Lost(_)) && answer.is_none() {
                    self.db.lose_torrent(&stamp, reason, now).await?
                } else {
                    let refused = answer.is_some();
                    self.db.fail_torrent(&stamp, reason, refused, now).await?
                };
                if failed && answer.is_none() {
                    self.counted().failed += 1;
                    self.report(
                        job,
                        Err("The torrent failed. Its details in Queue say why."),
                    );
                }
                self.watched().remove(&job.id);
                if let Some(answer) = answer {
                    // Nobody listens any more: the job is in the list with its reason.
                    let _ = answer.send(Err(reason.clone()));
                }
            }
            Stop::Db(error) => return Err(error),
        }
        Ok(())
    }

    /// Tells how a job that was accepted ended. Not once an admin took it off every list.
    fn report(&self, job: &TorrentJob, result: Result<usize, &'static str>) {
        if job.history_visible {
            let named = !submit::is_unnamed(job);
            self.queue.report(ImportReport {
                // A retry has a result of its own.
                id: JobId::new(),
                name: if named { &job.name } else { UNNAMED },
                category: &job.category,
                total_bytes: job.total_bytes,
                result,
            });
        }
    }

    /// The service answered about a job that waits for it, so what failed before is over.
    async fn answered(&self, job: &TorrentJob) {
        if job.last_error.is_none() && job.attempts == 0 {
            return;
        }
        let _writing = self.db.write_permit().await;
        let (stamp, done, total) = (job.stamp(), job.done_bytes, job.total_bytes);
        let noted = self.db.note_torrent_progress(&stamp, done, total, now_ms());
        if let Err(error) = noted.await {
            tracing::warn!(job = %job.id, reason = %error, "could not store the state of a torrent job");
        }
    }

    /// The time between two looks at a job that waits for the service: short at first, long
    /// once it is old.
    fn between_looks(&self, job: &TorrentJob) -> Duration {
        match (now_ms() - job.generation) / 1000 {
            ..20 => self.timing.glance,
            // TorBox asks for 10 seconds at least.
            20..600 => Duration::from_secs(15),
            600..21_600 => Duration::from_mins(1),
            _ => Duration::from_mins(5),
        }
    }

    /// Finishes what jobs that ended left open: outputs of a cancelled publication, and
    /// changes at a service whose outcome is unknown.
    async fn settle_ended(&self, jobs: Vec<TorrentJob>) {
        for job in jobs {
            let Some(_working) = self.busy.take([job.id]) else {
                continue;
            };
            // Nobody can retry a job that no list shows.
            let given_up = job.state == TorrentState::Cancelled
                || !(job.client_visible || job.history_visible);
            let undone = !(job.reserved && given_up) || {
                let _writing = self.db.write_permit().await;
                let _hold = self.queue.hold_publishing().await;
                self.undo(&job).await
            };
            let settled = job.intent.is_none() || self.settle(&job).await;
            if undone && settled {
                self.watched().remove(&job.id);
                continue;
            }
            let after = doubled(self.timing.backoff, job.attempts, self.timing.backoff_most);
            let now = now_ms();
            let until = now.saturating_add(ms(after));
            let writing = self.db.write_permit().await;
            // It keeps the reason it ended for.
            let delayed = self.db.delay_torrent(&job.stamp(), until, "", now).await;
            drop(writing);
            if let Err(error) = delayed {
                tracing::warn!(job = %job.id, reason = %error, "could not store the state of a torrent job");
                self.watched().entry(job.id).or_default().next = until;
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
            Some(why) => Err(self.suspended(job, why)),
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

    fn suspended(&self, job: &TorrentJob, why: Suspension) -> Stop {
        let reason = sentence(&why.to_string());
        match why {
            // Right after a start or a save. The accounts are about to ask.
            Suspension::Unchecked => Stop::Wait(self.glance(job), reason),
            _ => Stop::Held(reason),
        }
    }

    /// A short wait that grows with the time the step already takes, up to a minute.
    fn glance(&self, job: &TorrentJob) -> Duration {
        const MOST: Duration = Duration::from_mins(1);
        let since = match job.intent {
            Some((_, sent)) => sent,
            None => job.progress_at.unwrap_or(0).max(job.generation),
        };
        let age = Duration::from_millis((now_ms() - since).max(0).cast_unsigned());
        (age / 2).clamp(self.timing.glance, MOST)
    }

    /// What an error of the service means for a job. An error of an add or a selection goes
    /// through [`Self::refused_change`] first.
    fn on_error(&self, job: &TorrentJob, error: &infinidysk_debrid::Error) -> Stop {
        use infinidysk_debrid::Error as E;
        let reason = sentence(&error.to_string());
        match error {
            E::NotCached | E::Refused(_) => Stop::End(reason),
            E::Gone => Stop::Lost(reason),
            E::Unauthorized | E::Plan(_) => Stop::Held(reason),
            E::Suspended(why) => self.suspended(job, *why),
            E::Throttled { after } => Stop::Wait(*after, reason),
            E::Quota { until } => Stop::Wait(self.until(*until), reason),
            E::Busy => Stop::Wait(self.timing.full, reason),
            E::Changed | E::Unavailable(_) | E::Timeout | E::Malformed(_) | E::NoLink => {
                Stop::Backoff(reason)
            }
        }
    }

    /// How long until `at`, Unix seconds, or a usual time when nobody named one.
    fn until(&self, at: Option<i64>) -> Duration {
        let left = at.map_or(0, |at| at.saturating_mul(1000).saturating_sub(now_ms()));
        Duration::from_millis(left.max(0).cast_unsigned()).max(self.timing.full)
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
    crate::service::blocking(move || Some(Metainfo::parse(&torrent).ok()?.manifest())).await
}

/// Whether a new job can still end in a refusal of its torrent. Not once its files are known
/// to be wanted: the service lists those of some torrents only while it downloads them.
const fn can_be_refused(job: &TorrentJob) -> bool {
    match job.state {
        TorrentState::Submitted | TorrentState::Adding | TorrentState::Resolving => true,
        TorrentState::Downloading => job.manifest.is_none(),
        _ => false,
    }
}

/// Takes over the stamp a write of this step returned.
fn moved(job: &mut TorrentJob, to: TorrentStamp) {
    job.state = to.state;
    job.generation = to.generation;
}
