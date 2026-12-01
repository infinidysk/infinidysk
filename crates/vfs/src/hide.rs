//! `/completed-symlinks` entries apps deleted, hidden in memory. Nothing stored changes;
//! the history row decides when a download goes for good.
//!
//! A hide of a known job holds until that job's history row goes or a newer job takes
//! its folder over. One watcher task per tree lifts those hides when history changes and
//! ends the hides that run out; it stops while nothing is hidden.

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
        let watch = !std::mem::replace(&mut state.watching, true);
        drop(state);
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
        }
        drop(state);
        (shown, next)
    }

    /// The known jobs with hidden entries, with their download directory's path.
    fn jobs(&self) -> HashMap<JobId, String> {
        self.state()
            .hidden
            .iter()
            .filter_map(|(path, hide)| Some((hide.job?, job_dir(path).to_owned())))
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
pub(crate) fn announce(db: &Db, paths: Vec<String>) {
    for path in paths {
        db.listing_changed(|| ListingChange::Link(path));
    }
}

/// Starts the watcher of `deleted`'s hides; once per [`Hidden::watch`].
pub(crate) fn watch(deleted: &Arc<Deleted>, db: Db) {
    let changes = db.subscribe();
    let wake = Arc::clone(&deleted.wake);
    tokio::spawn(run(Arc::downgrade(deleted), db, changes, wake));
}

async fn run(deleted: Weak<Deleted>, db: Db, changes: Receiver<Change>, wake: Arc<Notify>) {
    let mut changes = Some(changes);
    loop {
        let Some(next) = deleted.upgrade().and_then(|this| {
            let (shown, next) = this.expire(Instant::now());
            announce(&db, shown);
            next
        }) else {
            return;
        };
        let history = tokio::select! {
            () = wake.notified() => false,
            () = tokio::time::sleep_until(next.into()) => false,
            change = recv(&mut changes) => match change {
                Ok(Change::History) | Err(RecvError::Lagged(_)) => true,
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
            let Some(jobs) = deleted.upgrade().map(|this| this.jobs()) else {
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

/// Whether `job`'s history row is still there and its folder at `dir` is still its own.
async fn held(db: &Db, job: JobId, dir: &str) -> Result<bool, infinidysk_db::Error> {
    Ok(db.history_entry(job).await?.is_some() && db.job_dir(job).await?.as_deref() == Some(dir))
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
            deleted.jobs(),
            HashMap::from([
                (job, "/content/tv/job".to_owned()),
                (other, "/content/tv/other".to_owned()),
            ])
        );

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

    #[test]
    fn job_dirs_are_three_levels_deep() {
        assert_eq!(job_dir("/content/tv/job"), "/content/tv/job");
        assert_eq!(job_dir("/content/tv/job/sub/a.mkv"), "/content/tv/job");
    }
}
