//! Which files were played through FUSE or `WebDAV`, for remove unread downloads.
//!
//! The metrics sampler hands every read it sees to [`Unread`]. A read counts when one open
//! of a file served 10 MB or 1% of the file, whichever is smaller. One writer saves the
//! read time to the file's row in the main database, at most once a day per file.
//!
//! The observation floor is the time from which recorded reads are complete. Before it, a
//! file without a read time may still have been played, so remove unread downloads waits
//! until its whole window lies after the floor. The floor starts when recording starts
//! (first start, or after a restore) and moves forward whenever a read may have been
//! missed: too many unsaved reads, or more finished reads than the session list keeps.
//! A start after a shutdown that did not save every read (a crash, a final save that
//! failed or timed out, or a connection still open when the server stopped) starts the
//! floor over too: [`RECORDING_KEY`] is set just before FUSE or `WebDAV` starts serving reads and
//! cleared only after the last one is saved.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use infinidysk_core::ItemId;
use infinidysk_db::{Db, now_ms};
use infinidysk_vfs::{Session, Sessions};
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

/// Config key of the saved observation floor, Unix milliseconds.
pub(crate) const FLOOR_KEY: &str = "maintenance.unread_observed_since_ms";
/// Config key set while a recorder runs; a start that finds it starts the floor over.
const RECORDING_KEY: &str = "maintenance.unread_recording";
/// Logged when a shutdown may leave reads unsaved.
const UNSAVED: &str = "pending read times may not have been saved; remove unread downloads \
                       starts recording over at the next start";
/// A read of this many bytes counts, or of 1% of a smaller file.
const MIN_READ_BYTES: u64 = 10_000_000;
/// Unsaved reads kept; a read past this raises the floor instead.
const MAX_PENDING: usize = 4_096;
/// Saved read times kept to skip writes within a day.
const MAX_RECENT: usize = 4_096;
pub(crate) const DAY_MS: i64 = 86_400_000;
/// How long the writer waits after a failed write.
const RETRY: Duration = Duration::from_secs(30);

/// Whether one open that served `served` bytes of a `size`-byte file was a read.
fn qualifies(size: u64, served: u64) -> bool {
    size != 0 && served >= MIN_READ_BYTES.min(size.div_ceil(100))
}

/// Whether remove unread downloads may trust the recorded reads for a window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Ready {
    Yes,
    /// Reads are complete only from `since_ms`, after the window started.
    WarmingUp {
        since_ms: i64,
    },
    /// Read times could not be saved.
    Unsaved,
}

/// What the last check before removing a download found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Activity {
    Clear,
    /// A member is open, finished but not yet sampled, or has an unsaved read.
    Busy,
    NotReady(Ready),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Job {
    Floor(i64),
    Item(ItemId, i64),
}

#[derive(Default)]
struct State {
    /// Unsaved reads: the newest read time per file. The file being saved stays here.
    pending: HashMap<ItemId, i64>,
    /// Read times the database holds, as it returned them.
    recent: HashMap<ItemId, i64>,
    /// `recent` keys, oldest first.
    order: VecDeque<ItemId>,
    /// Unix milliseconds; see the module docs.
    floor: i64,
    /// `floor` is not saved yet.
    floor_dirty: bool,
    /// The last write failed; nothing is removed until writes succeed again.
    failing: bool,
    /// The file whose write failed, written again before any other.
    retry: Option<ItemId>,
}

impl State {
    /// Records a read of `id` at `at`; returns whether the writer has work.
    fn note(&mut self, id: ItemId, at: i64) -> bool {
        if self
            .recent
            .get(&id)
            .is_some_and(|&stored| at < stored.saturating_add(DAY_MS))
        {
            return false;
        }
        if let Some(pending) = self.pending.get_mut(&id) {
            *pending = (*pending).max(at);
        } else if self.pending.len() < MAX_PENDING {
            self.pending.insert(id, at);
        } else {
            // Never drop an unsaved read silently: the floor moves past it instead.
            self.raise_floor(at);
        }
        true
    }

    fn raise_floor(&mut self, at: i64) {
        if at > self.floor {
            self.floor = at;
            self.floor_dirty = true;
        }
    }

