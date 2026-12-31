//! Simulated `TorBox` and Real-Debrid services, each with the file host its links lead to.
//!
//! They follow the public API documents: the `OpenAPI` document of `TorBox` and the API page
//! of Real-Debrid, both as of December 2026. Nobody has compared them with the real
//! services. Comments say where a surprising choice comes from:
//!
//! - `Documented:` one of these documents asks for it.
//! - `Measured:` others published what they saw on real accounts between August and December
//!   2026, and the documents say less or something else.
//! - `MODEL:` a guess that needs a check on a real account.
//!
//! ```no_run
//! # async fn example() -> std::io::Result<()> {
//! use infinidysk_testkit::debrid::{ApiFault, Call, FakeDebrid, Pack, Supply, When};
//!
//! let service = FakeDebrid::torbox().await?;
//! let pack = Pack::season("placeholder-pack", 3, 20_000_000_000);
//! service.hold(&pack, Supply::Cached);
//! service.fault(Call::Add, When::Once, ApiFault::LostReply);
//! // Point a client at `service.url()` with `service.token()`, then:
//! assert_eq!(service.downloads_started(), Vec::<String>::new());
//! assert!(service.host().requests().iter().all(|request| !request.credentials));
//! # Ok(())
//! # }
//! ```
//!
//! - [`Pack`] makes torrents whose bytes anyone can check.
//! - [`FakeDebrid::hold`] says what the service can supply, [`FakeDebrid::shape`] how it
//!   misrepresents it.
//! - [`FakeDebrid::fault`] breaks API calls, [`FileHost::fault`] breaks file responses.
//! - [`FakeDebrid::advance`] skips time for downloads, links, caches and limits. File bytes
//!   always take real time, at the [`Speed`] a test sets.
//! - [`FakeDebrid::log`], [`FileHost::requests`] and the counters are the evidence. They
//!   hold no token, link, tracker or magnet. A [`Submission`] keeps what a client sent, but
//!   does not print it.
//!
//! A lost reply to an add only proves something when a second add would do harm and the
//! first one is hard to see: set [`RepeatAdd::NewItem`] and a [`Timings::appear`].
//! Otherwise a client that adds again without looking passes too.
//!
//! Known simplifications: one user logged in at a time, HTTP/1.1 only, and one server
//! behind all host names. An endpoint, parameter or filter that is documented but not
//! modelled answers 501.

mod account;
mod api;
mod bencode;
mod clock;
mod content;
mod faults;
mod host;
mod pace;
mod real_debrid;
mod serve;
mod torbox;

use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use axum::Router;
use rustls::ServerConfig;

pub use account::{ItemView, ListChange, Shape, Stage, Supply, Timings, Touch};
pub use api::{ApiRequest, Submission};
pub use content::{Pack, PackBuilder, PackFile};
pub use faults::{ApiFault, Call, HostFault, Target, When};
pub use host::{ETag, FileHost, HostOptions, HostRequest};
pub use pace::{Speed, Stall};

use crate::net::{LISTEN, TcpListener};
use account::Account;
use api::Api;
use clock::Clock;
use serve::Server;

/// Which service to simulate.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Service {
    TorBox,
    RealDebrid,
}

/// What an add does when the account has the hash already.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RepeatAdd {
    /// Returns the item that is there.
    SameItem,
    /// Makes a second item for the same hash.
    NewItem,
    /// Refuses, with `DUPLICATE_ITEM` or "Torrent already active".
    Refuse,
}

/// What an uncached add at `TorBox` does while all download slots are taken. Clients
/// recorded both.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WhenFull {
    /// Refuses with `ACTIVE_LIMIT`.
    Refuse,
    /// Puts the torrent in the queue, which starts it when a slot is free.
    Queue,
}

/// What Real-Debrid's `instantAvailability` says. Its page no longer shows the endpoint.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InstantAvailability {
    /// The documented error 37, "Disabled endpoint".
    Disabled,
    /// An empty list for every hash, cached or not.
    Empty,
}

