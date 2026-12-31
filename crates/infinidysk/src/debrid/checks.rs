//! The routine look at the files that debrid accounts serve.
//!
//! Once a day the account's list is read, page by page. What it names has no news. What it
//! leaves out gets a lookup of its own, because a gap in a list proves nothing. `TorBox`
//! lists every file with its size, so its list answers for them. Real-Debrid lists no files
//! and keeps calling an item `downloaded` whose files are dead, so there each file's own
//! link is checked as well, spread over [`LINK_EVERY`].
//!
//! Only the service's own words about an item or a file count, see
//! [`infinidysk_db::torrents::Access`]. No check asks for a delivery link or reads bytes: the
//! service could count that as use, and nothing here may keep content alive.
//!
//! **The budget.** Two to ten seconds between two requests to one account on average, so at
//! most 30 a minute of the 250 that Real-Debrid allows, and 6 of the 100 for one path at
//! `TorBox`. A live Real-Debrid file costs two requests. So 5,000 files need 10,000 in seven
//! days, or 1,430 a day: one file every two minutes, a sixth of what ten seconds allow. The
//! gap shrinks only from 20,000 files on, so that a cycle still fits into its seven days. The
//! rest is for lookups of files in doubt, where one dead link in a pack costs a request for
//! each of its files. While something plays or imports there is one piece of work a minute,
//! or one for each file of the cycle when that is more. What was missed while infinidysk was
//! off is not made up for: the next list is one list, and the links keep their pace.
//!
//! Everything a restart needs is in the database: the place in the list, and per file when
//! it was looked up and when it is due.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use infinidysk_core::ItemId;
use infinidysk_db::Db;
use infinidysk_db::torrents::{
    Access, AccessCheck, Attention, CheckResult, DebridAccount, HOSTED_RETRY_MS, HandoffState,
    HostedState, ListedMember, Presence, TorrentFile,
};
use infinidysk_debrid::{
    Account, Error, FileState, Lookup, Page, Remote, RemoteState, Service, Suspension,
};
use infinidysk_health::Settings as HealthSettings;
use infinidysk_vfs::file_ref;
use tokio::sync::watch;
use tokio::time::timeout;
use tracing::{info, warn};
use unicode_normalization::UnicodeNormalization as _;
use uuid::Uuid;

use super::{Debrid, sentence};
use crate::config::NotificationEvent;
use crate::notifications::Notifications;

const MINUTE: i64 = 60 * 1000;
const HOUR: i64 = 60 * MINUTE;
const DAY: i64 = 24 * HOUR;

/// How long after one look at an account's list the next begins.
pub(super) const LIST_EVERY: i64 = DAY;
/// A list that was not read to its end in this time is started over: its first pages say
/// little by now. 50,000 items take 500 pages, which is a third of it while something plays.
const LIST_LIFE: i64 = DAY;
/// How often a Real-Debrid file's own link is checked. Its links die after about three
/// months, so a week finds one while it is news, and leaves the services alone.
pub(super) const LINK_EVERY: i64 = 7 * DAY;
/// Between two requests to one account, on average: the longest and the shortest.
const REQUEST_GAP: i64 = 10 * 1000;
const SHORTEST_GAP: i64 = 2 * 1000;
/// Requests a file gets in one cycle: two for its link, and one for lists and doubts.
const REQUESTS: i64 = 3;
/// Between two pieces of work while something plays or imports.
const BUSY_GAP: i64 = MINUTE;
/// The longest wait between looks at an account that gives no answer.
const LONGEST_SILENCE: i64 = 6 * HOUR;
/// The longest wait between lookups of a file that keep proving nothing, and of one that the
/// service cannot serve now. That one is lost after a day in which every lookup said so, and
/// a handful of them says it as well as fifty.
const LONGEST_DOUBT: i64 = DAY;
const LONGEST_ABSENCE: i64 = 6 * HOUR;
/// The longest one request and its place in the queue may take.
const PATIENCE: Duration = Duration::from_mins(1);
/// Between two looks for something to do.
const TICK: Duration = Duration::from_mins(1);
/// Lets the mount and the first streams settle.
const STARTUP_DELAY: Duration = Duration::from_secs(20);
/// One line in the log and one notification tell of every file an account lost in this time.
const TELL_EVERY: i64 = HOUR;
/// An account that was refused and works again is well after this time. A plan can look fine
/// and be refused at the next request.
const STEADY: i64 = HOUR;
/// Files followed until a read proves that they are back.
const RETURNED: i64 = 1000;

