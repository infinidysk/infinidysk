//! The configured accounts and what can be asked of them.

use std::collections::HashMap;
use std::fmt;
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock};
use std::time::Duration;

use infinidysk_core::InfoHash;
use infinidysk_core::torrent::Source;
use reqwest::{Client, Url};
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;
use tokio::time::Instant;
use uuid::Uuid;

use crate::api::{Api, Line, Rates};
use crate::error::{Error, Suspension};
use crate::gate::{Class, Urgency};
use crate::links::Links;
use crate::listing::is_last;
use crate::memory::Memory;
use crate::net::{Fault, HostLimits, Hosts, api_client};
use crate::reader::{Open, Positions, RangeReader, ReadEvents, ReadLimits, ReadMode};
use crate::remote::{
    Added, Cursor, FileRef, FileState, Lookup, Page, Profile, RemoteFileId, RemoteId, RemoteState,
    Says,
};
use crate::sign_in::Sessions;
use crate::{real_debrid, torbox};

/// Hosted files open at the same time, over all accounts.
const MAX_OPEN: usize = 128;
/// Items in one [`Page`].
const PAGE: u64 = 100;
/// Suspensions kept for a subscriber that is slow to read them.
const SUSPENSIONS: usize = 256;

/// A debrid service.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Service {
    #[serde(rename = "torbox")]
    TorBox,
    #[serde(rename = "real_debrid")]
    RealDebrid,
}

impl Service {
    /// The name stored in the settings and the database.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::TorBox => "torbox",
            Self::RealDebrid => "real_debrid",
        }
    }

    /// The name people know.
    #[must_use]
    pub const fn title(self) -> &'static str {
        match self {
            Self::TorBox => "TorBox",
            Self::RealDebrid => "Real-Debrid",
        }
    }

    /// Whether a file with this name can be read by itself. Real-Debrid packs everything
    /// into one archive as soon as one selected file is not video or audio.
    #[must_use]
    pub fn streams(self, name: &str) -> bool {
        match self {
            Self::TorBox => true,
            Self::RealDebrid => real_debrid::streams(name),
        }
    }

    const fn rates(self) -> Rates {
        match self {
            Self::TorBox => torbox::RATES,
            Self::RealDebrid => real_debrid::RATES,
        }
    }
}

impl fmt::Display for Service {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Text that names no service.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("not a debrid service")]
pub struct UnknownService;

impl FromStr for Service {
    type Err = UnknownService;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        [Self::TorBox, Self::RealDebrid]
            .into_iter()
            .find(|service| service.as_str() == s)
            .ok_or(UnknownService)
    }
}

/// An account as the settings describe it.
#[derive(Clone, PartialEq, Eq)]
pub struct AccountConfig {
    pub id: Uuid,
    pub service: Service,
    /// The person's token, or what [`Accounts::signed_in`] returned.
    pub token: String,
    pub enabled: bool,
}

/// Never shows the token.
impl fmt::Debug for AccountConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AccountConfig")
            .field("id", &self.id)
            .field("service", &self.service)
            .field("enabled", &self.enabled)
            .finish_non_exhaustive()
    }
}

/// Where the services answer.
#[derive(Clone, Debug)]
pub struct Endpoints {
    torbox: Url,
    real_debrid: Url,
    /// Accept file links to this machine and its private networks, also without TLS.
    simulated: bool,
}

impl Default for Endpoints {
    fn default() -> Self {
        let official = |url: &str| url.parse().expect("the constant is a valid URL");
        Self {
            torbox: official(torbox::ORIGIN),
            real_debrid: official(real_debrid::ORIGIN),
            simulated: false,
        }
    }
}

impl Endpoints {
    /// Simulated services on this machine or its private networks, for tests. Each URL ends with `/` and stands
    /// for the service's documented base address.
    #[must_use]
    pub const fn simulated(torbox: Url, real_debrid: Url) -> Self {
        Self {
            torbox,
            real_debrid,
            simulated: true,
        }
    }
}

/// An account stopped serving. Its open readers have ended before this is sent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Suspended {
    pub account: Uuid,
    pub why: Suspension,
}

/// What all accounts have in common.
#[derive(Debug)]
pub(crate) struct Common {
    http: Client,
    host_limits: Arc<HostLimits>,
    endpoints: Endpoints,
    pub(crate) memory: Arc<Memory>,
    window: AtomicU64,
    open: AtomicUsize,
    suspensions: broadcast::Sender<Suspended>,
    sessions: Sessions,
}