/// How a simulated service is set up. Start from [`Options::torbox`] or
/// [`Options::real_debrid`] and change what a test needs.
#[derive(Clone, Debug)]
#[allow(clippy::struct_excessive_bools)] // Independent open questions, not a state machine.
pub struct Options {
    pub service: Service,
    /// Where the API and the file host listen. Port 0 picks a free one.
    pub api: SocketAddr,
    pub files: SocketAddr,
    /// Serves both over TLS.
    pub tls: Option<Arc<ServerConfig>>,
    pub token: String,
    pub user_id: u64,
    /// What happens to a torrent no test told the service about.
    pub unknown: Supply,
    pub timings: Timings,
    /// Downloads at once. Documented as a limit, but not its size.
    pub active_limit: usize,
    /// Measured: `TorBox` returns the same item, Real-Debrid makes a second one.
    pub repeat_add: RepeatAdd,
    pub when_full: WhenFull,
    /// Measured: `TorBox` names start with a folder, even for a single file. Real-Debrid's
    /// paths leave the top folder out.
    pub top_folder: bool,
    // MODEL: padding files are not listed.
    pub lists_padding: bool,
    /// Measured: `TorBox` answers 404 for an account without torrents. Documented: filters
    /// that match nothing give an empty list.
    pub empty_list_is_404: bool,
    /// Measured: Real-Debrid answers an empty page with 204 and no body, not with `[]`.
    pub empty_list_is_204: bool,
    /// Measured: Real-Debrid refuses with the error for a disabled endpoint.
    pub instant_availability: InstantAvailability,
    pub host: HostOptions,
}

impl Options {
    #[must_use]
    pub fn torbox() -> Self {
        Self::new(Service::TorBox)
    }

    #[must_use]
    pub fn real_debrid() -> Self {
        Self::new(Service::RealDebrid)
    }

    #[must_use]
    pub fn new(service: Service) -> Self {
        let torbox = service == Service::TorBox;
        let any = SocketAddr::new(IpAddr::V4(LISTEN), 0);
        let token = if torbox {
            "placeholder-torbox-token"
        } else {
            "placeholder-real-debrid-token"
        };
        let day = Duration::from_hours(24);
        Self {
            service,
            api: any,
            files: any,
            tls: None,
            token: token.to_owned(),
            user_id: 1,
            unknown: Supply::NoMetadata,
            timings: Timings {
                resolve: Duration::from_millis(200),
                queue: Duration::from_hours(if torbox { 3 } else { 0 }),
                finish: Duration::from_secs(if torbox { 10 } else { 30 }),
                give_up: if torbox {
                    Duration::MAX
                } else {
                    Duration::from_secs(318)
                },
                appear: Duration::from_millis(200),
                keep: if torbox { 30 * day } else { Duration::MAX },
            },
            active_limit: 10,
            repeat_add: if torbox {
                RepeatAdd::SameItem
            } else {
                RepeatAdd::NewItem
            },
            when_full: WhenFull::Queue,
            top_folder: torbox,
            lists_padding: false,
            empty_list_is_404: torbox,
            empty_list_is_204: !torbox,
            instant_availability: InstantAvailability::Disabled,
            host: HostOptions {
                names: vec!["127.0.0.1".to_owned()],
                etag: ETag::Missing,
                last_modified: false,
                // Measured: `TorBox` links still work after three hours and end within one
                // to five days. Real-Debrid's last 7 days.
                link_life: if torbox { day } else { 7 * day },
                cuts_expired: false,
                links_outlive_item: true,
                links_outlive_token: true,
                redirects: 0,
                // Measured for each host name, by requests and not by bytes. No such limit
                // was seen at Real-Debrid.
                requests_per_minute: torbox.then_some(300),
                lockout: Duration::from_mins(60),
                max_transfers: Some(if torbox { 20 } else { 32 }),
                speed: Speed::default(),
            },
        }
    }
}