type Clock = Box<dyn Fn() -> i64 + Send + Sync>;
type Gate = Box<dyn Fn() -> bool + Send + Sync>;

/// See the [module](self).
pub struct Checks {
    pub(super) debrid: Arc<Debrid>,
    pub(super) db: Db,
    settings: watch::Receiver<HealthSettings>,
    /// Something plays or imports.
    busy: Gate,
    notifications: Arc<Notifications>,
    clock: Clock,
    paces: Mutex<HashMap<Uuid, Pace>>,
    outages: Mutex<Outages>,
    /// Missing files the service has again. A read has to prove them before that is told.
    returned: Mutex<Option<HashSet<ItemId>>>,
    /// Files a person has checked right now.
    pub(super) checking: Mutex<HashSet<ItemId>>,
    /// How long one of those checks may take.
    pub(super) access_time: Duration,
}

/// Where the looks at one account are. A restart may forget it.
#[derive(Default)]
struct Pace {
    /// No request before this time.
    ready_at: i64,
    /// Files in the cycle of routine lookups, which sets the pace.
    files: i64,
    /// No page of the list, and no routine check of a link, before these.
    list_at: i64,
    link_at: i64,
    /// Looks in a row that got no answer, and why the last one did not.
    failures: u32,
    failed: Option<String>,
    /// Items the list names although files of theirs count as missing.
    revived: VecDeque<String>,
    /// When somebody was last told of lost files, and what nobody was told of since.
    told_at: Option<i64>,
    untold: Option<Loss>,
}

/// Lost files, by the first one of them.
struct Loss {
    item: ItemId,
    name: String,
    files: u64,
}

impl Pace {
    /// Between two requests, so that every file of the cycle has its turn in time.
    fn request_gap(&self) -> i64 {
        (LINK_EVERY / self.files.saturating_mul(REQUESTS).max(1)).clamp(SHORTEST_GAP, REQUEST_GAP)
    }

    /// Between two pieces of work while something plays or imports.
    fn busy_gap(&self) -> i64 {
        (LINK_EVERY / self.files.max(1)).clamp(REQUEST_GAP, BUSY_GAP)
    }

    /// Between two routine checks of a link. A tenth of the cycle is left for delays.
    fn link_gap(&self) -> i64 {
        LINK_EVERY / 10 * 9 / self.files.max(1)
    }
}

/// How a look for work ended.
enum Work {
    Done,
    /// Nothing is due before this time.
    Idle(i64),
}

#[derive(Default)]
struct Outages {
    /// Accounts that were refused before this start are no news.
    started: bool,
    /// Accounts whose refusal was told, and since when they work again.
    told: HashMap<Uuid, Option<i64>>,
}

/// What a lookup of one file says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Found {
    Present,
    /// The service itself said that it does not have it.
    Absent,
    /// The service says that it cannot serve it now.
    Unavailable(String),
    /// Nothing, for this reason.
    Unclear(String),
}

/// Why a piece of work ended early.
enum Stop {
    Service(Error),
    Db(infinidysk_db::Error),
}

impl From<infinidysk_db::Error> for Stop {
    fn from(error: infinidysk_db::Error) -> Self {
        Self::Db(error)
    }
}

/// A path as services may write it: in any letter case and Unicode form.
fn folded(path: &[String]) -> Vec<String> {
    let part = |part: &String| infinidysk_core::name::fold(&part.nfc().collect::<String>());
    path.iter().map(part).collect()
}