impl Common {
    /// A place for one more open file.
    fn place(self: &Arc<Self>) -> Option<Place> {
        let more = |open| (open < MAX_OPEN).then_some(open + 1);
        self.open
            .try_update(Ordering::Relaxed, Ordering::Relaxed, more)
            .ok()?;
        Some(Place(Arc::clone(self)))
    }

    /// The full read-ahead window of one open. 0 turns read-ahead off.
    pub(crate) fn window(&self) -> u64 {
        self.window.load(Ordering::Relaxed)
    }
}

/// One of the [`MAX_OPEN`] files that may be open.
#[derive(Debug)]
pub(crate) struct Place(Arc<Common>);

impl Drop for Place {
    fn drop(&mut self) {
        self.0.open.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Every configured account, shared by whatever reads or adds torrents.
#[derive(Debug)]
pub struct Accounts {
    common: Arc<Common>,
    accounts: RwLock<HashMap<Uuid, Account>>,
}

impl Accounts {
    /// Starts without accounts. Nothing is sent before one is used.
    pub fn new(limits: ReadLimits, endpoints: Endpoints) -> Result<Self, Error> {
        Ok(Self {
            common: Arc::new(Common {
                http: api_client()?,
                host_limits: Arc::default(),
                endpoints,
                memory: Memory::new(limits.total),
                window: AtomicU64::new(limits.window),
                open: AtomicUsize::new(0),
                suspensions: broadcast::channel(SUSPENSIONS).0,
                sessions: Sessions::default(),
            }),
            accounts: RwLock::default(),
        })
    }

    #[must_use]
    pub fn get(&self, id: Uuid) -> Option<Account> {
        let accounts = self.accounts.read().unwrap_or_else(PoisonError::into_inner);
        accounts.get(&id).cloned()
    }

    /// Every account of the settings, in no order.
    #[must_use]
    pub fn all(&self) -> Vec<Account> {
        let accounts = self.accounts.read().unwrap_or_else(PoisonError::into_inner);
        accounts.values().cloned().collect()
    }

    /// Makes the accounts those of the settings. An unchanged one keeps running. One that
    /// is gone, disabled or has another token ends its readers at once.
    ///
    /// No token serves before somebody confirmed it. So an account that is new, that has
    /// another token or that was disabled before is [`Suspension::Unchecked`]. Call
    /// [`Account::resume`] once [`Account::profile`] shows the right user. Repeating the
    /// settings of a suspended account does not resume it.
    pub fn apply(&self, wanted: Vec<AccountConfig>) {
        let mut accounts = self
            .accounts
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        let mut kept = HashMap::with_capacity(wanted.len());
        for config in wanted {
            let id = config.id;
            let account = match accounts.remove(&id) {
                Some(old) if old.is(&config) => old,
                old => {
                    if let Some(old) = old {
                        old.suspend(Suspension::Replaced);
                    }
                    let new = self.account(id, config.service, config.token);
                    new.inner.standing.lock().suspension = Some(Suspension::Unchecked);
                    new
                }
            };
            if config.enabled {
                account.inner.standing.enable();
            } else {
                account.suspend(Suspension::Disabled);
            }
            kept.insert(id, account);
        }
        for removed in std::mem::replace(&mut *accounts, kept).into_values() {
            removed.suspend(Suspension::Removed);
        }
    }

    /// An account for a token that is not saved yet, only to look at its profile. It is not
    /// listed here and ends with its last clone.
    #[must_use]
    pub fn unsaved(&self, service: Service, token: String) -> Account {
        self.account(Uuid::nil(), service, token)
    }

    /// Applies new read-ahead limits to every open file.
    pub fn set_limits(&self, limits: ReadLimits) {
        self.common.window.store(limits.window, Ordering::Relaxed);
        self.common.memory.set_limit(limits.total);
    }

    /// Every suspension from now on, whoever caused it. A receiver that lags has missed
    /// some, and has to treat every account as suspended once.
    #[must_use]
    pub fn suspensions(&self) -> broadcast::Receiver<Suspended> {
        self.common.suspensions.subscribe()
    }

    /// What calls `service`, and its base address.
    pub(crate) fn at(&self, service: Service) -> (&Client, &Url) {
        let endpoints = &self.common.endpoints;
        let base = match service {
            Service::TorBox => &endpoints.torbox,
            Service::RealDebrid => &endpoints.real_debrid,
        };
        (&self.common.http, base)
    }

    pub(crate) fn is_simulated(&self) -> bool {
        self.common.endpoints.simulated
    }

    fn account(&self, id: Uuid, service: Service, token: String) -> Account {
        let (http, base) = self.at(service);
        let standing: Arc<Standing> = Arc::default();
        let common = &self.common;
        let session = match service {
            Service::RealDebrid => common.sessions.of(&token, http, base),
            Service::TorBox => None,
        };
        Account {
            inner: Arc::new(Inner {
                id,
                service,
                line: Line::new(
                    http.clone(),
                    base.clone(),
                    token,
                    session,
                    service.rates(),
                    Arc::clone(&standing),
                ),
                shared: Arc::clone(common),
                hosts: Hosts::new(
                    Arc::clone(&common.host_limits),
                    Arc::clone(&standing),
                    service == Service::TorBox,
                    common.endpoints.simulated,
                ),
                links: Links::default(),
                standing,
                counters: Counters::default(),
            }),
            class: Class::Acquisition,
        }
    }
}

/// One login at a debrid service. Clones share everything.
#[derive(Clone, Debug)]
pub struct Account {
    inner: Arc<Inner>,
    class: Class,
}

#[derive(Debug)]
pub(crate) struct Inner {
    id: Uuid,
    service: Service,
    line: Line,
    pub(crate) shared: Arc<Common>,
    pub(crate) hosts: Hosts,
    pub(crate) links: Links,
    standing: Arc<Standing>,
    pub(crate) counters: Counters,
}

/// Whether the account may work. The suspension and the open readers change under one lock,
/// so a reader that opens during a suspension either ends with the others or never starts.
#[derive(Debug, Default)]
pub(crate) struct Standing(Mutex<Readers>);

impl Standing {
    fn lock(&self) -> MutexGuard<'_, Readers> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn check(&self) -> Result<(), Error> {
        self.lock()
            .suspension
            .map_or(Ok(()), |why| Err(Error::Suspended(why)))
    }

    /// The settings switched the account on. That alone proves nothing about its token.
    fn enable(&self) {
        let mut readers = self.lock();
        if readers.suspension == Some(Suspension::Disabled) {
            readers.suspension = Some(Suspension::Unchecked);
        }
    }
}

#[derive(Debug, Default)]
struct Readers {
    suspension: Option<Suspension>,
    open: HashMap<u64, Positions>,
    opened: u64,
}

#[derive(Debug, Default)]
pub(crate) struct Counters {
    /// For players, for imports and for checks.
    fetched: [AtomicU64; 3],
    pub(crate) served: AtomicU64,
    pub(crate) abandoned: AtomicU64,
    pub(crate) file_requests: AtomicU64,
    pub(crate) waits: AtomicU64,
    pub(crate) waited_ns: AtomicU64,
    pub(crate) failed: AtomicU64,
}

impl Counters {
    pub(crate) fn fetched(&self, class: Class, bytes: u64) {
        let counter = match class {
            Class::Player | Class::ReadAhead => 0,
            Class::Acquisition => 1,
            Class::Health => 2,
        };
        self.fetched[counter].fetch_add(bytes, Ordering::Relaxed);
    }