    /// Records finished reads `(file, size, served, closed at)`; `full` is whether the
    /// session list was full, so older ones may be lost. Returns whether the writer has
    /// work.
    fn ended(
        &mut self,
        reads: impl IntoIterator<Item = (ItemId, u64, u64, i64)>,
        full: bool,
        at: i64,
    ) -> bool {
        let mut work = false;
        if full {
            self.raise_floor(at);
            work |= self.floor_dirty;
        }
        for (id, size, served, closed) in reads {
            if qualifies(size, served) {
                work |= self.note(id, closed);
            }
        }
        work
    }

    /// The next write: a dirty floor first, then the file that failed, then any.
    fn next(&self) -> Option<Job> {
        if self.floor_dirty {
            return Some(Job::Floor(self.floor));
        }
        let id = self
            .retry
            .filter(|id| self.pending.contains_key(id))
            .or_else(|| self.pending.keys().next().copied())?;
        Some(Job::Item(id, self.pending[&id]))
    }

    /// The database holds `stamp` for `id` now, or `None` when the file is gone.
    fn saved(&mut self, id: ItemId, stamp: Option<i64>) {
        if self.retry == Some(id) {
            self.retry = None;
        }
        let Some(stamp) = stamp else {
            self.pending.remove(&id);
            if self.recent.remove(&id).is_some() {
                self.order.retain(|k| *k != id);
            }
            return;
        };
        if self.recent.insert(id, stamp).is_none() {
            if self.order.len() >= MAX_RECENT
                && let Some(oldest) = self.order.pop_front()
            {
                self.recent.remove(&oldest);
            }
            self.order.push_back(id);
        }
        // A read noted while this one was written stays due unless the stamp covers it.
        if self
            .pending
            .get(&id)
            .is_some_and(|&latest| latest < stamp.saturating_add(DAY_MS))
        {
            self.pending.remove(&id);
        }
    }

    fn floor_saved(&mut self, sent: i64) {
        // A floor raised during the write stays dirty.
        if self.floor == sent {
            self.floor_dirty = false;
        }
    }

    /// Returns whether this starts a failure.
    fn failed(&mut self, job: Job) -> bool {
        if let Job::Item(id, _) = job {
            self.retry = Some(id);
        }
        !std::mem::replace(&mut self.failing, true)
    }

    /// Ends a failure once the floor and the failed file are saved; returns whether it did.
    fn recovered(&mut self) -> bool {
        let done = self.failing && self.retry.is_none() && !self.floor_dirty;
        if done {
            self.failing = false;
        }
        done
    }

    fn ready(&self, cutoff: i64) -> Ready {
        if self.failing {
            Ready::Unsaved
        } else if self.floor > cutoff {
            Ready::WarmingUp {
                since_ms: self.floor,
            }
        } else if self.floor_dirty {
            Ready::Unsaved
        } else {
            Ready::Yes
        }
    }
}

/// Recorded reads not yet saved, and the observation floor.
pub(crate) struct Unread {
    state: Mutex<State>,
    wake: Notify,
    /// Why [`Unread::record`] starts the floor over; `None` keeps the stored floor.
    restart: Option<Restart>,
}

/// Why recording starts over: a restore, or a previous run that left reads unsaved.
#[derive(Clone, Copy)]
struct Restart {
    reset: bool,
    unfinished: bool,
}

impl Unread {
    /// Loads the floor from the active main database. A missing or invalid floor,
    /// `reset_floor` after a restore, or a previous run that did not save every read
    /// starts recording over when [`Self::record`] marks it running. Saves nothing, so a
    /// start that stops before serving keeps the stored floor.
    pub(crate) async fn load(
        db: &Db,
        reset_floor: bool,
    ) -> Result<Arc<Self>, infinidysk_db::Error> {
        let config = db.config().await?;
        let unfinished = config.iter().any(|(k, _)| k == RECORDING_KEY);
        let stored = config
            .into_iter()
            .find(|(k, _)| k == FLOOR_KEY)
            .and_then(|(_, v)| v.parse::<i64>().ok())
            .filter(|floor| *floor > 0 && !reset_floor && !unfinished);
        Ok(Arc::new(Self {
            state: Mutex::new(State {
                floor: stored.unwrap_or_else(now_ms),
                ..State::default()
            }),
            wake: Notify::new(),
            restart: stored.is_none().then_some(Restart {
                reset: reset_floor,
                unfinished,
            }),
        }))
    }