/// What the item `remote`, which `TorBox` lists with all of its files, says about `file`. The
/// client answers the same way when it is asked about one file.
fn says(remote: &Remote, file: &TorrentFile) -> Found {
    let wanted = file_ref(file);
    let other = || Found::Unclear(sentence(&Error::Changed.to_string()));
    if remote.id != wanted.remote || !remote.is(wanted.hash) {
        return other();
    }
    match &remote.state {
        RemoteState::Expired => Found::Absent,
        RemoteState::Complete if remote.files.is_empty() => {
            Found::Unclear("The item is finished but shows no files".to_owned())
        }
        RemoteState::Complete => match remote.files.iter().find(|f| f.id == wanted.file) {
            None => Found::Absent,
            Some(f)
                if f.size == wanted.size && folded(&f.path).ends_with(&folded(&wanted.path)) =>
            {
                Found::Present
            }
            Some(_) => other(),
        },
        RemoteState::Failed(why) => Found::Unclear(sentence(why)),
        RemoteState::Resolving | RemoteState::NeedsSelection | RemoteState::Downloading { .. } => {
            Found::Unclear("The service is still fetching this item".to_owned())
        }
    }
}

/// When to look again at a file whose lookups settle nothing: later each time, up to
/// `longest`.
fn later(access: &Access, now: i64, longest: i64) -> i64 {
    let waited = access
        .checked_at
        .filter(|_| access.check_reason.is_some())
        .map_or(0, |at| now.saturating_sub(at));
    now + waited.saturating_mul(2).clamp(HOSTED_RETRY_MS, longest)
}

/// `error` is about the account or the service as a whole, not about the file asked for.
fn is_general(error: &Error) -> bool {
    !matches!(
        error,
        Error::Changed | Error::Gone | Error::Refused(_) | Error::NotCached
    )
}

fn millis(duration: Duration) -> i64 {
    i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)
}

impl Checks {
    /// `busy` says whether something plays or imports, `settings` whether routine checks run.
    pub fn new(
        debrid: Arc<Debrid>,
        db: Db,
        settings: watch::Receiver<HealthSettings>,
        busy: impl Fn() -> bool + Send + Sync + 'static,
        notifications: Arc<Notifications>,
    ) -> Self {
        Self {
            debrid,
            db,
            settings,
            busy: Box::new(busy),
            notifications,
            clock: Box::new(infinidysk_db::now_ms),
            paces: Mutex::default(),
            outages: Mutex::default(),
            returned: Mutex::default(),
            checking: Mutex::default(),
            access_time: super::access::TIME,
        }
    }

    #[cfg(test)]
    pub(super) fn with_clock(
        mut self,
        clock: impl Fn() -> i64 + Send + Sync + 'static,
        access_time: Duration,
    ) -> Self {
        self.clock = Box::new(clock);
        self.access_time = access_time;
        self
    }

    pub(super) fn now(&self) -> i64 {
        (self.clock)()
    }

    pub(super) fn routine(&self) -> bool {
        self.settings.borrow().enabled
    }

    fn paces(&self) -> MutexGuard<'_, HashMap<Uuid, Pace>> {
        self.paces.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Reads or changes where the looks at account `id` are.
    fn pace<T>(&self, id: Uuid, change: impl FnOnce(&mut Pace) -> T) -> T {
        change(self.paces().entry(id).or_default())
    }

    /// Why the last look at an account failed and when the next one is.
    pub(super) fn failure(&self, account: Uuid) -> Option<(String, i64)> {
        self.pace(account, |pace| Some((pace.failed.clone()?, pace.ready_at)))
    }

