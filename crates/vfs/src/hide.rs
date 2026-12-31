//! `/completed-symlinks` entries apps deleted, hidden in memory. Nothing stored changes;
//! the history row decides when a download goes for good.
//!
//! A hide of a known job holds until that job's history row goes or a newer job takes
//! its folder over. A torrent job has no history row: its hides hold while its client is
//! offered it. One watcher task per tree lifts those hides when history or torrents change
//! and ends the hides that run out; it stops while nothing is hidden.
//!
//! The job is looked up before its hide exists, so its history row may go before the
//! watcher knows the job. The watcher therefore checks each newly hidden job once after it
//! subscribed to history changes: a row that went before that check is caught by it, one
//! that goes later by the change it sends.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::{Duration, Instant};

use infinidysk_core::JobId;
use infinidysk_db::{Change, Db, ListingChange};
use tokio::sync::Notify;
use tokio::sync::broadcast::Receiver;
use tokio::sync::broadcast::error::{RecvError, TryRecvError};

/// How long an entry of an unknown job stays hidden after it was last asked for.
const IDLE: Duration = Duration::from_secs(30);
/// The longest an entry of a known job stays hidden while its history row stays, e.g.
/// when its app keeps completed downloads in history.
const HELD: Duration = Duration::from_hours(6);
/// Entries hidden at most, about 2 MB of paths; past it the one that would show first
/// shows now.
const CAP: usize = 10_000;

#[derive(Clone, Copy, Debug)]
struct Hide {
    until: Instant,
    /// The job whose history row keeps it hidden; `None` hides it while it is asked for.
    job: Option<JobId>,
}

#[derive(Default)]
struct State {
    /// By content path.
    hidden: HashMap<String, Hide>,
    /// Jobs hidden since the watcher last checked them.
    unchecked: HashSet<JobId>,
    /// Whether a watcher runs; it clears this when it stops.
    watching: bool,
}

impl State {
    /// Removes the hides that are over at `now`; returns them.
    fn over(&mut self, now: Instant) -> Vec<String> {
        let mut shown = Vec::new();
        self.hidden.retain(|path, hide| {
            let keep = hide.until > now;
            if !keep {
                shown.push(path.clone());
            }
            keep
        });
        shown
    }
}

/// What [`Deleted::hide`] changed beyond hiding the entry.
#[must_use]
pub(crate) struct Hidden {
    /// Entries that show again to keep within [`CAP`].
    pub shown: Vec<String>,
    /// No watcher runs; the caller starts one with [`watch`].
    pub watch: bool,
}

// ponytail: in memory, so a restart shows a job's deleted links again until its history row goes. Store hides in the database if apps trip on that.
#[derive(Default)]
pub(crate) struct Deleted {
    state: Mutex<State>,
    /// Wakes the watcher: a new hide may end first, or the tree went.
    wake: Arc<Notify>,
}

impl Drop for Deleted {
    fn drop(&mut self) {
        self.wake.notify_one();
    }
}

impl Deleted {
    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Hides `path`, until `job`'s history row goes when the job is known.
    pub fn hide(&self, path: &str, job: Option<JobId>, now: Instant) -> Hidden {
        let mut state = self.state();
        let mut shown = Vec::new();
        if state.hidden.len() >= CAP && !state.hidden.contains_key(path) {
            shown = state.over(now);
            if state.hidden.len() >= CAP
                && let Some(first) = state
                    .hidden
                    .iter()
                    .min_by_key(|(_, hide)| hide.until)
                    .map(|(path, _)| path.clone())
            {
                state.hidden.remove(&first);
                shown.push(first);
            }
        }
        let until = now + if job.is_some() { HELD } else { IDLE };
        state.hidden.insert(path.to_owned(), Hide { until, job });
        state.unchecked.extend(job);
        let watch = !std::mem::replace(&mut state.watching, true);
        drop(state);
        // A running watcher checks the new job; a new one checks it first.
        if !watch {
            self.wake.notify_one();
        }
        Hidden { shown, watch }
    }

    /// Whether `path` is hidden; asking keeps an unknown job's entry hidden for another
    /// [`IDLE`].
    pub fn hides(&self, path: &str, now: Instant) -> bool {
        let mut state = self.state();
        match state.hidden.get_mut(path) {
            Some(hide) if hide.until > now => {
                if hide.job.is_none() {
                    hide.until = now + IDLE;
                }
                true
            }
            _ => false,
        }
    }

    /// Ends the hides that are over at `now`; returns them and when the next one ends.
    /// `None` once nothing is hidden: the watcher stops.
    fn expire(&self, now: Instant) -> (Vec<String>, Option<Instant>) {
        let mut state = self.state();
        let shown = state.over(now);
        let next = state.hidden.values().map(|hide| hide.until).min();
        if next.is_none() {
            state.watching = false;
            state.unchecked.clear();
        }
        drop(state);
        (shown, next)
    }