/// A simulated debrid service with one account. It stops when dropped.
pub struct FakeDebrid {
    api: Arc<Api>,
    server: Server,
    host: FileHost,
}

impl FakeDebrid {
    /// A `TorBox` with the default options.
    pub async fn torbox() -> io::Result<Self> {
        Self::start(Options::torbox()).await
    }

    /// A Real-Debrid with the default options.
    pub async fn real_debrid() -> io::Result<Self> {
        Self::start(Options::real_debrid()).await
    }

    pub async fn start(options: Options) -> io::Result<Self> {
        let clock = Clock::start();
        let host = FileHost::start(
            TcpListener::bind(options.files).await?,
            &options,
            clock.clone(),
        )?;
        let account = Account::new(&options, Arc::clone(&host.shared));
        let listener = TcpListener::bind(options.api).await?;
        let tls = options.tls.clone();
        let api = Arc::new(Api {
            options,
            clock,
            account: Mutex::new(account),
            faults: faults::Script::default(),
            log: Mutex::default(),
            submissions: Mutex::default(),
            calls: Arc::default(),
            host: Arc::clone(&host.shared),
        });
        let app = Router::new()
            .fallback(api::serve)
            .with_state(Arc::clone(&api));
        let server = Server::start(listener, tls, app)?;
        Ok(Self { api, server, host })
    }

    #[must_use]
    pub fn service(&self) -> Service {
        self.api.options.service
    }

    /// The API's origin, such as `http://127.0.0.1:41234`. Paths are the documented ones:
    /// `/v1/api/…` at `TorBox` and `/rest/1.0/…` at Real-Debrid.
    #[must_use]
    pub fn url(&self) -> String {
        let scheme = if self.api.options.tls.is_some() {
            "https"
        } else {
            "http"
        };
        format!("{scheme}://{}", self.server.addr)
    }

    #[must_use]
    pub fn token(&self) -> String {
        self.api.account().token.clone()
    }

    #[must_use]
    pub const fn host(&self) -> &FileHost {
        &self.host
    }

    // --- What the service can supply

    /// Tells the service about a pack and what it can do with it. A later call replaces
    /// the supply for later adds: `Cached` and then `Download` is an eviction.
    pub fn hold(&self, pack: &Pack, supply: Supply) {
        self.api.account().hold(pack, supply);
    }

    /// Makes `checkcached` give this answer for the next hour, true or not.
    pub fn claim_cached(&self, pack: &Pack, cached: bool) {
        let now = self.api.clock.now();
        self.api
            .account()
            .cache_answers
            .insert(pack.hash().to_owned(), (now, cached));
    }

    /// Misrepresents a pack from now on, in items the account has and in later adds.
    ///
    /// # Panics
    /// If the service does not know the pack. Call [`hold`](Self::hold) first.
    pub fn shape(&self, pack: &Pack, shape: Shape) {
        let mut account = self.api.account();
        assert!(account.knows(pack.hash()), "hold the pack before its shape");
        account.shape(pack.hash(), shape);
    }

    // --- The user's own doings. `TorBox` may show them late, as it does every change.

    /// Puts an item in the account as the user would, in any stage. Returns its id.
    /// Changes to it through the API show up in [`touched`](Self::touched).
    pub fn users_item(&self, pack: &Pack, stage: Stage) -> String {
        self.add_users(pack, stage, None)
    }

    /// Like [`users_item`](Self::users_item), with only the files at these torrent indexes
    /// selected. Selections exist at Real-Debrid only.
    pub fn users_item_with(&self, pack: &Pack, stage: Stage, selected: &[u32]) -> String {
        self.add_users(pack, stage, Some(selected))
    }

    fn add_users(&self, pack: &Pack, stage: Stage, selected: Option<&[u32]>) -> String {
        let now = self.api.clock.now();
        self.api.account().add_users(pack, stage, selected, now)
    }

    /// Deletes an item as the user would, on the service's website.
    ///
    /// # Panics
    /// If there is no such item.
    pub fn remove_item(&self, id: &str) {
        assert!(self.api.account().remove(id), "no item {id}");
    }