    /// Looks after the accounts for as long as the process runs. Without an account it
    /// sleeps until the settings are saved.
    pub async fn run(self: Arc<Self>) {
        tokio::time::sleep(STARTUP_DELAY).await;
        // Every save sends these, after it has applied the accounts.
        let mut settings = self.settings.clone();
        loop {
            settings.mark_unchanged();
            let idle = self.debrid.roster().await.is_empty();
            let next = if idle { None } else { Some(self.step().await) };
            tokio::select! {
                changed = settings.changed() => {
                    if changed.is_err() {
                        return;
                    }
                }
                () = async {
                    match next {
                        Some(wait) => tokio::time::sleep(wait).await,
                        None => std::future::pending().await,
                    }
                } => {}
            }
        }
    }

    /// Does at most one piece of work for each account, and says how long to wait.
    pub(super) async fn step(&self) -> Duration {
        let standing = self.debrid.roster().await;
        self.tell_outages(&standing);
        if let Err(error) = self.tell_returned().await {
            warn!(reason = %error, "could not follow torrent files that are back");
        }
        if !self.routine() {
            return TICK;
        }
        let serving = standing.iter().filter(|a| a.suspension.is_none());
        let looks = serving.map(|a| self.look(a.id));
        let next = futures_util::future::join_all(looks).await;
        let now = self.now();
        let wait = next.into_iter().min().map_or(TICK, |at| {
            Duration::from_millis(at.saturating_sub(now).max(0).cast_unsigned())
        });
        wait.clamp(Duration::from_secs(1), TICK)
    }

    /// The next piece of work for account `id`, if its time has come. Returns when to come
    /// back.
    async fn look(&self, id: Uuid) -> i64 {
        let now = self.now();
        self.tell_lost(id, now).await;
        let ready_at = self.pace(id, |pace| pace.ready_at);
        if ready_at > now {
            return ready_at;
        }
        let Some(account) = self.debrid.accounts().get(id).map(|a| a.for_health()) else {
            return now + millis(TICK);
        };
        let before = account.usage().api_requests;
        let done = self.work(id, &account, now).await;
        let used = account.usage().api_requests.saturating_sub(before).max(1);
        let used = i64::try_from(used).unwrap_or(i64::MAX);
        let busy = (self.busy)();
        let now = self.now();
        match done {
            Ok(Work::Idle(until)) => until.min(now + millis(TICK)),
            Ok(Work::Done) => {
                let (ready_at, worked_again) = self.pace(id, |pace| {
                    let gap = used.saturating_mul(pace.request_gap());
                    let gap = if busy { gap.max(pace.busy_gap()) } else { gap };
                    pace.ready_at = now + gap;
                    pace.failures = 0;
                    (pace.ready_at, pace.failed.take().is_some())
                });
                if worked_again {
                    let (name, service) = self.debrid.called(id).await;
                    info!(account = %name, service,
                        "the files of a debrid account can be checked again");
                }
                ready_at
            }
            Err(Stop::Db(error)) => {
                warn!(reason = %error, "could not check the files of a debrid account");
                now + millis(TICK)
            }
            // The account itself is down, which is told once for all of its files.
            Err(Stop::Service(Error::Suspended(_) | Error::Unauthorized | Error::Plan(_))) => {
                now + millis(TICK)
            }
            Err(Stop::Service(error)) => self.back_off(id, &error, now).await,
        }
    }

    /// Leaves an account alone that gave no answer, longer each time.
    async fn back_off(&self, id: Uuid, error: &Error, now: i64) -> i64 {
        let asked = match error {
            Error::Throttled { after } => now + millis(*after),
            Error::Quota { until } => until.map_or(now, |at| at.saturating_mul(1000)),
            _ => now,
        };
        let reason = sentence(&error.to_string());
        let (ready_at, first) = self.pace(id, |pace| {
            let wait = (HOSTED_RETRY_MS << pace.failures.min(4)).min(LONGEST_SILENCE);
            pace.failures += 1;
            pace.ready_at = (now + wait).max(asked);
            let first = pace.failed.replace(reason.clone()).is_none();
            (pace.ready_at, first)
        });
        if first {
            let (name, service) = self.debrid.called(id).await;
            warn!(account = %name, service, %reason,
                "could not check the files of a debrid account; what was known about them stays");
        }
        ready_at
    }