    /// Marks recording as running, and starts the floor now when [`Self::load`] found it
    /// must start over. Call it just before the first delivery path can serve a read.
    ///
    /// Fails when the marker cannot be saved: a read recorded without it could be lost
    /// in a crash while the next start still trusted the old floor.
    pub(crate) async fn record(&self, db: &Db) -> Result<(), infinidysk_db::Error> {
        let Some(Restart { reset, unfinished }) = self.restart else {
            return db.write_config_durable(&[(RECORDING_KEY, "1")], &[]).await;
        };
        let now = now_ms();
        db.write_config_durable(&[(FLOOR_KEY, &now.to_string()), (RECORDING_KEY, "1")], &[])
            .await?;
        let mut state = self.lock();
        state.floor = state.floor.max(now);
        drop(state);
        info!(
            reset,
            unfinished, "recording reads for remove unread downloads from now on"
        );
        Ok(())
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn wake_if(&self, work: bool) {
        if work {
            self.wake.notify_one();
        }
    }

    /// An open read of `id` (`size` bytes) served `served` bytes by `at`, `previous` at
    /// the sample before.
    pub(crate) fn note_open(&self, id: ItemId, size: u64, previous: u64, served: u64, at: i64) {
        if served > previous && qualifies(size, served) {
            let work = self.lock().note(id, at);
            self.wake_if(work);
        }
    }

    /// Takes the finished reads from `sessions` and records the ones that count at their
    /// close time, or `at` without one; a full list raises the floor to the drain time.
    /// The only caller of [`Sessions::take_ended`].
    pub(crate) fn take_ended(&self, sessions: &Sessions, at: i64) -> Vec<Arc<Session>> {
        let mut state = self.lock();
        let ended = sessions.take_ended();
        // A read lost to a full list closed before the drain, which can be after `at`.
        let drained = now_ms().max(at);
        let work = state.ended(
            ended.iter().map(|s| {
                let closed = s.closed_at().map_or(at, crate::metrics::unix_ms);
                (s.item, s.size, s.served(), closed)
            }),
            ended.len() >= Sessions::ENDED_CAPACITY,
            drained,
        );
        drop(state);
        self.wake_if(work);
        ended
    }

    pub(crate) fn ready(&self, cutoff: i64) -> Ready {
        self.lock().ready(cutoff)
    }

    /// The last check before removing a download with `ids`: reads are trusted for
    /// `cutoff`, none of `ids` has an unsaved read, and none is open or finished but not
    /// yet sampled. Holds the recorder across the session check, so a read the sampler
    /// takes is either seen there or already recorded.
    pub(crate) fn activity(
        &self,
        sessions: &Sessions,
        ids: &HashSet<ItemId>,
        cutoff: i64,
    ) -> Activity {
        let state = self.lock();
        match state.ready(cutoff) {
            Ready::Yes => {}
            other => return Activity::NotReady(other),
        }
        if ids.iter().any(|id| state.pending.contains_key(id)) || sessions.has_unread_activity(ids)
        {
            return Activity::Busy;
        }
        drop(state);
        Activity::Clear
    }

    /// Runs one write with a write permit and records its outcome.
    async fn save(&self, db: &Db, job: Job) -> Result<(), infinidysk_db::Error> {
        let result = {
            let _permit = db.write_permit().await;
            match job {
                Job::Floor(floor) => db
                    .write_config(&[(FLOOR_KEY, &floor.to_string())], &[])
                    .await
                    .map(|()| None),
                Job::Item(id, at) => db.note_external_read(id, at).await.map(Some),
            }
        };
        let mut state = self.lock();
        match result {
            Ok(stamp) => {
                match (job, stamp) {
                    (Job::Floor(floor), _) => state.floor_saved(floor),
                    (Job::Item(id, _), stamp) => state.saved(id, stamp.flatten()),
                }
                if state.recovered() {
                    drop(state);
                    info!("read times are saved again; remove unread downloads can run");
                }
                Ok(())
            }
            Err(error) => {
                if state.failed(job) {
                    drop(state);
                    warn!(
                        reason = %error,
                        "could not save read times; remove unread downloads waits until they \
                         are saved"
                    );
                }
                Err(error)
            }
        }
    }
}

/// The one task that saves read times; [`finish`](Self::finish) saves what is left.
pub(crate) struct UnreadSaver {
    stop: CancellationToken,
    /// Set before `stop` when nothing can serve a read anymore.
    drained: Arc<AtomicBool>,
    task: JoinHandle<()>,
}

impl UnreadSaver {
    /// Starts the writer. Its own stop token, not the process one, ends it, so it can
    /// save the last reads after everything that reads files has stopped.
    pub(crate) fn start(db: Db, unread: Arc<Unread>, sessions: Arc<Sessions>) -> Self {
        let stop = CancellationToken::new();
        let drained = Arc::new(AtomicBool::new(false));
        let task = tokio::spawn({
            let (stop, drained) = (stop.clone(), Arc::clone(&drained));
            async move { write(&db, &unread, &sessions, &stop, &drained).await }
        });
        Self {
            stop,
            drained,
            task,
        }
    }

