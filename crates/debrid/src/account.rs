//! The configured accounts and what can be asked of them.

use std::collections::HashMap;
use std::fmt;
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock};
use std::time::Duration;

use infinidysk_core::InfoHash;
use infinidysk_core::torrent::Source;
use reqwest::{Client, Url};
use serde::{Deserialize, Serialize};
use tokio::sync::{Semaphore, broadcast};
use uuid::Uuid;

use crate::api::Api;
use crate::error::{Error, Suspension};
use crate::gate::{Class, Gate, Limits, Urgency};
use crate::links::Links;
use crate::listing::is_last;
use crate::memory::Memory;
use crate::net::{Hosts, api_client};
use crate::reader::{Open, RangeReader, ReadEvents, ReadLimits, ReadMode};
use crate::remote::{
    Added, Cursor, FileRef, FileState, Lookup, Page, Profile, RemoteFileId, RemoteId, RemoteState,
};
use crate::{real_debrid, torbox};

/// File requests of one account at the same time.
const FILE_LIMITS: Limits = Limits {
    concurrent: 8,
    every: Duration::ZERO,
    burst: 0,
};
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

    const fn limits(self) -> Limits {
        match self {
            Self::TorBox => torbox::LIMITS,
            Self::RealDebrid => real_debrid::LIMITS,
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
    /// Accept file links to this machine, also without TLS.
    loopback: bool,
}

impl Default for Endpoints {
    fn default() -> Self {
        let official = |url: &str| url.parse().expect("the constant is a valid URL");
        Self {
            torbox: official(torbox::ORIGIN),
            real_debrid: official(real_debrid::ORIGIN),
            loopback: false,
        }
    }
}

impl Endpoints {
    /// Simulated services on this machine, for tests. Each URL ends with `/` and stands
    /// for the service's documented base address.
    #[must_use]
    pub const fn simulated(torbox: Url, real_debrid: Url) -> Self {
        Self {
            torbox,
            real_debrid,
            loopback: true,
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
    endpoints: Endpoints,
    pub(crate) memory: Arc<Memory>,
    window: AtomicU64,
    open: Arc<Semaphore>,
    suspensions: broadcast::Sender<Suspended>,
}

impl Common {
    /// The full read-ahead window of one open. 0 turns read-ahead off.
    pub(crate) fn window(&self) -> u64 {
        self.window.load(Ordering::Relaxed)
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
                endpoints,
                memory: Memory::new(limits.total),
                window: AtomicU64::new(limits.window),
                open: Arc::new(Semaphore::new(MAX_OPEN)),
                suspensions: broadcast::channel(SUSPENSIONS).0,
            }),
            accounts: RwLock::default(),
        })
    }

    #[must_use]
    pub fn get(&self, id: Uuid) -> Option<Account> {
        let accounts = self.accounts.read().unwrap_or_else(PoisonError::into_inner);
        accounts.get(&id).cloned()
    }

    /// Makes the accounts those of the settings. An unchanged one keeps running. One that
    /// is gone, disabled or has another token ends its readers at once.
    ///
    /// Enabling an account does not resume it, and neither does repeating its settings:
    /// call [`Account::resume`] once [`Account::profile`] shows the same user.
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
                    self.account(id, config.service, config.token)
                }
            };
            if !config.enabled {
                account.suspend(Suspension::Disabled);
            }
            kept.insert(id, account);
        }
        for removed in std::mem::replace(&mut *accounts, kept).into_values() {
            removed.suspend(Suspension::Removed);
        }
    }

    /// An account for a token that is not saved yet, to look at its profile. It is not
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

    fn account(&self, id: Uuid, service: Service, token: String) -> Account {
        let base = match service {
            Service::TorBox => &self.common.endpoints.torbox,
            Service::RealDebrid => &self.common.endpoints.real_debrid,
        };
        let gate = Gate::new(service.limits());
        let api = Api::new(self.common.http.clone(), base.clone(), token, gate);
        Account {
            inner: Arc::new(Inner {
                id,
                service,
                api,
                shared: Arc::clone(&self.common),
                hosts: Hosts::new(self.common.endpoints.loopback),
                files: Gate::new(FILE_LIMITS),
                links: Links::default(),
                readers: Mutex::default(),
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
    api: Api,
    pub(crate) shared: Arc<Common>,
    pub(crate) hosts: Hosts,
    /// Orders the requests to file hosts.
    pub(crate) files: Arc<Gate>,
    pub(crate) links: Links,
    readers: Mutex<Readers>,
    pub(crate) counters: Counters,
}

/// The suspension and the open readers change under one lock, so a reader that opens during
/// a suspension either ends with the others or never starts.
#[derive(Debug, Default)]
struct Readers {
    suspension: Option<Suspension>,
    open: HashMap<u64, Arc<Open>>,
    opened: u64,
}

#[derive(Debug, Default)]
pub(crate) struct Counters {
    pub(crate) fetched: AtomicU64,
    pub(crate) served: AtomicU64,
    pub(crate) abandoned: AtomicU64,
    pub(crate) file_requests: AtomicU64,
    pub(crate) waits: AtomicU64,
    pub(crate) waited_ms: AtomicU64,
}

/// What an account did since it was set up.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Usage {
    /// Bytes received from file hosts.
    pub fetched_bytes: u64,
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
}

impl Inner {
    pub(crate) const fn id(&self) -> Uuid {
        self.id
    }

    fn readers(&self) -> MutexGuard<'_, Readers> {
        self.readers.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn allowed(&self) -> Result<(), Error> {
        self.readers()
            .suspension
            .map_or(Ok(()), |why| Err(Error::Suspended(why)))
    }

    /// Runs `call` unless the account is suspended, and suspends it when the answer says
    /// that nothing will work any more.
    pub(crate) async fn run<T>(
        &self,
        call: impl Future<Output = Result<T, Error>>,
    ) -> Result<T, Error> {
        self.allowed()?;
        let result = call.await;
        self.note(&result);
        result
    }

    fn note<T>(&self, result: &Result<T, Error>) {
        match result {
            Err(Error::Unauthorized) => self.suspend(Suspension::Unauthorized, false),
            Err(Error::Plan(_)) => self.suspend(Suspension::Plan, false),
            _ => {}
        }
    }

    /// Ends every reader before it returns. A reason we found out never replaces one that
    /// is already there, such as the user's own switch.
    fn suspend(&self, why: Suspension, replace: bool) {
        let ended = {
            let mut readers = self.readers();
            let before = readers.suspension;
            if before == Some(why) || (before.is_some() && !replace) {
                return;
            }
            readers.suspension = Some(why);
            std::mem::take(&mut readers.open)
        };
        for open in ended.values() {
            open.suspend(self, why);
        }
        self.links.clear();
        self.hosts.close();
        // An error only means that nobody listens.
        let _ = self.shared.suspensions.send(Suspended {
            account: self.id,
            why,
        });
    }

    /// Forgets a reader that closes.
    pub(crate) fn closed(&self, id: u64) {
        self.readers().open.remove(&id);
    }

    /// Asks the service for a new link, once it proved that `file` is still the same.
    pub(crate) async fn service_link(
        &self,
        urgency: &Urgency,
        file: &FileRef,
    ) -> Result<Url, Error> {
        match self.service {
            Service::TorBox => torbox::link(&self.api, urgency, file).await,
            Service::RealDebrid => real_debrid::link(&self.api, urgency, file).await,
        }
    }
}

impl Account {
    fn is(&self, config: &AccountConfig) -> bool {
        self.inner.service == config.service && self.inner.api.token() == config.token
    }

    fn urgency(&self) -> Urgency {
        Urgency::new(self.class)
    }

    #[must_use]
    pub fn id(&self) -> Uuid {
        self.inner.id
    }

    #[must_use]
    pub fn service(&self) -> Service {
        self.inner.service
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
        let (api, urgency) = (&self.inner.api, self.urgency());
        let profile = match self.inner.service {
            Service::TorBox => torbox::profile(api, &urgency).await,
            Service::RealDebrid => real_debrid::profile(api, &urgency).await,
        };
        self.inner.note(&profile);
        profile
    }

    /// Everything the account holds of the torrent right now. Empty means that the whole
    /// list was read and does not have it.
    pub async fn find(&self, hash: InfoHash) -> Result<Vec<crate::Remote>, Error> {
        let (api, urgency) = (&self.inner.api, self.urgency());
        self.inner
            .run(async {
                match self.inner.service {
                    Service::TorBox => torbox::find(api, &urgency, hash).await,
                    Service::RealDebrid => real_debrid::find(api, &urgency, hash).await,
                }
            })
            .await
    }

    /// Adds a torrent, once. Without `downloads` the service never starts to fetch
    /// anything: the answer is [`Error::NotCached`] unless the content is there already.
    ///
    /// After [`Error::Timeout`], [`Error::Unavailable`] or [`Error::Malformed`] the torrent
    /// may have been added. The same goes for a call that is dropped before it answers. Call
    /// [`Self::find`] before trying again.
    pub async fn add(&self, source: &Source, downloads: bool) -> Result<Added, Error> {
        let (api, urgency) = (&self.inner.api, self.urgency());
        self.inner
            .run(async {
                match (self.inner.service, downloads) {
                    (Service::TorBox, _) => torbox::add(api, &urgency, source, downloads)
                        .await
                        .map(Added::Item),
                    (Service::RealDebrid, true) => real_debrid::add(api, &urgency, source)
                        .await
                        .map(Added::Item),
                    // The service has no add that promises not to download.
                    (Service::RealDebrid, false) => {
                        let hash = source.magnet().hash;
                        let mut held = real_debrid::find(api, &urgency, hash).await?;
                        held.retain(|r| r.state == RemoteState::Complete);
                        if held.is_empty() {
                            return Err(Error::NotCached);
                        }
                        Ok(Added::Existing(held))
                    }
                }
            })
            .await
    }

    /// Asks the service about one exact item. Never answers from memory.
    pub async fn remote(&self, id: &RemoteId) -> Result<Lookup, Error> {
        let (api, urgency) = (&self.inner.api, self.urgency());
        self.inner
            .run(async {
                match self.inner.service {
                    Service::TorBox => torbox::lookup(api, &urgency, id).await,
                    Service::RealDebrid => real_debrid::lookup(api, &urgency, id).await,
                }
            })
            .await
    }

    /// Asks whether the account can still serve this exact file, without making a delivery
    /// link or using traffic. Never answers from memory.
    ///
    /// It fails with [`Error::Changed`] when the item holds another file in its place.
    pub async fn check(&self, file: &FileRef) -> Result<FileState, Error> {
        let (api, urgency) = (&self.inner.api, self.urgency());
        self.inner
            .run(async {
                match self.inner.service {
                    Service::TorBox => torbox::check(api, &urgency, file).await,
                    Service::RealDebrid => real_debrid::check(api, &urgency, file).await,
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
        let (api, urgency) = (&self.inner.api, self.urgency());
        self.inner
            .run(async {
                match self.inner.service {
                    Service::TorBox => Ok(()),
                    Service::RealDebrid if !downloads => Err(Error::Refused(
                        "Selecting files would start a download, which is not allowed here."
                            .to_owned(),
                    )),
                    Service::RealDebrid => real_debrid::select(api, &urgency, id, files).await,
                }
            })
            .await
    }

    /// The next part of the account's list, from the start without a cursor. `TorBox` may
    /// answer with a list that is up to 10 minutes old, so only [`Self::remote`] can settle
    /// whether an item is there now.
    pub async fn page(&self, cursor: Option<Cursor>) -> Result<Page, Error> {
        let (api, urgency) = (&self.inner.api, self.urgency());
        let (offset, last) = cursor.map_or((0, None), |c| (c.offset, Some(c.last)));
        let (mut listed, total) = self
            .inner
            .run(async {
                match self.inner.service {
                    Service::TorBox => torbox::list(api, &urgency, offset, PAGE, true).await,
                    Service::RealDebrid => real_debrid::list(api, &urgency, offset, PAGE).await,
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
        let place = Arc::clone(&self.inner.shared.open).try_acquire_owned();
        let mut readers = self.inner.readers();
        if let Some(why) = readers.suspension {
            return Err(Error::Suspended(why));
        }
        let place = place.map_err(|_| {
            Error::Unavailable(format!(
                "{MAX_OPEN} files from debrid services are open already"
            ))
        })?;
        readers.opened += 1;
        let id = readers.opened;
        let open = Open::new(file.size, mode, self.class, &self.inner.shared.memory);
        readers.open.insert(id, Arc::clone(&open));
        drop(readers);
        let account = Arc::clone(&self.inner);
        Ok(RangeReader::new(account, id, open, file, events, place))
    }

    /// Ends every open reader before it returns, and refuses everything until
    /// [`Self::resume`].
    pub fn suspend(&self, why: Suspension) {
        self.inner.suspend(why, true);
    }

    /// Lets the account work again. Readers that ended stay ended.
    pub fn resume(&self) {
        self.inner.links.clear();
        self.inner.readers().suspension = None;
    }

    #[must_use]
    pub fn suspension(&self) -> Option<Suspension> {
        self.inner.readers().suspension
    }

    #[must_use]
    pub fn usage(&self) -> Usage {
        let c = &self.inner.counters;
        let read = |counter: &AtomicU64| counter.load(Ordering::Relaxed);
        Usage {
            fetched_bytes: read(&c.fetched),
            served_bytes: read(&c.served),
            abandoned_bytes: read(&c.abandoned),
            api_requests: self.inner.api.requests(),
            file_requests: read(&c.file_requests),
            open_reads: self.inner.readers().open.len(),
            waits: read(&c.waits),
            waited: Duration::from_millis(read(&c.waited_ms)),
        }
    }
}