    /// Does the next piece of work that is due.
    async fn work(&self, id: Uuid, account: &Account, now: i64) -> Result<Work, Stop> {
        let links = account.service() == Service::RealDebrid;
        // Only links have a cycle of their own. A list answers for all files at once.
        let files = if links {
            i64::try_from(self.db.watched_torrent_files(id).await?).unwrap_or(i64::MAX)
        } else {
            i64::from(self.db.has_files_at(id).await?)
        };
        let row = if files == 0 {
            None
        } else {
            self.db.debrid_account(id).await?
        };
        let Some(row) = row else {
            return Ok(Work::Idle(now + millis(TICK)));
        };
        let (list_at, link_at, revived) = self.pace(id, |pace| {
            pace.files = files;
            (pace.list_at, pace.link_at, pace.revived.pop_front())
        });
        let list_at = row
            .listed_at
            .filter(|_| row.listing_started_at.is_none())
            .map_or(list_at, |at| list_at.max(at + LIST_EVERY));
        if list_at <= now {
            if let Some(remote) = revived {
                self.pace(id, |pace| pace.revived.push_front(remote));
            }
            let read = self.read_page(account, &row, now).await;
            if read.is_err() {
                // A list that cannot be read must not keep files from their own lookups.
                self.pace(id, |pace| pace.list_at = now + 2 * HOSTED_RETRY_MS);
            }
            return read.map(|()| Work::Done);
        }
        if let Some(remote) = revived {
            let files = self.db.remote_torrent_files(id, &[&remote]).await?;
            if let Some(file) = files
                .iter()
                .find(|f| f.access.presence == Presence::Missing)
            {
                self.look_up(account, file).await?;
                return Ok(Work::Done);
            }
        }
        // The first one, due or not.
        let next = self.db.due_account_checks(id, i64::MAX, 1).await?.pop();
        let due_at = next.as_ref().and_then(|f| f.access.next_check_at);
        if let Some(file) = next.filter(|_| due_at.is_some_and(|at| at <= now)) {
            self.look_up(account, &file).await?;
            return Ok(Work::Done);
        }
        let mut until = due_at.map_or(list_at, |at| at.min(list_at));
        if links && let Some(file) = self.db.stalest_torrent_file(id, i64::MAX).await? {
            let looked = file.access.checked_at.or(file.access.presence_at);
            let link_at = link_at.max(looked.map_or(0, |at| at + LINK_EVERY));
            if link_at <= now {
                self.pace(id, |pace| pace.link_at = now + pace.link_gap());
                self.look_up(account, &file).await?;
                return Ok(Work::Done);
            }
            until = until.min(link_at);
        }
        Ok(Work::Idle(until))
    }