    /// The known jobs with hidden entries to check, with their download directory's
    /// path: all of them, or only those hidden since the last check.
    fn jobs(&self, all: bool) -> HashMap<JobId, String> {
        let mut state = self.state();
        let unchecked = std::mem::take(&mut state.unchecked);
        state
            .hidden
            .iter()
            .filter_map(|(path, hide)| {
                let job = hide.job?;
                (all || unchecked.contains(&job)).then(|| (job, job_dir(path).to_owned()))
            })
            .collect()
    }

    /// Shows every entry of `jobs` again; returns them.
    fn lift(&self, jobs: &HashSet<JobId>) -> Vec<String> {
        let mut shown = Vec::new();
        self.state().hidden.retain(|path, hide| {
            let keep = !hide.job.is_some_and(|job| jobs.contains(&job));
            if !keep {
                shown.push(path.clone());
            }
            keep
        });
        shown
    }
}

/// `/content/<category>/<job>` of a content path at or below a job folder.
pub(crate) fn job_dir(path: &str) -> &str {
    path.match_indices('/')
        .nth(3)
        .map_or(path, |(at, _)| &path[..at])
}

/// Announces that `paths` show again, so a listing read while they were hidden is not
/// kept.
fn announce(db: &Db, paths: Vec<String>) {
    for path in paths {
        db.listing_changed(|| ListingChange::Link(path));
    }
}

/// Hides the deleted `path` of `job`, looked up before, and announces it; starts the
/// watcher when none runs. The watcher checks `job` after this, so a history row that
/// went since the lookup still lifts the hide.
pub(crate) fn hide(deleted: &Arc<Deleted>, db: &Db, path: &str, job: Option<JobId>) {
    let hidden = deleted.hide(path, job, Instant::now());
    db.listing_changed(|| ListingChange::Link(path.to_owned()));
    announce(db, hidden.shown);
    if hidden.watch {
        watch(deleted, db.clone());
    }
}

/// Starts the watcher of `deleted`'s hides; once per [`Hidden::watch`].
fn watch(deleted: &Arc<Deleted>, db: Db) {
    // Subscribed before the task first checks the unchecked jobs.
    let changes = db.subscribe();
    let wake = Arc::clone(&deleted.wake);
    infinidysk_nntp::spawn_named(
        "hide-watcher",
        run(Arc::downgrade(deleted), db, changes, wake),
    );
}

async fn run(deleted: Weak<Deleted>, db: Db, changes: Receiver<Change>, wake: Arc<Notify>) {
    let mut changes = Some(changes);
    // Each round checks the newly hidden jobs, and every hidden job after history changed.
    let mut history = false;
    loop {
        let Some(jobs) = deleted.upgrade().map(|this| this.jobs(history)) else {
            return;
        };
        let mut gone = HashSet::new();
        for (job, dir) in jobs {
            match held(&db, job, &dir).await {
                Ok(true) => {}
                Ok(false) => {
                    gone.insert(job);
                }
                // The hide runs out after `HELD` at the latest.
                Err(e) => tracing::warn!(
                    %job,
                    reason = %e,
                    "could not check whether a download's deleted completed links may show again"
                ),
            }
        }
        if !gone.is_empty() {
            let Some(this) = deleted.upgrade() else {
                return;
            };
            announce(&db, this.lift(&gone));
        }
        let Some(next) = deleted.upgrade().and_then(|this| {
            let (shown, next) = this.expire(Instant::now());
            announce(&db, shown);
            next
        }) else {
            return;
        };
        history = tokio::select! {
            () = wake.notified() => false,
            () = tokio::time::sleep_until(next.into()) => false,
            change = recv(&mut changes) => match change {
                Ok(Change::History | Change::Torrents) | Err(RecvError::Lagged(_)) => true,
                Ok(_) => false,
                // Unreachable while `db` is held; the hides still run out.
                Err(RecvError::Closed) => {
                    changes = None;
                    false
                }
            },
        };
        if history {
            // One check covers a burst of changes.
            while let Some(rx) = changes.as_mut() {
                match rx.try_recv() {
                    Ok(_) | Err(TryRecvError::Lagged(_)) => {}
                    Err(TryRecvError::Empty | TryRecvError::Closed) => break,
                }
            }
        }
    }
}