    /// Everything fetched, whoever it was for.
    pub(crate) fn all_fetched(&self) -> u64 {
        let counters = self.fetched.iter();
        counters.map(|c| c.load(Ordering::Relaxed)).sum()
    }
}

/// What an account did since it was set up.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Usage {
    /// Bytes received from file hosts.
    pub fetched_bytes: u64,
    /// The same by what they were for: players, imports and checks.
    pub player_bytes: u64,
    pub import_bytes: u64,
    pub check_bytes: u64,
    /// Bytes given to readers. A reader that goes back a little is served from memory, so
    /// this can exceed `fetched_bytes`.
    pub served_bytes: u64,
    /// Bytes received and thrown away unread by readers that have closed or moved on.
    pub abandoned_bytes: u64,
    pub api_requests: u64,
    pub file_requests: u64,
    pub open_reads: usize,
    /// Reads that had to wait for bytes, and for how long in total.
    pub waits: u64,
    pub waited: Duration,
    /// Reads that failed for their caller after every retry. None of a suspended account.
    pub failed_reads: u64,
}

impl Inner {
    pub(crate) const fn id(&self) -> Uuid {
        self.id
    }

    fn api<'a>(&'a self, urgency: &'a Urgency) -> Api<'a> {
        Api {
            line: &self.line,
            urgency,
            always: false,
        }
    }