    /// Reads the next page of the account's list and notes what it names.
    ///
    /// Only [`Self::step`] calls this, and never for one account twice at a time. The
    /// database relies on that: a page of an older listing that ends late could otherwise
    /// count for a newer one.
    async fn read_page(
        &self,
        account: &Account,
        row: &DebridAccount,
        now: i64,
    ) -> Result<(), Stop> {
        let id = row.id;
        let under_way = row.listing_started_at.filter(|at| *at > now - LIST_LIFE);
        let (started, cursor) = if let Some(started) = under_way {
            let cursor = row.listing_cursor.as_deref();
            (started, cursor.and_then(|c| c.parse().ok()))
        } else {
            let _writing = self.db.write_permit().await;
            self.db.begin_account_listing(id, now).await?;
            (now, None)
        };
        // A page that shows a gap still says the truth about what it names. What fell into
        // the gap is left out, and that is no evidence either way.
        let Page { items, next, .. } = answer(account.page(cursor)).await.map_err(Stop::Service)?;
        let ended = self.now();
        if account.service() == Service::RealDebrid {
            let _writing = self.db.write_permit().await;
            let finished = items.iter().filter(|r| r.state == RemoteState::Complete);
            let finished: Vec<&str> = finished.map(|r| r.id.as_str()).collect();
            self.db
                .note_remotes_listed(id, started, &finished, ended)
                .await?;
        } else {
            let remotes: Vec<&str> = items.iter().map(|r| r.id.as_str()).collect();
            let files = self.db.remote_torrent_files(id, &remotes).await?;
            let by_id: HashMap<&str, &Remote> = items.iter().map(|r| (r.id.as_str(), r)).collect();
            let named: Vec<&TorrentFile> = files
                .iter()
                .filter(|f| {
                    by_id
                        .get(f.remote_id.as_str())
                        .is_some_and(|r| says(r, f) == Found::Present)
                })
                .collect();
            let members: Vec<ListedMember<'_>> = named
                .iter()
                .map(|f| ListedMember {
                    remote_id: &f.remote_id,
                    remote_file_id: Some(&f.remote_file_id),
                })
                .collect();
            let _writing = self.db.write_permit().await;
            self.db
                .note_torrents_listed(id, started, &members, ended)
                .await?;
            // A list never ends an absence, but it is a reason to ask again.
            self.pace(id, |pace| {
                for file in &named {
                    if file.access.presence == Presence::Missing
                        && !pace.revived.contains(&file.remote_id)
                    {
                        pace.revived.push_back(file.remote_id.clone());
                    }
                }
            });
        }
        let _writing = self.db.write_permit().await;
        if let Some(next) = next {
            self.db
                .save_account_listing(id, started, &next.to_string())
                .await?;
        } else {
            self.db.finish_account_listing(id, started, ended).await?;
        }
        Ok(())
    }

    /// Asks about `file`, and learns about the other files of its item what the answers say
    /// about them too.
    async fn look_up(&self, account: &Account, file: &TorrentFile) -> Result<(), Stop> {
        let mut group = self
            .db
            .remote_torrent_files(account.id(), &[&file.remote_id])
            .await?;
        group.retain(|f| f.handoff != HandoffState::Unowned || f.item == file.item);
        let item = file.remote_id.clone().into();
        let mut started = self.now();
        let found = if account.service() == Service::TorBox {
            // The item's own page names every file.
            answer(account.remote(&item))
                .await
                .map(|answer| match answer {
                    Lookup::Gone => group.into_iter().map(|f| (f, Found::Absent)).collect(),
                    Lookup::Found(remote) => group
                        .into_iter()
                        .map(|f| {
                            let found = says(&remote, &f);
                            (f, found)
                        })
                        .collect(),
                })
        } else {
            match ask(account, file).await {
                // Either the link is dead or the whole item is gone.
                Ok(Found::Absent) if group.len() > 1 => {
                    let asked = self.now();
                    let gone = match answer(account.remote(&item)).await {
                        Ok(Lookup::Gone) => true,
                        Ok(Lookup::Found(remote)) => remote.state == RemoteState::Expired,
                        Err(error) => {
                            let found = [(file.clone(), Found::Absent)];
                            self.settle(&found, started).await?;
                            return Err(Stop::Service(error));
                        }
                    };
                    if gone {
                        started = asked;
                    } else {
                        group.retain(|f| f.item == file.item);
                    }
                    Ok(group.into_iter().map(|f| (f, Found::Absent)).collect())
                }
                found => found.map(|found| vec![(file.clone(), found)]),
            }
        };
        let found: Vec<(TorrentFile, Found)> = match found {
            Ok(found) => found,
            Err(error) => {
                // A refused account says nothing about the file, and it stays due.
                if !matches!(
                    error,
                    Error::Suspended(_) | Error::Unauthorized | Error::Plan(_)
                ) {
                    let found = Found::Unclear(sentence(&error.to_string()));
                    self.settle(&[(file.clone(), found)], started).await?;
                }
                return Err(Stop::Service(error));
            }
        };
        self.settle(&found, started).await?;
        Ok(())
    }