/// The next change; never once the channel closed.
async fn recv(changes: &mut Option<Receiver<Change>>) -> Result<Change, RecvError> {
    match changes {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

/// Whether `job`'s history row is still there, or its client is still offered it as a
/// torrent, and its folder at `dir` is still its own.
async fn held(db: &Db, job: JobId, dir: &str) -> Result<bool, infinidysk_db::Error> {
    let kept = db.history_entry(job).await?.is_some() || db.torrent_offered(job).await?;
    Ok(kept && db.job_dir(job).await?.as_deref() == Some(dir))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_jobs_show_again_after_going_unasked() {
        let deleted = Deleted::default();
        let start = Instant::now();
        let at = |secs| start + Duration::from_secs(secs);
        let a = "/content/tv/job/a.mkv";
        assert!(deleted.hide(a, None, start).watch);
        assert!(!deleted.hides("/content/tv/job/b.mkv", at(1)));
        assert!(!deleted.hides("/content/tv/job", at(1)));

        // Each ask restarts the 30 s; the watcher ends it only once it is over.
        assert!(deleted.hides(a, at(29)));
        assert_eq!(deleted.expire(at(30)), (Vec::new(), Some(at(59))));
        assert!(deleted.hides(a, at(58)));
        assert!(!deleted.hides(a, at(88)));
        assert_eq!(deleted.expire(at(89)), (vec![a.to_owned()], None));
        assert!(deleted.hide(a, None, at(90)).watch, "the watcher stopped");
    }

    #[test]
    fn known_jobs_stay_hidden_until_their_history_goes() {
        let deleted = Deleted::default();
        let start = Instant::now();
        let at = |secs| start + Duration::from_secs(secs);
        let (job, other) = (JobId::new(), JobId::new());
        let a = "/content/tv/job/a.mkv";
        let sub = "/content/tv/job/sub";
        let b = "/content/tv/other/b.mkv";
        assert!(deleted.hide(a, Some(job), start).watch);
        assert!(!deleted.hide(sub, Some(job), at(1)).watch);
        assert!(!deleted.hide(b, Some(other), at(2)).watch);

        // A long import: unasked well past 30 s, still hidden.
        assert_eq!(deleted.expire(at(600)), (Vec::new(), Some(start + HELD)));
        assert!(deleted.hides(a, at(3600)));
        assert!(deleted.hides(sub, at(3600)));
        assert_eq!(
            deleted.jobs(false),
            HashMap::from([
                (job, "/content/tv/job".to_owned()),
                (other, "/content/tv/other".to_owned()),
            ])
        );
        assert_eq!(deleted.jobs(false), HashMap::new(), "checked once");
        assert_eq!(deleted.jobs(true).len(), 2);

        // Its history row goes: all of its entries show, others stay.
        let mut shown = deleted.lift(&HashSet::from([job]));
        shown.sort_unstable();
        assert_eq!(shown, [a, sub]);
        assert!(!deleted.hides(a, at(3601)));
        assert!(deleted.hides(b, at(3601)));

        // Asking does not extend it; it runs out after `HELD` at the latest.
        let end = at(2) + HELD;
        assert!(deleted.hides(b, at(1) + HELD));
        assert!(!deleted.hides(b, end));
        assert_eq!(deleted.expire(end), (vec![b.to_owned()], None));
    }

    #[test]
    fn hides_past_the_cap_show_the_first_to_end() {
        let deleted = Deleted::default();
        let start = Instant::now();
        let job = Some(JobId::new());
        let _ = deleted.hide("/content/tv/idle/a.mkv", None, start);
        let none: [&str; 0] = [];
        for n in 1..CAP {
            let hidden = deleted.hide(&format!("/content/tv/job/{n}.mkv"), job, start);
            assert_eq!(hidden.shown, none);
        }
        // Re-hiding a hidden entry adds none.
        assert_eq!(
            deleted.hide("/content/tv/job/1.mkv", job, start).shown,
            none
        );
        let full = deleted.hide("/content/tv/job/new.mkv", job, start);
        assert_eq!(full.shown, ["/content/tv/idle/a.mkv"]);
        assert_eq!(deleted.state().hidden.len(), CAP);
    }

    /// The history row goes between the job lookup and the hide: the watcher's first
    /// check lifts the hide although no history change comes after it.
    #[tokio::test]
    async fn history_gone_before_the_hide_lifts_it() {
        use infinidysk_core::{ItemId, ItemKind};
        use infinidysk_db::{HistoryEntry, Item, JobStatus};

        let file = std::env::temp_dir().join(format!("infinidysk-vfs-{}.sqlite", ItemId::new()));
        let db = Db::connect(&format!("sqlite:{}", file.display()))
            .await
            .unwrap();
        let content = db.item(ItemId::CONTENT).await.unwrap().unwrap();
        let tv = Item::child(&content, "tv", ItemKind::Directory).unwrap();
        let folder = Item::child(&tv, "job", ItemKind::Directory).unwrap();
        let entry = HistoryEntry {
            id: JobId::new(),
            created_at: 1,
            file_name: "job.nzb".into(),
            job_name: "job".into(),
            category: "tv".into(),
            status: JobStatus::Completed,
            total_bytes: 0,
            download_seconds: 0,
            fail_message: None,
            download_dir: Some(folder.id),
            nzb_blob: None,
            storage: None,
        };
        db.insert(std::slice::from_ref(&tv), &[]).await.unwrap();
        db.add_history(&entry, std::slice::from_ref(&folder), &[])
            .await
            .unwrap();
        let path = "/content/tv/job/a.mkv";

        // The order of `Vfs::delete_link`, with the row deleted in between.
        let job = db.job_at(job_dir(path)).await.unwrap().map(|(id, _)| id);
        assert_eq!(job, Some(entry.id));
        db.delete_history(&[entry.id]).await.unwrap();
        let mut listings = db.subscribe_listings();
        let deleted = Arc::new(Deleted::default());
        hide(&deleted, &db, path, job);
        assert!(deleted.hides(path, Instant::now()));

        let mut changes = Vec::new();
        while changes.len() < 2 {
            match tokio::time::timeout(Duration::from_secs(10), listings.recv()).await {
                Ok(Ok(ListingChange::Link(link))) => changes.push(link),
                Ok(Ok(_)) => {}
                other => panic!("no link change: {other:?}"),
            }
        }
        assert_eq!(changes, [path, path], "hidden, then shown again");
        assert!(!deleted.hides(path, Instant::now()));
    }

    /// A torrent job has no history row: its hide holds until its client removes it.
    #[tokio::test]
    async fn a_torrent_stays_hidden_until_its_client_removes_it() {
        use infinidysk_core::{InfoHash, ItemId, ItemKind};
        use infinidysk_db::Item;
        use infinidysk_db::torrents::{
            NewTorrentJob, Reserved, TorrentOrigin, TorrentOutput, TorrentStep, TorrentSubmission,
            TorrentWork,
        };

        let file = std::env::temp_dir().join(format!("infinidysk-vfs-{}.sqlite", ItemId::new()));
        let db = Db::connect(&format!("sqlite:{}", file.display()))
            .await
            .unwrap();
        let content = db.item(ItemId::CONTENT).await.unwrap().unwrap();
        let tv = Item::child(&content, "tv", ItemKind::Directory).unwrap();
        let folder = Item::child(&tv, "job", ItemKind::Directory).unwrap();
        db.insert(std::slice::from_ref(&tv), &[]).await.unwrap();
        let client = uuid::Uuid::now_v7();
        let submitted = db
            .submit_torrent(&NewTorrentJob {
                id: JobId::new(),
                created_at: 1,
                origin: TorrentOrigin::Client,
                client: Some(client),
                arr_instance: None,
                info_hash: InfoHash([1; 20]),
                account: uuid::Uuid::nil(),
                downloads: false,
                category: "tv",
                name: "job",
                selection: None,
                total_bytes: 0,
                source: b"",
                change: None,
            })
            .await
            .unwrap();
        let TorrentSubmission::Created(torrent) = submitted else {
            panic!("{submitted:?}")
        };
        let step = TorrentStep {
            manifest: Some(b"layout"),
            ..TorrentStep::to(TorrentWork::Verifying)
        };
        let stamp = db
            .advance_torrent(&torrent.stamp(), &step, 2)
            .await
            .unwrap();
        let Reserved::Done(stamp) = db
            .reserve_torrent_folder(&stamp.unwrap(), &folder, b"", 3)
            .await
            .unwrap()
        else {
            panic!("reserved")
        };
        let output = TorrentOutput {
            items: std::slice::from_ref(&folder),
            files: &[],
            handoffs: &[],
            storage: "/mnt/tv/job",
        };
        assert!(db.publish_torrent(&stamp, &output, 4).await.unwrap());

        let path = "/content/tv/job/a.mkv";
        let deleted = Arc::new(Deleted::default());
        hide(&deleted, &db, path, Some(torrent.id));
        assert!(held(&db, torrent.id, "/content/tv/job").await.unwrap());
        assert!(db.finish_torrent(&stamp, 5).await.unwrap());
        assert!(deleted.hides(path, Instant::now()));
        let mut listings = db.subscribe_listings();
        db.detach_torrents(client, &[torrent.id], 6).await.unwrap();
        loop {
            match tokio::time::timeout(Duration::from_secs(10), listings.recv()).await {
                Ok(Ok(ListingChange::Link(link))) if link == path => break,
                Ok(Ok(_)) => {}
                other => panic!("the hide was not lifted: {other:?}"),
            }
        }
        assert!(!deleted.hides(path, Instant::now()));
    }

    #[test]
    fn job_dirs_are_three_levels_deep() {
        assert_eq!(job_dir("/content/tv/job"), "/content/tv/job");
        assert_eq!(job_dir("/content/tv/job/sub/a.mkv"), "/content/tv/job");
    }
}