    /// Runs `call` unless the account is suspended, and suspends it when the answer says
    /// that nothing will work any more. Requests check the suspension again when they go
    /// out.
    async fn run<T>(&self, call: impl Future<Output = Result<T, Error>>) -> Result<T, Error> {
        self.standing.check()?;
        let result = call.await;
        self.note(result.as_ref().err());
        result
    }

    fn note(&self, error: Option<&Error>) {
        match error {
            Some(Error::Unauthorized) => self.suspend(Suspension::Unauthorized, false),
            Some(Error::Plan(_)) => self.suspend(Suspension::Plan, false),
            _ => {}
        }
    }

    /// Ends every reader before it returns. A reason we found out never replaces one that
    /// is already there. The user's own switch stays until the account itself is gone.
    fn suspend(&self, why: Suspension, replace: bool) {
        {
            // Held to the end, so whoever suspends at the same moment waits for it too.
            let mut readers = self.standing.lock();
            let before = readers.suspension;
            let gone = |why| matches!(why, Suspension::Removed | Suspension::Replaced);
            let stays = before.is_some_and(|before| {
                gone(before) || (before == Suspension::Disabled && !gone(why))
            });
            if stays || before == Some(why) || (before.is_some() && !replace) {
                return;
            }
            readers.suspension = Some(why);
            for (_, positions) in readers.open.drain() {
                positions.suspend(self, why);
            }
        }
        self.links.clear();
        self.hosts.close();
        // An error only means that nobody listens.
        let _ = self.shared.suspensions.send(Suspended {
            account: self.id,
            why,
        });
    }

    /// Forgets a reader that closes, and ends what it kept.
    pub(crate) fn closed(&self, id: u64) {
        let positions = self.standing.lock().open.remove(&id);
        if let Some(mut positions) = positions {
            positions.let_go(self);
        }
    }

    /// Looks at what the reader `id` has open. `None` once it ended.
    pub(crate) fn positions<T>(
        &self,
        id: u64,
        look: impl FnOnce(&mut Positions) -> T,
    ) -> Option<T> {
        self.standing.lock().open.get_mut(&id).map(look)
    }

    /// Asks the service for a new link, once it proved that `file` is still the same.
    pub(crate) async fn new_link(&self, urgency: &Urgency, file: &FileRef) -> Result<Url, Fault> {
        self.standing.check()?;
        let api = self.api(urgency);
        let link = match self.service {
            Service::TorBox => torbox::link(api, file).await,
            Service::RealDebrid => real_debrid::link(api, file).await,
        };
        if let Err(Fault::Other(error)) = &link {
            self.note(Some(error));
        }
        link
    }
}

impl Account {
    fn is(&self, config: &AccountConfig) -> bool {
        self.inner.service == config.service && self.inner.line.token() == config.token
    }

    fn urgency(&self) -> Urgency {
        Urgency::call(self.class)
    }

    #[must_use]
    pub fn id(&self) -> Uuid {
        self.inner.id
    }

    #[must_use]
    pub fn service(&self) -> Service {
        self.inner.service
    }

    /// Until when it gets no new links to files, if its allowance is used up.
    #[must_use]
    pub fn used_up_until(&self) -> Option<Instant> {
        self.inner.links.used_up_until()
    }