    /// Records what a lookup that began at `started` found, and tells of what is lost now.
    pub(super) async fn settle(
        &self,
        found: &[(TorrentFile, Found)],
        started: i64,
    ) -> Result<(), infinidysk_db::Error> {
        let ended = self.now();
        let mut lost = Vec::new();
        let writing = self.db.write_permit().await;
        for (file, found) in found {
            let result = match found {
                Found::Present => CheckResult::Present,
                Found::Absent => CheckResult::Absent,
                Found::Unavailable(reason) => CheckResult::Unavailable {
                    reason,
                    retry_at: Some(later(&file.access, ended, LONGEST_ABSENCE)),
                },
                Found::Unclear(reason) => CheckResult::Unclear {
                    reason,
                    retry_at: Some(later(&file.access, ended, LONGEST_DOUBT)),
                },
            };
            let check = AccessCheck {
                generation: file.generation,
                started_at: started,
                ended_at: ended,
                result,
            };
            let Some(known) = self.db.record_torrent_check(file.item, &check).await? else {
                continue;
            };
            if known.presence == Presence::Missing && file.access.presence != Presence::Missing {
                lost.push(file);
            }
            if known.presence == Presence::Returned {
                let mut returned = self.returned();
                returned.get_or_insert_default().insert(file.item);
            }
        }
        drop(writing);
        if let Some(first) = lost.first() {
            self.lost(first, lost.len() as u64, ended).await;
        }
        Ok(())
    }

    /// Tells of `files` lost files of one account, of which `first` is one.
    async fn lost(&self, first: &TorrentFile, files: u64, now: i64) {
        self.pace(first.account, |pace| {
            let name = first.path.rsplit('/').next().unwrap_or(&first.path);
            let untold = pace.untold.get_or_insert_with(|| Loss {
                item: first.item,
                name: name.to_owned(),
                files: 0,
            });
            untold.files += files;
        });
        self.tell_lost(first.account, now).await;
    }

    /// One line and one notification for everything an account lost since the last ones.
    async fn tell_lost(&self, id: Uuid, now: i64) {
        let loss = self.pace(id, |pace| {
            if pace.told_at.is_some_and(|at| now < at + TELL_EVERY) {
                return None;
            }
            let loss = pace.untold.take()?;
            pace.told_at = Some(now);
            Some(loss)
        });
        let Some(Loss { item, name, files }) = loss else {
            return;
        };
        let (account, service) = self.debrid.called(id).await;
        warn!(account = %account, service, files,
            "a debrid service no longer has files of the library; see Health for what to do");
        self.notifications.emit_hosted_file(
            NotificationEvent::ActionNeeded,
            item.0,
            &name,
            files,
            service,
        );
    }

    fn returned(&self) -> MutexGuard<'_, Option<HashSet<ItemId>>> {
        self.returned.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Tells of files that were missing and that a read has proved since, whoever read them.
    async fn tell_returned(&self) -> Result<(), infinidysk_db::Error> {
        let known = self.returned().clone();
        let known = if let Some(known) = known {
            known
        } else {
            let query = Attention {
                state: Some(HostedState::Returned),
                limit: RETURNED,
                ..Attention::default()
            };
            let (files, _) = self.db.hosted_attention(&query).await?;
            let found: HashSet<ItemId> = files.iter().map(|(item, _)| item.id).collect();
            self.returned().get_or_insert_default().extend(&found);
            found
        };
        if known.is_empty() {
            return Ok(());
        }
        let ids: Vec<ItemId> = known.into_iter().collect();
        let files = self.db.torrent_files_of(&ids).await?;
        for id in ids {
            let file = files.iter().find(|f| f.item == id);
            if file.is_some_and(|f| f.access.presence == Presence::Returned) {
                continue;
            }
            if let Some(returned) = self.returned().as_mut() {
                returned.remove(&id);
            }
            if let Some(file) = file.filter(|f| f.access.presence == Presence::Present) {
                let (_, service) = self.debrid.called(file.account).await;
                let name = file.path.rsplit('/').next().unwrap_or(&file.path);
                self.notifications.emit_hosted_file(
                    NotificationEvent::HealthRecovered,
                    id.0,
                    name,
                    1,
                    service,
                );
            }
        }
        Ok(())
    }