    /// Stops the writer after it saved what is left, waiting at most `within`. Only
    /// `drained`, when every connection that served reads has ended, lets the next start
    /// keep the floor: one left open may still serve a read no one records.
    pub(crate) async fn finish(mut self, within: Duration, drained: bool) {
        self.drained.store(drained, Ordering::Release);
        self.stop.cancel();
        match tokio::time::timeout(within, &mut self.task).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                let reason = if error.is_panic() {
                    "writer panicked"
                } else {
                    "writer was cancelled"
                };
                warn!(reason, "{UNSAVED}");
            }
            Err(_) => {
                self.task.abort();
                let _ = (&mut self.task).await;
                warn!(reason = "flush timed out", "{UNSAVED}");
            }
        }
    }
}

impl Drop for UnreadSaver {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn write(
    db: &Db,
    unread: &Unread,
    sessions: &Sessions,
    stop: &CancellationToken,
    drained: &AtomicBool,
) {
    loop {
        let job = unread.lock().next();
        let Some(job) = job else {
            tokio::select! {
                () = unread.wake.notified() => continue,
                () = stop.cancelled() => break,
            }
        };
        if unread.save(db, job).await.is_err() {
            tokio::select! {
                () = tokio::time::sleep(RETRY) => {}
                () = stop.cancelled() => break,
            }
        }
    }
    // Everything that reads files has stopped: take the last finished reads and save all.
    drop(unread.take_ended(sessions, now_ms()));
    loop {
        let job = unread.lock().next();
        let Some(job) = job else { break };
        if let Err(error) = unread.save(db, job).await {
            warn!(reason = %error, "{UNSAVED}");
            return;
        }
    }
    if !drained.load(Ordering::Acquire) {
        warn!(
            reason = "open responses did not finish in time",
            "{UNSAVED}"
        );
        return;
    }
    // Every read is saved and none can follow: the next start may keep the floor.
    let _permit = db.write_permit().await;
    if let Err(error) = db.write_config(&[], &[RECORDING_KEY]).await {
        warn!(reason = %error, "{UNSAVED}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MB: u64 = 1_000_000;
    const T: i64 = 1_800_000_000_000;

    fn state(floor: i64) -> State {
        State {
            floor,
            ..State::default()
        }
    }

    /// A start's recorder: loaded, then marked running as serving begins.
    async fn started(db: &Db, reset: bool) -> Result<Arc<Unread>, infinidysk_db::Error> {
        let unread = Unread::load(db, reset).await?;
        unread.record(db).await?;
        Ok(unread)
    }

    #[test]
    fn unread_qualifies_one_handle_and_bounds_persists() {
        // 1% of a small file, 10 MB of a large one, inclusive; nothing of an empty one.
        assert!(qualifies(20 * MB, 200_000));
        assert!(!qualifies(20 * MB, 199_999));
        assert!(qualifies(2_000 * MB, 10 * MB));
        assert!(!qualifies(2_000 * MB, 10 * MB - 1));
        assert!(!qualifies(0, 0));
        assert!(!qualifies(2_000 * MB, 0));

        let mut rec = state(T - 60 * DAY_MS);
        let file = ItemId::new();
        // Two short opens never add up.
        let short = [(file, 2_000 * MB, 5 * MB, T), (file, 2_000 * MB, 5 * MB, T)];
        assert!(!rec.ended(short, false, T));
        assert!(rec.pending.is_empty());

        // An idle open does not count again; an advancing one does.
        let unread = Unread {
            state: Mutex::new(state(T - 60 * DAY_MS)),
            wake: Notify::new(),
            restart: None,
        };
        unread.note_open(file, 2_000 * MB, 10 * MB, 10 * MB, T);
        assert!(unread.lock().pending.is_empty(), "idle");
        unread.note_open(file, 2_000 * MB, 9 * MB, 10 * MB, T);
        assert_eq!(unread.lock().pending.get(&file), Some(&T), "advancing");

        // One write in flight stays pending; fill the rest, then one more raises the floor.
        let floor = rec.floor;
        assert!(rec.note(file, T));
        assert_eq!(rec.next(), Some(Job::Item(file, T)));
        for _ in 1..MAX_PENDING {
            rec.note(ItemId::new(), T);
        }
        assert_eq!(rec.pending.len(), MAX_PENDING);
        assert!(rec.note(ItemId::new(), T + 5));
        assert_eq!(rec.pending.len(), MAX_PENDING, "no growth");
        assert!(rec.pending.contains_key(&file), "no unsaved read evicted");
        assert!(rec.floor > floor && rec.floor == T + 5 && rec.floor_dirty);
        assert_eq!(rec.ready(T), Ready::WarmingUp { since_ms: T + 5 });
        // The floor goes first; a newer floor raised during its write stays dirty.
        assert_eq!(rec.next(), Some(Job::Floor(T + 5)));
        rec.raise_floor(T + 6);
        rec.floor_saved(T + 5);
        assert!(rec.floor_dirty);
        rec.floor_saved(T + 6);
        assert!(!rec.floor_dirty);

        // A read noted during the write is merged; the stamp covers it within a day.
        assert!(rec.note(file, T + 10));
        assert_eq!(rec.pending[&file], T + 10);
        rec.saved(file, Some(T));
        assert!(!rec.pending.contains_key(&file), "covered by the stamp");
        // At a day exactly the file is due again; under it, the cache skips the write.
        assert!(!rec.note(file, T + DAY_MS - 1));
        assert!(rec.note(file, T + DAY_MS));
        // A read more than a day after the stamp it got stays due.
        rec.pending.insert(file, T + 2 * DAY_MS);
        rec.saved(file, Some(T + DAY_MS));
        assert_eq!(rec.pending.get(&file), Some(&(T + 2 * DAY_MS)));

        // A failure retries the same file, and recovery waits for it.
        let mut failing = state(0);
        let other = ItemId::new();
        failing.note(other, T);
        failing.note(file, T);
        assert!(failing.failed(Job::Item(file, T)));
        assert!(!failing.failed(Job::Item(file, T)), "logs once");
        assert_eq!(failing.ready(0), Ready::Unsaved);
        assert_eq!(failing.next(), Some(Job::Item(file, T)));
        failing.saved(other, Some(T));
        assert!(!failing.recovered(), "the failed file is not saved yet");
        failing.saved(file, None);
        assert!(failing.recovered());
        assert!(
            !failing.pending.contains_key(&file),
            "a vanished file is dropped"
        );

        // The saved-time cache drops its oldest clean key; an update keeps one key.
        let mut cache = state(0);
        let first = ItemId::new();
        cache.saved(first, Some(T));
        cache.saved(first, Some(T + DAY_MS));
        assert_eq!(cache.order.len(), 1);
        for _ in 1..MAX_RECENT {
            cache.saved(ItemId::new(), Some(T));
        }
        assert!(cache.recent.contains_key(&first));
        cache.saved(ItemId::new(), Some(T));
        assert!(!cache.recent.contains_key(&first), "oldest went");
        assert_eq!(
            (cache.recent.len(), cache.order.len()),
            (MAX_RECENT, MAX_RECENT)
        );

        // Samples two minutes apart with room in the session list do not move the floor;
        // closes count at their close time. A full list moves it to the drain.
        let mut sampled = state(T - 60 * DAY_MS);
        let (a, b) = (ItemId::new(), ItemId::new());
        let sample = T + 2 * 60_000;
        assert!(sampled.ended([(a, 20 * MB, 20 * MB, T)], false, T));
        assert!(sampled.ended([(b, 20 * MB, 20 * MB, T + 1)], false, sample));
        assert_eq!(sampled.floor, T - 60 * DAY_MS);
        assert_eq!((sampled.pending[&a], sampled.pending[&b]), (T, T + 1));
        assert!(sampled.ended([], true, sample));
        assert_eq!(sampled.floor, sample);
    }

    #[test]
    fn a_new_floor_warms_up_instead_of_removing() {
        let now = T;
        let s = state(now);
        let cutoff = now - 30 * DAY_MS;
        assert_eq!(s.ready(cutoff), Ready::WarmingUp { since_ms: now });
        let old = state(cutoff - 1);
        assert_eq!(old.ready(cutoff), Ready::Yes);
        let dirty = State {
            floor_dirty: true,
            ..state(cutoff)
        };
        assert_eq!(dirty.ready(cutoff), Ready::Unsaved);
    }

    #[tokio::test]
    async fn unread_finish_saves_pending_before_db_close() {
        use infinidysk_core::ItemKind;
        use infinidysk_db::Item;

        let path = std::env::temp_dir().join(format!("infinidysk-unread-{}.sqlite", ItemId::new()));
        let db = Db::connect(&format!("sqlite:{}", path.display()))
            .await
            .expect("connect");
        let content = db
            .item_by_path("/content")
            .await
            .expect("query")
            .expect("seeded");
        let mut file = Item::child(&content, "f.mkv", ItemKind::NzbFile).expect("valid");
        file.size = Some(20 * MB);
        db.insert(std::slice::from_ref(&file), &[])
            .await
            .expect("insert");

        let floor = 1_000;
        // The saved floor, with or without the marker of a run that did not save every read.
        let keep_floor = async |unfinished: bool| {
            let floor = floor.to_string();
            let written = if unfinished {
                db.write_config(&[(FLOOR_KEY, &floor), (RECORDING_KEY, "1")], &[])
                    .await
            } else {
                db.write_config(&[(FLOOR_KEY, &floor)], &[RECORDING_KEY])
                    .await
            };
            written.expect("write");
        };
        keep_floor(false).await;
        let unread = started(&db, false).await.expect("load");
        assert_eq!(unread.lock().floor, floor, "a clean start keeps the floor");
        assert!(!unread.lock().floor_dirty);
        keep_floor(false).await;
        let reset = started(&db, true).await.expect("load");
        assert!(reset.lock().floor > floor, "a restore starts over");
        keep_floor(true).await;
        let unfinished = started(&db, false).await.expect("load");
        assert!(
            unfinished.lock().floor > floor,
            "a start after a run that did not save every read starts over"
        );
        keep_floor(true).await;

        let sessions = Arc::new(Sessions::default());
        let saver = UnreadSaver::start(db.clone(), Arc::clone(&unread), sessions);
        // Held back so the read is still unsaved when `finish` starts.
        let paused = db.pause_writes().await;
        unread.note_open(file.id, 20 * MB, 0, 20 * MB, T);
        let finish = tokio::spawn(saver.finish(Duration::from_secs(10), true));
        drop(paused);
        finish.await.expect("finish");
        assert_eq!(
            db.note_external_read(file.id, T + 1).await.expect("query"),
            Some(T),
            "the read was saved before the database closed"
        );
        let next = started(&db, false).await.expect("load");
        assert_eq!(
            next.lock().floor,
            floor,
            "a start after a clean finish keeps the floor"
        );

        // A connection still open at shutdown may have served an unrecorded read.
        let saver =
            UnreadSaver::start(db.clone(), Arc::clone(&next), Arc::new(Sessions::default()));
        saver.finish(Duration::from_secs(10), false).await;
        let undrained = started(&db, false).await.expect("load");
        assert!(
            undrained.lock().floor > floor,
            "a shutdown with an open connection starts over"
        );
        keep_floor(true).await;
        let saver = UnreadSaver::start(db.clone(), undrained, Arc::new(Sessions::default()));
        saver.finish(Duration::from_secs(10), true).await;
        let next = started(&db, false).await.expect("load");
        assert_eq!(next.lock().floor, floor, "a drained shutdown keeps it");

        // The config reads, but the marker cannot be saved: the start stops before any
        // read is recorded, so a later start may keep the floor.
        drop(next);
        db.write_config(&[], &[RECORDING_KEY]).await.expect("write");
        let raw = sqlx::SqlitePool::connect(&format!("sqlite:{}", path.display()))
            .await
            .expect("open");
        assert_eq!(RECORDING_KEY, "maintenance.unread_recording");
        sqlx::raw_sql(
            "CREATE TRIGGER no_marker BEFORE INSERT ON config \
             WHEN NEW.key = 'maintenance.unread_recording' \
             BEGIN SELECT RAISE(ABORT, 'refused'); END;",
        )
        .execute(&raw)
        .await
        .expect("trigger");
        assert!(
            started(&db, false).await.is_err(),
            "a failed marker write stops the start"
        );
        sqlx::raw_sql("DROP TRIGGER no_marker")
            .execute(&raw)
            .await
            .expect("drop trigger");
        raw.close().await;
        let restarted = started(&db, false).await.expect("load");
        assert_eq!(
            restarted.lock().floor,
            floor,
            "nothing was recorded without the marker"
        );
        db.close().await;
        assert!(
            started(&db, false).await.is_err(),
            "no recording starts without the marker saved"
        );
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
    }
}