    /// The same account for routine checks, which wait for everything else.
    #[must_use]
    pub fn for_health(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
            class: Class::Health,
        }
    }

    /// Who the token belongs to. Works on a suspended account too, to find out whether it
    /// can be resumed.
    pub async fn profile(&self) -> Result<Profile, Error> {
        let urgency = self.urgency();
        let api = Api {
            always: true,
            ..self.inner.api(&urgency)
        };
        let profile = match self.inner.service {
            Service::TorBox => torbox::profile(api).await,
            Service::RealDebrid => real_debrid::profile(api).await,
        };
        self.inner.note(profile.as_ref().err());
        profile
    }

    /// Everything the account holds of the torrent right now. Empty means that the whole
    /// list was read and does not have it.
    pub async fn find(&self, hash: InfoHash) -> Result<Vec<crate::Remote>, Error> {
        let urgency = self.urgency();
        let api = self.inner.api(&urgency);
        self.inner
            .run(async {
                match self.inner.service {
                    Service::TorBox => torbox::find(api, hash).await,
                    Service::RealDebrid => real_debrid::find(api, hash).await,
                }
            })
            .await
    }

    /// Adds a torrent, once. Without `downloads` the service never starts to fetch
    /// anything: the answer is [`Error::NotCached`] unless the content is there already.
    ///
    /// After [`Error::Timeout`] or [`Error::Unavailable`] the torrent may have been added. The
    /// same goes for a call that is dropped before it answers. Call [`Self::find`] before
    /// trying again. Real-Debrid wants 20 seconds between two adds, and an earlier one is
    /// [`Error::Throttled`] without being sent.
    pub async fn add(&self, source: &Source, downloads: bool) -> Result<Added, Error> {
        let urgency = self.urgency();
        let api = self.inner.api(&urgency);
        self.inner
            .run(async {
                match (self.inner.service, downloads) {
                    (Service::TorBox, _) => self.item(torbox::add(api, source, downloads).await),
                    (Service::RealDebrid, true) => self.item(real_debrid::add(api, source).await),
                    // The service has no add that promises not to download.
                    (Service::RealDebrid, false) => {
                        let hash = source.magnet().hash;
                        let mut held = real_debrid::find(api, hash).await?;
                        held.retain(|r| r.state == RemoteState::Complete);
                        if held.is_empty() {
                            return Err(Error::NotCached);
                        }
                        Ok(Added::Existing(held))
                    }
                }
            })
            .await
            .map_err(|error| match error {
                // Whatever this answer was, it does not say what became of the torrent.
                Error::Malformed(what) => {
                    Error::Unavailable(format!("the debrid service gave an unclear answer: {what}"))
                }
                error => error,
            })
    }

    /// The item an add made. The service may need a moment until it knows it itself.
    fn item(&self, added: Result<RemoteId, Error>) -> Result<Added, Error> {
        let id = added?;
        self.inner.line.added(&id);
        Ok(Added::Item(id))
    }

    /// Asks the service about one exact item. Never answers from memory.
    pub async fn remote(&self, id: &RemoteId) -> Result<Lookup, Error> {
        let urgency = self.urgency();
        let api = self.inner.api(&urgency);
        self.inner
            .run(async {
                match self.inner.service {
                    Service::TorBox => torbox::lookup(api, id).await,
                    Service::RealDebrid => real_debrid::lookup(api, id).await,
                }
            })
            .await
    }

    /// Whether the service still has the files of the finished item `id`. Uses no traffic.
    pub async fn delivers(&self, id: &RemoteId) -> Result<bool, Error> {
        if self.inner.service == Service::TorBox {
            // An item without its files says so there.
            return Ok(true);
        }
        let urgency = self.urgency();
        let api = self.inner.api(&urgency);
        self.inner.run(real_debrid::delivers(api, id)).await
    }

    /// Asks whether the account can still serve this exact file, without making a delivery
    /// link or using traffic. Never answers from memory.
    ///
    /// It fails with [`Error::Changed`] when the item holds another file in its place.
    pub async fn check(&self, file: &FileRef) -> Result<FileState, Error> {
        let said = self.check_item(std::slice::from_ref(file)).await?;
        // The first file always has an answer.
        said.into_iter()
            .next()
            .flatten()
            .unwrap_or(Ok(FileState::Unknown))
    }

    /// [`Self::check`] for the first of `files`, all of one item, with what the same answers
    /// say about the others. `None` for a file they say nothing about: nobody asked further
    /// than the first one needs. An error is about the account or the service.
    pub async fn check_item(&self, files: &[FileRef]) -> Result<Vec<Option<Says>>, Error> {
        let Some(first) = files.first() else {
            return Ok(Vec::new());
        };
        let urgency = self.urgency();
        let api = self.inner.api(&urgency);
        self.inner
            .run(async {
                match self.inner.service {
                    Service::TorBox => torbox::check(api, &first.remote, files).await,
                    Service::RealDebrid => real_debrid::check(api, first, files).await,
                }
            })
            .await
    }

    /// Tells Real-Debrid which files to fetch. That starts a download, so it needs
    /// `downloads`. `TorBox` always fetches every file and needs no selection.
    pub async fn select(
        &self,
        id: &RemoteId,
        files: &[RemoteFileId],
        downloads: bool,
    ) -> Result<(), Error> {
        let urgency = self.urgency();
        let api = self.inner.api(&urgency);
        self.inner
            .run(async {
                match self.inner.service {
                    Service::TorBox => Ok(()),
                    Service::RealDebrid if !downloads => Err(Error::Refused(
                        "Selecting files would start a download, which is not allowed here."
                            .to_owned(),
                    )),
                    Service::RealDebrid => real_debrid::select(api, id, files).await,
                }
            })
            .await
    }

    /// The next part of the account's list, from the start without a cursor. Only
    /// [`Self::remote`] can settle whether an item is there.
    pub async fn page(&self, cursor: Option<Cursor>) -> Result<Page, Error> {
        let urgency = self.urgency();
        let api = self.inner.api(&urgency);
        let (offset, last) = cursor.map_or((0, None), |c| (c.offset, Some(c.last)));
        let (mut listed, total) = self
            .inner
            .run(async {
                match self.inner.service {
                    Service::TorBox => torbox::list(api, offset, PAGE, true).await,
                    Service::RealDebrid => real_debrid::list(api, offset, PAGE).await,
                }
            })
            .await?;
        let end = is_last(offset, listed.len(), PAGE, total);
        let next = listed.last().filter(|_| !end).map(|entry| Cursor {
            offset: offset + listed.len() as u64 - 1,
            last: entry.id.clone(),
        });
        // The first entry repeats the last one of the page before.
        let gap = last.is_some() && listed.first().map(|l| &l.id) != last.as_ref();
        if last.is_some() && !gap {
            listed.remove(0);
        }
        Ok(Page {
            items: listed.into_iter().filter_map(|l| l.remote).collect(),
            next,
            gap,
        })
    }

    /// Opens a file for reading. Nothing is requested before the first read.
    pub fn open(
        &self,
        file: FileRef,
        mode: ReadMode,
        events: Option<ReadEvents>,
    ) -> Result<RangeReader, Error> {
        let place = self.inner.shared.place();
        let mut readers = self.inner.standing.lock();
        if let Some(why) = readers.suspension {
            return Err(Error::Suspended(why));
        }
        let place = place.ok_or_else(|| {
            Error::Unavailable(format!(
                "{MAX_OPEN} files from debrid services are open already"
            ))
        })?;
        readers.opened += 1;
        let id = readers.opened;
        let open = Open::new(file.size, mode, self.class, &self.inner.shared.memory);
        readers.open.insert(id, Positions::new(Arc::clone(&open)));
        drop(readers);
        let account = Arc::clone(&self.inner);
        Ok(RangeReader::new(account, id, open, file, events, place))
    }

    /// Ends every open reader before it returns, and refuses everything until
    /// [`Self::resume`]. An account that is disabled, removed or replaced stays so.
    pub fn suspend(&self, why: Suspension) {
        self.inner.suspend(why, true);
    }

    /// Lets the account work again after a check, and returns whether it may work now. A
    /// check changes nothing about an account that is disabled, removed or replaced. Readers
    /// that ended stay ended.
    pub fn resume(&self) -> bool {
        let mut readers = self.inner.standing.lock();
        let cleared = match readers.suspension {
            Some(Suspension::Disabled | Suspension::Removed | Suspension::Replaced) => false,
            None | Some(Suspension::Unchecked | Suspension::Unauthorized | Suspension::Plan) => {
                readers.suspension = None;
                true
            }
        };
        drop(readers);
        if cleared {
            self.inner.links.clear();
            // A doubt from before the check would suspend it again at the next bad answer.
            self.inner.line.verified();
        }
        cleared
    }

    #[must_use]
    pub fn suspension(&self) -> Option<Suspension> {
        self.inner.standing.lock().suspension
    }

    #[must_use]
    pub fn usage(&self) -> Usage {
        let c = &self.inner.counters;
        let read = |counter: &AtomicU64| counter.load(Ordering::Relaxed);
        let [player_bytes, import_bytes, check_bytes] = c.fetched.each_ref().map(read);
        Usage {
            fetched_bytes: player_bytes + import_bytes + check_bytes,
            player_bytes,
            import_bytes,
            check_bytes,
            served_bytes: read(&c.served),
            abandoned_bytes: read(&c.abandoned),
            api_requests: self.inner.line.requests(),
            file_requests: read(&c.file_requests),
            open_reads: self.inner.standing.lock().open.len(),
            waits: read(&c.waits),
            waited: Duration::from_nanos(read(&c.waited_ns)),
            failed_reads: read(&c.failed),
        }
    }
}