    /// Tells once that a service refuses an account, and once that it works again. The log
    /// has both from [`Debrid`].
    fn tell_outages(&self, accounts: &[Listed]) {
        let now = self.now();
        let mut outages = self.outages.lock().unwrap_or_else(PoisonError::into_inner);
        let old = !std::mem::replace(&mut outages.started, true);
        for account in accounts {
            let id = account.id;
            let refused = matches!(
                account.suspension,
                Some(Suspension::Unauthorized | Suspension::Plan)
            );
            let event = match (outages.told.get_mut(&id), refused) {
                (None, true) => {
                    outages.told.insert(id, None);
                    (!old).then_some(NotificationEvent::ProviderUnavailable)
                }
                (Some(well), true) => {
                    *well = None;
                    None
                }
                (Some(well), false) if account.suspension.is_none() => {
                    let steady = now >= *well.get_or_insert(now) + STEADY;
                    if steady {
                        outages.told.remove(&id);
                    }
                    steady.then_some(NotificationEvent::ProviderRecovered)
                }
                _ => None,
            };
            if let Some(event) = event {
                self.notifications
                    .emit_debrid_account(event, id, &account.name);
            }
        }
        // An account that was removed cannot look like one that works again.
        outages
            .told
            .retain(|id, _| accounts.iter().any(|a| a.id == *id));
    }
}

/// An account of the settings.
pub(super) struct Listed {
    pub(super) id: Uuid,
    pub(super) name: String,
    pub(super) service: Service,
    /// Why it serves nothing; `None` while it serves.
    pub(super) suspension: Option<Suspension>,
}

impl Debrid {
    /// The accounts of the settings, as they are now.
    pub(super) async fn roster(&self) -> Vec<Listed> {
        let entries = self.entries.lock().await;
        let listed = entries.iter().map(|entry| Listed {
            id: entry.config.id,
            name: entry.name.clone(),
            service: entry.config.service,
            suspension: self
                .accounts
                .get(entry.config.id)
                .map_or(Some(Suspension::Removed), |a| a.suspension()),
        });
        let listed = listed.collect();
        drop(entries);
        listed
    }

    /// The name of account `id` in the settings and of its service, for people.
    pub(super) async fn called(&self, id: Uuid) -> (String, &'static str) {
        let found = self.roster().await.into_iter().find(|a| a.id == id);
        found.map_or((String::new(), "the debrid service"), |a| {
            (a.name, a.service.title())
        })
    }
}

/// Waits for an answer of a service, for a while.
pub(super) async fn answer<T>(call: impl Future<Output = Result<T, Error>>) -> Result<T, Error> {
    timeout(PATIENCE, call).await.unwrap_or(Err(Error::Timeout))
}

/// Asks the service about this exact file, without a delivery link or traffic. An error is
/// about the account or the service, not about the file.
pub(super) async fn ask(account: &Account, file: &TorrentFile) -> Result<Found, Error> {
    let service = account.service().title();
    match answer(account.check(&file_ref(file))).await {
        Ok(FileState::Present) => Ok(Found::Present),
        Ok(FileState::Missing) | Err(Error::Gone) => Ok(Found::Absent),
        Ok(FileState::Unavailable) => Ok(Found::Unavailable(format!(
            "{service} says that it cannot serve this file now"
        ))),
        Ok(FileState::Unknown) => Ok(Found::Unclear(format!(
            "{service} did not give a clear answer about this file"
        ))),
        Err(error) if is_general(&error) => Err(error),
        Err(error) => Ok(Found::Unclear(sentence(&error.to_string()))),
    }
}

#[cfg(test)]
mod tests;