    /// Leaves an item out of lists while its own page still shows it.
    pub fn hide_from_list(&self, id: &str, hidden: bool) {
        self.api.account().hide(id, hidden);
    }

    /// Throws away an item's files but keeps the item.
    pub fn expire_item(&self, id: &str) {
        self.api.account().expire(id);
    }

    /// Changes the account after `pages` more list pages.
    pub fn change_list_after(&self, pages: u32, change: ListChange) {
        self.api.account().user.list_change = Some((pages, change));
    }

    // --- The state of the account

    /// Rejects the token from now on.
    pub fn revoke_token(&self) {
        self.api.account().revoke_token();
    }

    /// Accepts `token` instead of the old one, for the user `user_id`. Another id is
    /// another person with their own items, plan and limits. The last user's state waits
    /// until they log in again. All methods here speak of the user who is logged in.
    pub fn log_in(&self, token: &str, user_id: u64) {
        self.api.account().log_in(token, user_id);
        let mut watched = self
            .host
            .shared
            .token
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        token.clone_into(&mut watched);
    }

    /// Ends or renews the paid plan.
    pub fn set_subscribed(&self, subscribed: bool) {
        self.api.account().user.subscribed = subscribed;
    }

    /// Uses up or resets the traffic allowance. `TorBox` then makes no new links (MODEL),
    /// and Real-Debrid's file host refuses with 503 (measured).
    pub fn set_quota_spent(&self, spent: bool) {
        self.api.account().set_quota_spent(spent);
    }

    /// Changes how many API requests a minute are allowed: 100 for each path at `TorBox`, 250
    /// in total at Real-Debrid.
    pub fn set_request_limit(&self, per_minute: usize) {
        self.api.account().user.request_limit = per_minute;
    }

    /// Skips time for everything but the speed of the file host.
    pub fn advance(&self, by: Duration) {
        self.api.clock.advance(by);
    }

    // --- Faults

    /// Breaks an API call for as long as `when` says.
    pub fn fault(&self, call: Call, when: When, fault: ApiFault) {
        self.api.faults.add(call, when, fault, self.api.clock.now());
    }

    /// Ends all API faults. [`FileHost::clear_faults`] ends the others.
    pub fn clear_faults(&self) {
        self.api.faults.clear();
    }

    // --- Evidence

    /// Every API request so far.
    #[must_use]
    pub fn log(&self) -> Vec<ApiRequest> {
        self.api
            .log
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// How often the API got this call.
    #[must_use]
    pub fn calls(&self, call: Call) -> usize {
        self.log().iter().filter(|entry| entry.call == call).count()
    }

    /// The most API calls that waited for a reply at once.
    #[must_use]
    pub fn peak_calls(&self) -> usize {
        self.api.calls.peak()
    }

    /// What clients sent to add torrents, whether the add worked or not.
    #[must_use]
    pub fn submissions(&self) -> Vec<Submission> {
        self.api
            .submissions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// The info hashes the service had to download because of a client, in order. A
    /// cached-only client keeps this empty.
    #[must_use]
    pub fn downloads_started(&self) -> Vec<String> {
        self.api.account().downloads_started.clone()
    }

    /// Ids of the items and queue entries clients created.
    #[must_use]
    pub fn created(&self) -> Vec<String> {
        self.api.account().created.clone()
    }

    /// Ids of the items and queue entries clients deleted, the user's included.
    #[must_use]
    pub fn deleted(&self) -> Vec<String> {
        self.api.account().deleted.clone()
    }

    /// Changes clients made to the user's own items. Should always be empty.
    #[must_use]
    pub fn touched(&self) -> Vec<Touch> {
        self.api.account().touched.clone()
    }

    /// The account's items, the ones hidden from lists included.
    #[must_use]
    pub fn items(&self) -> Vec<ItemView> {
        self.api.account().views(self.api.clock.now())
    }
}
