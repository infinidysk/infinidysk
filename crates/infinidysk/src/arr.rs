//! Arr discovery (import policy §10.1): which SAB and qBittorrent download clients in each
//! enabled Arr instance point at this installation, and the categories they own. Owners hear
//! about finished jobs (§10.2), get stuck imports cleared (§10.3) and tell us about theirs
//! through webhooks (§10.4).

mod downloads;
#[cfg(test)]
pub(crate) mod fake;
mod protect;
#[cfg(test)]
mod protect_tests;
mod queue;
mod reconcile;
mod secrets;
#[cfg(test)]
mod torrent_tests;
mod webhook;

use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use infinidysk_arr::{self as arr, Arr, Profile, QbitClient, SabClient};
use infinidysk_core::ItemId;
use infinidysk_core::media::{self, Kind};
use infinidysk_db::{Change, Db, Item, ListingChange, now_ms};
use infinidysk_health::CategoryMatch;
use infinidysk_queue::Queue;
use infinidysk_queue::torrents::Torrents;
use serde::Serialize;
use tokio::sync::broadcast::error::{RecvError, TryRecvError};
use tokio::sync::{Notify, OnceCell, RwLock, broadcast, watch};
use utoipa::ToSchema;
use uuid::Uuid;

pub(crate) use infinidysk_db::{HELD_AS_MISSING as MISSING, HELD_FOR_UPGRADE as UPGRADE};
pub use queue::ArrQueueIssue;
pub use reconcile::{HeldFile, HeldReconcile};
pub use webhook::router;

use crate::config::ConfigStore;
use crate::rclone_rc::{Batch, RcClient};
use crate::{qbit, sab};

const EVERY: Duration = Duration::from_hours(1);
/// Finished jobs within this window share one refresh per Arr.
const COALESCE: Duration = Duration::from_secs(5);
const RETRY_MIN: Duration = Duration::from_mins(1);
const RETRY_MAX: Duration = Duration::from_mins(15);
/// First retry of a failed discovery; Arrs starting alongside us are often up by then.
const DISCOVER_RETRY_MIN: Duration = Duration::from_secs(15);
/// URL-base suffix that marks an Arr's test calls as our probe.
const MARKER: &str = "infinidysk-probe-";

/// Probes in flight, by nonce.
#[derive(Default)]
pub struct Probes(Mutex<HashMap<String, Arrival>>);

/// What a probe's calls proved so far.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Arrival {
    #[default]
    Nothing,
    /// They reached the SAB API with this installation's key.
    Sab,
    /// They logged in to the qBittorrent API as this torrent client.
    Torrents(Uuid),
}

/// A probe nonce, carried from the rewritten request path to the API it calls.
#[derive(Clone)]
pub struct Probe(pub String);

impl Probes {
    fn start(&self) -> Pending<'_> {
        let nonce = Uuid::new_v4().simple().to_string();
        self.lock().insert(nonce.clone(), Arrival::Nothing);
        Pending {
            probes: self,
            nonce,
        }
    }

    /// Records that a probe's call arrived with this installation's API key.
    pub fn arrived(&self, nonce: &str) {
        if let Some(seen) = self.lock().get_mut(nonce) {
            *seen = Arrival::Sab;
        }
    }

    /// Records that a probe logged in as torrent client `client`.
    pub fn logged_in(&self, nonce: &str, client: Uuid) {
        if let Some(seen) = self.lock().get_mut(nonce) {
            *seen = Arrival::Torrents(client);
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Arrival>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Removes its nonce when the probe ends, cancelled or not.
struct Pending<'a> {
    probes: &'a Probes,
    nonce: String,
}

impl Pending<'_> {
    fn marker(&self) -> String {
        format!("{MARKER}{}", self.nonce)
    }

    fn arrival(&self) -> Arrival {
        self.probes
            .lock()
            .get(&self.nonce)
            .copied()
            .unwrap_or_default()
    }
}

impl Drop for Pending<'_> {
    fn drop(&mut self) {
        self.probes.lock().remove(&self.nonce);
    }
}

/// The nonce of a probe call path, `…/infinidysk-probe-<nonce>/api`.
pub fn nonce(path: &str) -> Option<&str> {
    marked(path.strip_suffix("/api")?.rsplit('/').next()?)
}

/// The nonce of a probe call to the qBittorrent API,
/// `/qbittorrent/infinidysk-probe-<nonce>/api/v2/…`, and the path without it. Another base
/// would not work for the client's other calls either, so it proves nothing.
pub fn torrent_nonce(path: &str) -> Option<(&str, String)> {
    let rest = path.strip_prefix(qbit::BASE)?.strip_prefix('/')?;
    let (marker, call) = rest.split_once('/')?;
    call.starts_with("api/v2/")
        .then(|| Some((marked(marker)?, format!("{}/{call}", qbit::BASE))))?
}

fn marked(segment: &str) -> Option<&str> {
    let nonce = segment.strip_prefix(MARKER)?;
    (!nonce.is_empty() && nonce.bytes().all(|b| b.is_ascii_hexdigit())).then_some(nonce)
}

/// Whether a download client is this installation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum ArrBinding {
    /// Its API key is ours, or the Arr's test of it reached us with our key.
    Verified,
    /// Its key is masked and the Arr's test of it did not reach us with our key.
    Unverified,
    /// Its key is not ours.
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum MediaKind {
    Video,
    Audio,
    Book,
}

impl From<Kind> for MediaKind {
    fn from(kind: Kind) -> Self {
        match kind {
            Kind::Video => Self::Video,
            Kind::Audio => Self::Audio,
            Kind::Book => Self::Book,
        }
    }
}

/// What the rest of the app needs to know of an enabled download client.
#[derive(Clone)]
struct DiscoveredClient {
    name: String,
    /// The categories it downloads into, each with the media the Arr imports from it.
    categories: Vec<(String, &'static [Kind])>,
    /// A route of it sends no category.
    uncategorized: bool,
    binding: ArrBinding,
}

impl DiscoveredClient {
    fn new(client: SabClient, binding: ArrBinding) -> Self {
        Self {
            name: client.name,
            categories: client.categories,
            uncategorized: client.uncategorized,
            binding,
        }
    }
}

/// An enabled qBittorrent client of an Arr whose address is that of our API.
#[derive(Clone)]
struct DiscoveredTorrents {
    name: String,
    /// The categories it downloads into, each with the media the Arr imports from it. A route
    /// that sends none has an empty one.
    categories: Vec<(String, &'static [Kind])>,
    adds_stopped: bool,
    /// The torrent client of the settings it signs in as, once the Arr's test of it reached
    /// us.
    login: Option<Uuid>,
}

impl DiscoveredTorrents {
    fn new(client: QbitClient, login: Option<Uuid>, profile: Profile) -> Self {
        let mut categories = client.categories;
        if client.uncategorized {
            categories.push((String::new(), profile.media()));
        }
        Self {
            name: client.name,
            categories,
            adds_stopped: client.adds_stopped,
            login,
        }
    }

    /// The categories it sends, for people to read.
    fn named(&self) -> Vec<String> {
        let names = self.categories.iter().map(|(name, _)| name);
        names.filter(|name| !name.is_empty()).cloned().collect()
    }
}

/// What one look at an Arr found.
struct Found {
    version: String,
    sab: Vec<(SabClient, ArrBinding)>,
    torrents: Vec<(QbitClient, Option<Uuid>)>,
}

/// An Arr that signs in as a torrent client of the settings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TorrentUser {
    pub arr: Uuid,
    pub name: String,
    /// The name of its download client.
    pub client: String,
    pub categories: Vec<String>,
    pub adds_stopped: bool,
}

#[derive(Clone)]
struct Known {
    arr: Arr,
    sab_key: String,
    checked_at_ms: Option<i64>,
    /// A check fetched or is fetching newer clients that are not recorded yet, so
    /// `clients` may be outdated for remove unread downloads.
    checking: bool,
    version: Option<String>,
    error: Option<Arc<arr::Error>>,
    clients: Vec<DiscoveredClient>,
    torrents: Vec<DiscoveredTorrents>,
    webhook_url: Option<String>,
    webhook_error: Option<String>,
    delivery_at_ms: Option<i64>,
    delivery_error: Option<String>,
    queue_issues: Vec<ArrQueueIssue>,
    /// Whether the last queue read saw only part of the queue.
    queue_partial: bool,
    warnings: Vec<String>,
}

/// What discovery last found; secret-free.
#[derive(Serialize, ToSchema)]
pub struct ArrStatus {
    pub instances: Vec<ArrInstanceStatus>,
    /// Categories owned through verified clients, with what they import.
    pub categories: Vec<CategoryOwners>,
}

#[derive(Serialize, ToSchema)]
pub struct ArrInstanceStatus {
    pub id: Uuid,
    pub name: String,
    /// `None` until the first discovery finishes.
    pub checked_at_ms: Option<i64>,
    pub version: Option<String>,
    /// Why the last discovery failed; earlier findings stay listed while it is transient.
    pub error: Option<String>,
    pub clients: Vec<ArrClientStatus>,
    /// Its qBittorrent clients with the address of this installation.
    pub torrent_clients: Vec<ArrTorrentClientStatus>,
    /// Where our webhook on this Arr sends; `None` while it is not registered, such as
    /// when no download client of this Arr is this installation.
    pub webhook_url: Option<String>,
    /// Why registering the webhook failed.
    pub webhook_error: Option<String>,
    /// When a webhook delivery was last handled; `None` if never since the last change.
    pub delivery_at_ms: Option<i64>,
    /// Why the last delivery failed to apply.
    pub delivery_error: Option<String>,
    /// Downloads in its queue whose import only the user can settle, and whether the
    /// queue is too long to read in full.
    pub queue_issues: Vec<ArrQueueIssue>,
    /// Settings of this Arr that work against this app.
    pub warnings: Vec<String>,
}

#[derive(Serialize, ToSchema)]
pub struct ArrClientStatus {
    pub name: String,
    pub categories: Vec<String>,
    pub binding: ArrBinding,
}

#[derive(Serialize, ToSchema)]
pub struct ArrTorrentClientStatus {
    pub name: String,
    pub categories: Vec<String>,
    /// The torrent client of the settings it signs in as; `None` while no test of it has
    /// reached us with a known username and password.
    pub login: Option<Uuid>,
}

#[derive(Serialize, ToSchema)]
pub struct CategoryOwners {
    pub category: String,
    /// A download in this category must contain one of these.
    pub media: Vec<MediaKind>,
    pub instances: Vec<Uuid>,
}

pub struct Discovery {
    http: reqwest::Client,
    config: Arc<RwLock<ConfigStore>>,
    probes: Arc<Probes>,
    queue: Arc<Queue>,
    /// Hears which media each category's Arrs want from its torrent clients.
    torrents: Option<Arc<Torrents>>,
    known: Mutex<HashMap<Uuid, Known>>,
    /// Wakes the webhook worker.
    wake: Notify,
    /// Starts a discovery now.
    rediscover: Notify,
    install: OnceCell<String>,
    hook_secrets: secrets::HookSecrets,
    /// Keep a link scan and a webhook from publishing the same path out of order.
    link_lock: tokio::sync::Mutex<()>,
    /// Serializes updates of the held reconciliations.
    held_lock: tokio::sync::Mutex<()>,
    /// Whether a discovery pass has finished since start.
    discovered: watch::Sender<bool>,
    /// Instances a webhook asked the cleanup task to reconcile.
    reconcile_requests: Mutex<BTreeSet<Uuid>>,
    reconcile_wake: Notify,
    /// Series and movies of an instance whose reassigned files the webhook worker looks
    /// up, and when.
    rebinds: Mutex<HashMap<(Uuid, arr::library::Media), tokio::time::Instant>>,
    /// Torrent files whose import could not be confirmed yet, by instance and item.
    unproved: Mutex<HashMap<(Uuid, ItemId), webhook::Unproved>>,
    /// What a person can do about the holds that could not see the new file when they were last
    /// looked at.
    advised: Mutex<HashMap<Uuid, &'static str>>,
    /// Library paths Arrs imported from us since the library converter last looked, as
    /// the Arrs see them.
    pub imported: Mutex<Vec<String>>,
}

/// Runs everything the Arr integration does in the background until the future is
/// dropped: discovery, the refreshes owed to the Arrs, stored webhook deliveries and the
/// Arr queues. With `remote`, an external rclone mount forgets the changed listings
/// before an Arr hears of a finished job.
pub(crate) async fn run(
    discovery: Arc<Discovery>,
    instances: watch::Receiver<Vec<Arr>>,
    events: watch::Receiver<Vec<Arr>>,
    remote: Option<(RcClient, broadcast::Receiver<ListingChange>)>,
) {
    tokio::join!(
        discovery.run(instances),
        async {
            match remote {
                None => discovery.notify().await,
                Some((rc, listings)) => discovery.notify_remote(rc, listings).await,
            }
        },
        discovery.apply_events(events),
        discovery.manage_queues()
    );
}

impl Discovery {
    pub fn new(
        config: Arc<RwLock<ConfigStore>>,
        probes: Arc<Probes>,
        queue: Arc<Queue>,
    ) -> Result<Self, reqwest::Error> {
        Ok(Self {
            http: reqwest::Client::builder()
                .redirect(infinidysk_arr::redirects())
                // The S3 client turns on reqwest's HTTP/2; this one stays on HTTP/1.1.
                .http1_only()
                .timeout(Duration::from_secs(30))
                .build()?,
            config,
            probes,
            queue,
            torrents: None,
            known: Mutex::default(),
            wake: Notify::new(),
            rediscover: Notify::new(),
            install: OnceCell::new(),
            hook_secrets: secrets::HookSecrets::default(),
            link_lock: tokio::sync::Mutex::new(()),
            held_lock: tokio::sync::Mutex::default(),
            discovered: watch::channel(false).0,
            reconcile_requests: Mutex::default(),
            reconcile_wake: Notify::new(),
            rebinds: Mutex::default(),
            unproved: Mutex::default(),
            advised: Mutex::default(),
            imported: Mutex::default(),
        })
    }

    /// Reads what earlier runs learned about the Arrs. Until each was asked again, that says
    /// which of them can replace a file with a torrent.
    pub async fn restore(&self) {
        if let Err(error) = self.hook_secrets.restore(self.queue.db()).await {
            tracing::warn!(reason = %error, "reading the secrets of the Arr webhooks failed");
        }
    }

    /// Tells the torrent jobs what each category must contain.
    #[must_use]
    pub fn with_torrents(mut self, torrents: Arc<Torrents>) -> Self {
        self.torrents = Some(torrents);
        self
    }

    pub(crate) fn probes(&self) -> &Probes {
        &self.probes
    }

    pub const fn http(&self) -> &reqwest::Client {
        &self.http
    }

    /// Discovers at start, hourly, on request and whenever `instances` changes; a change
    /// cancels a discovery in progress. A pass where an Arr failed retries with backoff,
    /// so Arrs that start after us are found without a restart.
    pub async fn run(&self, mut instances: watch::Receiver<Vec<Arr>>) {
        let mut retry = Duration::ZERO;
        loop {
            let arrs = instances.borrow_and_update().clone();
            tokio::select! {
                ok = self.discover(&arrs) => {
                    retry = if ok {
                        Duration::ZERO
                    } else {
                        (retry * 2).clamp(DISCOVER_RETRY_MIN, RETRY_MAX)
                    };
                    tokio::select! {
                        changed = instances.changed() => if changed.is_err() { return },
                        () = self.rediscover.notified() => {}
                        () = tokio::time::sleep(if ok { EVERY } else { retry }) => {}
                    }
                },
                changed = instances.changed() => if changed.is_err() { return },
            }
        }
    }

    /// Asks for a discovery now, such as after an Arr came back online.
    pub fn rediscover(&self) {
        self.rediscover.notify_one();
    }

    /// One pass over `arrs`; `true` when every Arr answered and took our webhook.
    async fn discover(&self, arrs: &[Arr]) -> bool {
        let sab_key = self.config.read().await.settings().sab.api_key.0.clone();
        {
            // Removed instances go at once; changed ones start over.
            let mut known = self.lock();
            known.retain(|id, _| arrs.iter().any(|a| a.id == *id));
            for arr in arrs {
                if !known
                    .get(&arr.id)
                    .is_some_and(|k| k.arr == *arr && k.sab_key == sab_key)
                {
                    known.insert(
                        arr.id,
                        Known {
                            arr: arr.clone(),
                            sab_key: sab_key.clone(),
                            checked_at_ms: None,
                            checking: false,
                            version: None,
                            error: None,
                            clients: Vec::new(),
                            torrents: Vec::new(),
                            webhook_url: None,
                            webhook_error: None,
                            delivery_at_ms: None,
                            delivery_error: None,
                            queue_issues: Vec::new(),
                            queue_partial: false,
                            warnings: Vec::new(),
                        },
                    );
                }
            }
        }
        self.publish();
        let mut ok = true;
        let mut checked = Vec::new();
        for arr in arrs {
            // Cleanup waits from here: the Arr may route new categories before `record`.
            if let Some(k) = self.lock().get_mut(&arr.id) {
                k.checking = true;
            }
            let found = self.check(arr, &sab_key).await;
            let check_ok = found.is_ok();
            let hook = match &found {
                Ok(found) => Some(self.register(arr, found, &sab_key).await),
                Err(_) => None,
            };
            ok &= check_ok && !matches!(hook, Some(Err(_)));
            // Populate existing libraries on the first successful discovery,
            // even when today's cleanup ran before the upgrade.
            let first = check_ok
                && arr.profile.link_only()
                && self
                    .lock()
                    .get(&arr.id)
                    .is_some_and(|k| k.version.is_none());
            self.record(arr, found);
            if first {
                self.request_reconcile(arr.id);
            }
            if let (Some(hook), Some(k)) = (hook, self.lock().get_mut(&arr.id)) {
                (k.webhook_url, k.webhook_error) = match hook {
                    Ok(url) => (url, None),
                    Err(error) => (None, Some(error)),
                };
            }
            self.publish();
            if check_ok {
                checked.push(arr);
            }
        }
        self.attribute().await;
        self.discovered.send_replace(true);
        self.settle_all(&checked).await;
        // Optional warnings come last, so a slow Arr does not hold back readiness.
        for arr in checked {
            let warnings = self.warnings(arr).await;
            // A configuration replaced while its check ran keeps the new state.
            if let Some(k) = self.lock().get_mut(&arr.id)
                && k.arr == *arr
                && k.sab_key == sab_key
            {
                k.warnings = merge_warnings(&k.warnings, warnings);
            }
        }
        ok
    }

    /// Hands the queue and the torrent jobs what each owned category must contain. What an
    /// NZB must contain never depends on a torrent client.
    fn publish(&self) {
        let media = |owners: Owners| {
            owners
                .into_iter()
                .map(|(category, (media, _))| (category, media.into_iter().collect()))
                .collect()
        };
        let known: Vec<Known> = self.lock().values().cloned().collect();
        self.queue
            .update_rules(|r| r.owners = media(owners(&known)));
        if let Some(torrents) = &self.torrents {
            torrents.set_owners(media(torrent_owners(&known)));
        }
    }

    /// Names the Arr of the torrent jobs that came through a login before it was proved
    /// whose it is.
    async fn attribute(&self) {
        let logins: BTreeSet<Uuid> = self
            .lock()
            .values()
            .flat_map(|k| k.torrents.iter().filter_map(|c| c.login))
            .collect();
        for login in logins {
            let Some(arr) = self.arr_of(login) else {
                continue;
            };
            let _writing = self.queue.db().write_permit().await;
            if let Err(error) = self.queue.db().set_torrent_arr(login, arr).await {
                tracing::warn!(reason = %error, "could not record the Arr of torrent jobs");
            }
        }
    }

    /// The Arrs that sign in as torrent client `login`, by name.
    pub(crate) fn torrent_users(&self, login: Uuid) -> Vec<TorrentUser> {
        let mut users: Vec<TorrentUser> = self
            .lock()
            .values()
            .flat_map(|k| {
                let clients = k.torrents.iter().filter(|c| c.login == Some(login));
                clients.map(|c| TorrentUser {
                    arr: k.arr.id,
                    name: k.arr.name.clone(),
                    client: c.name.clone(),
                    categories: c.named(),
                    adds_stopped: c.adds_stopped,
                })
            })
            .collect();
        users.sort_by(|a, b| (&a.name, a.arr, &a.client).cmp(&(&b.name, b.arr, &b.client)));
        users
    }

    /// The one Arr that signs in as torrent client `login`; `None` when that is not proved,
    /// or there are several.
    pub(crate) fn arr_of(&self, login: Uuid) -> Option<Uuid> {
        let users: BTreeSet<Uuid> = self
            .torrent_users(login)
            .into_iter()
            .map(|user| user.arr)
            .collect();
        users.first().copied().filter(|_| users.len() == 1)
    }

    /// Whether an enabled Arr never shows which torrent client it signs in as, see
    /// [`arr::qbit_client`]. Its imports are found by their library links instead.
    pub(crate) fn has_unmatched(&self) -> bool {
        self.lock().values().any(|k| k.arr.profile.link_only())
    }

    /// Whether every enabled Arr was looked at since this app started.
    pub(crate) fn has_looked(&self) -> bool {
        *self.discovered.borrow()
    }

    /// Stores a discovery result; a transient failure keeps what was found before.
    fn record(&self, arr: &Arr, found: Result<Found, arr::Error>) {
        let (update, error) = match found {
            Ok(found) => {
                let clients = found
                    .sab
                    .into_iter()
                    .map(|(client, binding)| DiscoveredClient::new(client, binding))
                    .collect();
                let torrents = found
                    .torrents
                    .into_iter()
                    .map(|(client, login)| DiscoveredTorrents::new(client, login, arr.profile))
                    .collect();
                (Some((Some(found.version), clients, torrents)), None)
            }
            Err(error) => {
                tracing::warn!(arr = %arr.name, reason = %error, "Arr discovery failed");
                (
                    (!error.is_transient()).then(|| (None, Vec::new(), Vec::new())),
                    Some(Arc::new(error)),
                )
            }
        };
        if let Some(k) = self.lock().get_mut(&arr.id) {
            k.checked_at_ms = Some(now_ms());
            k.checking = false;
            if matches!(error.as_deref(), Some(arr::Error::Emulated(_))) {
                k.webhook_url = None;
                k.webhook_error = None;
                k.queue_issues.clear();
            }
            k.error = error;
            if let Some((version, clients, torrents)) = update {
                k.version = version;
                k.clients = clients;
                k.torrents = torrents;
            }
        }
    }

    async fn check(&self, arr: &Arr, sab_key: &str) -> Result<Found, arr::Error> {
        let version = arr::version(&self.http, arr).await?;
        let mut clients = Vec::new();
        let found = arr::download_clients(&self.http, arr).await?;
        for mut client in found.sab {
            if !client.enabled {
                continue;
            }
            let binding = match client.api_key.take() {
                Some(key) if sab::same(key.as_bytes(), sab_key.as_bytes()) => ArrBinding::Verified,
                Some(_) => ArrBinding::Other,
                None if arr.profile == Profile::Sportarr => ArrBinding::Unverified,
                None => self.probe(arr, client.id).await,
            };
            clients.push((client, binding));
        }
        let mut torrents = Vec::new();
        if !self
            .config
            .read()
            .await
            .settings()
            .torrents
            .clients
            .is_empty()
        {
            // At any other base it cannot be us, so somebody's real client is not tested.
            let ours = |c: &QbitClient| {
                let base = format!("/{}", c.url_base.trim_matches('/'));
                c.enabled && base.ends_with(qbit::BASE)
            };
            for client in found.qbit.into_iter().filter(ours) {
                // The Arr hides the stored password, so only its own test can show it.
                let login = match self.arrival(arr, client.id).await {
                    Arrival::Torrents(login) => Some(login),
                    Arrival::Nothing | Arrival::Sab => None,
                };
                torrents.push((client, login));
            }
        }
        Ok(Found {
            version,
            sab: clients,
            torrents,
        })
    }

    /// Settings of `arr` that work against us; read only, never changed. Each check
    /// reports `None` when its read failed, so that warning keeps its previous state.
    async fn warnings(&self, arr: &Arr) -> [(&'static str, Option<bool>); 2] {
        let audio_tags = match arr::writes_audio_tags(&self.http, arr).await {
            Ok(on) => Some(on),
            Err(error) => {
                tracing::debug!(arr = %arr.name, reason = %error, "reading the Arr's metadata settings failed");
                None
            }
        };
        let webhook = match arr::webhook::has_altmount_webhook(&self.http, arr).await {
            Ok(on) => Some(on),
            Err(error) => {
                tracing::debug!(arr = %arr.name, reason = %error, "reading the Arr's webhooks failed");
                None
            }
        };
        [
            (AUDIO_TAGS_WARNING, audio_tags),
            (ALTMOUNT_WEBHOOK_WARNING, webhook),
        ]
    }

    async fn probe(&self, arr: &Arr, id: i64) -> ArrBinding {
        match self.arrival(arr, id).await {
            Arrival::Sab => ArrBinding::Verified,
            Arrival::Nothing | Arrival::Torrents(_) => ArrBinding::Unverified,
        }
    }

    /// Has `arr` test its download client `id`; what of that reached us.
    async fn arrival(&self, arr: &Arr, id: i64) -> Arrival {
        let pending = self.probes.start();
        let sent = arr::probe(&self.http, arr, id, &pending.marker()).await;
        let arrival = pending.arrival();
        if let (Arrival::Nothing, Err(error)) = (arrival, sent) {
            tracing::debug!(arr = %arr.name, reason = %error, "download client probe failed");
        }
        arrival
    }

    /// Sends `RefreshMonitoredDownloads` to the Arrs owning categories with finished jobs,
    /// once per Arr per burst. What is pending lives in the database, so it survives
    /// restarts; failures retry with backoff and never hold up imports.
    pub async fn notify(&self) {
        let db = self.queue.db().clone();
        let mut changes = db.subscribe();
        let mut retry = Duration::ZERO;
        loop {
            tokio::time::sleep(COALESCE.max(retry)).await;
            // Finishes so far are covered by the read below.
            while !matches!(
                changes.try_recv(),
                Err(TryRecvError::Empty | TryRecvError::Closed)
            ) {}
            if self.refresh(&db).await {
                retry = Duration::ZERO;
                loop {
                    match changes.recv().await {
                        Ok(Change::History | Change::Torrents) | Err(RecvError::Lagged(_)) => break,
                        Ok(_) => {}
                        Err(RecvError::Closed) => return,
                    }
                }
            } else {
                retry = (retry * 2).clamp(RETRY_MIN, RETRY_MAX);
            }
        }
    }

    /// [`Self::notify`] for an installation with an external rclone mount: before an Arr
    /// hears of finished jobs, the mount forgets the directory listings that changed, so
    /// the Arr's import finds them. A failed forget never holds the Arr back.
    pub(crate) async fn notify_remote(
        &self,
        rc: RcClient,
        mut listings: broadcast::Receiver<ListingChange>,
    ) {
        use tokio::time::{Instant as Clock, MissedTickBehavior};
        let db = self.queue.db();
        let mut changes = db.subscribe();
        let mut tick = tokio::time::interval_at(Clock::now() + COALESCE, COALESCE);
        tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
        // Changes before start, or while the RC server was unreachable, are unknown.
        let (mut startup, mut missed, mut need_arr) = (true, false, true);
        let (mut next_arr, mut retry) = (Clock::now(), Duration::ZERO);
        loop {
            tick.tick().await;
            for index in 0..256 {
                match changes.try_recv() {
                    Ok(Change::History | Change::Torrents) | Err(TryRecvError::Lagged(_)) => {
                        need_arr = true;
                    }
                    Ok(_) => {}
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Closed) => return,
                }
                if index == 255 {
                    need_arr = true;
                }
            }
            let due = need_arr && Clock::now() >= next_arr;
            // Read before the drain below, which then holds the listing changes of every
            // job these refreshes cover; later jobs wait for the next round.
            let mut snapshot = None;
            if due {
                match db.announced_refreshes().await {
                    Ok(pending) => snapshot = Some(pending),
                    Err(error) => {
                        tracing::warn!(reason = %error, "reading pending Arr refreshes failed");
                    }
                }
            }
            let mut batch = Batch::default();
            for index in 0..32 {
                match listings.try_recv() {
                    Ok(event) => batch.record(event),
                    Err(TryRecvError::Lagged(_)) => batch.all(),
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Closed) => return,
                }
                if index == 31 {
                    batch.all();
                }
            }
            // A missed forget is retried with the next listing change, or once per Arr try.
            let arr_waits = snapshot.as_ref().is_some_and(|pending| !pending.is_empty());
            if std::mem::take(&mut startup) || (missed && (arr_waits || !batch.dirs().is_empty())) {
                batch.all();
            }
            if !batch.dirs().is_empty() {
                match rc.deliver(batch.dirs()).await {
                    Ok(()) => missed = false,
                    Err(reason) => {
                        if !missed {
                            tracing::warn!(
                                %reason,
                                "rclone mount may show stale entries until its directory cache expires"
                            );
                        }
                        missed = true;
                    }
                }
            }
            if due {
                let done = if let Some(pending) = snapshot {
                    let known: Vec<Known> = self.lock().values().cloned().collect();
                    self.send_pending(db, pending, known).await
                } else {
                    false
                };
                need_arr = !done;
                retry = if done {
                    Duration::ZERO
                } else {
                    (retry * 2).clamp(RETRY_MIN, RETRY_MAX)
                };
                next_arr = Clock::now() + retry;
            }
        }
    }

    /// One refresh round; `true` when nothing is left pending.
    async fn refresh(&self, db: &infinidysk_db::Db) -> bool {
        let pending = match db.pending_refreshes().await {
            Ok(pending) => pending,
            Err(error) => {
                tracing::warn!(reason = %error, "reading pending Arr refreshes failed");
                return false;
            }
        };
        if pending.is_empty() {
            return true;
        }
        let known: Vec<Known> = self.lock().values().cloned().collect();
        self.send_pending(db, pending, known).await
    }

    /// Tells the owners of `pending` categories; `true` when none is left.
    async fn send_pending(&self, db: &Db, pending: Vec<(String, i64)>, known: Vec<Known>) -> bool {
        if pending.is_empty() {
            return true;
        }
        // Until every instance was checked, a category without owners may still get one.
        let settled = known.iter().all(|k| k.checked_at_ms.is_some());
        // A finished job says nothing about its source, so an Arr hears of it whichever kind
        // of client it uses for the category.
        let mut owners = owners(&known);
        for (category, (_, ids)) in torrent_owners(&known) {
            owners.entry(category).or_default().1.extend(ids);
        }
        let mut sent: HashMap<Uuid, bool> = HashMap::new();
        let mut done = true;
        for (category, generation) in pending {
            let ids = owners.get(&category).map(|(_, ids)| ids.clone());
            if ids.is_none() && !settled {
                done = false;
                continue;
            }
            let mut told = true;
            for id in ids.unwrap_or_default() {
                let Some(k) = known.iter().find(|k| k.arr.id == id) else {
                    continue;
                };
                let ok = match sent.entry(id) {
                    Entry::Occupied(ok) => *ok.get(),
                    Entry::Vacant(slot) => {
                        let result = arr::refresh_downloads(&self.http, &k.arr).await;
                        if let Err(error) = &result {
                            tracing::warn!(arr = %k.arr.name, reason = %error, "Arr refresh failed");
                        }
                        *slot.insert(result.is_ok())
                    }
                };
                told &= ok;
            }
            if !told {
                done = false;
                continue;
            }
            let _writing = db.write_permit().await;
            if let Err(error) = db.refreshed(&category, generation).await {
                tracing::warn!(reason = %error, "recording an Arr refresh failed");
                done = false;
            }
        }
        done
    }

    pub fn status(&self) -> ArrStatus {
        let known: Vec<Known> = self.lock().values().cloned().collect();
        let mut instances: Vec<ArrInstanceStatus> = known
            .iter()
            .map(|k| ArrInstanceStatus {
                id: k.arr.id,
                name: k.arr.name.clone(),
                checked_at_ms: k.checked_at_ms,
                version: (k.arr.profile != Profile::HolyArrs)
                    .then(|| k.version.clone())
                    .flatten(),
                error: k.error.as_ref().map(ToString::to_string),
                clients: k
                    .clients
                    .iter()
                    .map(|c| ArrClientStatus {
                        name: c.name.clone(),
                        categories: c.categories.iter().map(|(c, _)| c.clone()).collect(),
                        binding: c.binding,
                    })
                    .collect(),
                torrent_clients: k
                    .torrents
                    .iter()
                    .map(|c| ArrTorrentClientStatus {
                        name: c.name.clone(),
                        categories: c.named(),
                        login: c.login,
                    })
                    .collect(),
                webhook_url: k.webhook_url.clone(),
                webhook_error: k.webhook_error.clone(),
                delivery_at_ms: k.delivery_at_ms,
                delivery_error: k.delivery_error.clone(),
                queue_issues: k.queue_issues.clone(),
                warnings: k.warnings.clone(),
            })
            .collect();
        instances.sort_by(|a, b| a.name.cmp(&b.name));
        ArrStatus {
            instances,
            categories: owners(&known)
                .into_iter()
                .map(|(category, (media, ids))| CategoryOwners {
                    category,
                    media: media.into_iter().map(MediaKind::from).collect(),
                    instances: ids.into_iter().collect(),
                })
                .collect(),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<Uuid, Known>> {
        self.known.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Only verified clients own a category. An incomplete discovery or a
    /// masked key cannot establish that a category is safe to delete from.
    pub(crate) fn owns_folder(&self, arr: &Arr, folder: &str) -> CategoryMatch {
        let Ok(config) = self.config.try_read() else {
            return CategoryMatch::Pending;
        };
        self.lock()
            .get(&arr.id)
            .map_or(CategoryMatch::Pending, |known| {
                known.owns_folder(arr, &config.settings().sab, folder)
            })
    }

    /// The lowercased category folders under `/content` that torrent clients of the Arrs use,
    /// verified or not.
    pub(crate) fn torrent_folders(&self) -> HashSet<String> {
        let mut folders = HashSet::new();
        for client in self.lock().values().flat_map(|k| &k.torrents) {
            let names = client.categories.iter().map(|(name, _)| name);
            folders.extend(names.map(|name| qbit::folder(name).to_lowercase()));
        }
        folders
    }

    /// The categories that download clients of `enabled` Arrs use when they are, or may
    /// be, this installation (verified or unverified), for remove unread downloads; an
    /// empty one for a route that sends none.
    /// `None` until each of `enabled` was checked without error with these settings and
    /// SAB key `key`, and while a check of one of them is not recorded yet. Makes no calls.
    pub(crate) fn unread_categories(&self, enabled: &[Arr], key: &str) -> Option<HashSet<String>> {
        unread_categories(&self.lock(), enabled, key)
    }
}

fn unread_categories(
    known: &HashMap<Uuid, Known>,
    enabled: &[Arr],
    key: &str,
) -> Option<HashSet<String>> {
    let mut categories = HashSet::new();
    for arr in enabled {
        let k = known.get(&arr.id)?;
        // `discovered` stays set across a change, so readiness is per instance.
        if k.arr != *arr
            || k.sab_key != key
            || k.checked_at_ms.is_none()
            || k.checking
            || k.error.is_some()
        {
            return None;
        }
        for client in k.clients.iter().filter(|c| c.binding != ArrBinding::Other) {
            categories.extend(client.categories.iter().map(|(c, _)| c.clone()));
            if client.uncategorized {
                categories.insert(String::new());
            }
        }
    }
    Some(categories)
}

impl Known {
    fn owns_folder(&self, arr: &Arr, sab: &crate::config::Sab, folder: &str) -> CategoryMatch {
        if self.arr != *arr
            || self.sab_key != sab.api_key.0
            || self.checking
            || self.checked_at_ms.is_none()
        {
            return CategoryMatch::Pending;
        }
        let folder = folder.to_lowercase();
        let categories = |binding| {
            let mut categories = Vec::new();
            for client in self.clients.iter().filter(|c| c.binding == binding) {
                categories.extend(client.categories.iter().map(|(name, _)| name.clone()));
                if client.uncategorized {
                    categories.push(String::new());
                }
            }
            categories
        };
        // SAB files `*` or no category under the manual category of the time. After
        // `manual_category` changes, older downloads sit in a folder we cannot name,
        // so any folder may be one (like `client_delete`).
        let matches = |categories: &[String]| {
            categories.iter().any(|c| c == "*" || c.trim().is_empty())
                || protected_folders(categories, &sab.manual_category).contains(&folder)
        };
        if matches(&categories(ArrBinding::Verified)) {
            return CategoryMatch::Owned;
        }
        match &self.error {
            None if matches(&categories(ArrBinding::Unverified)) => CategoryMatch::Failed(
                "cannot verify category ownership because the SAB API key is masked".into(),
            ),
            None => CategoryMatch::Other,
            Some(error) if error.is_transient() => CategoryMatch::Pending,
            Some(error) => CategoryMatch::Failed(error.to_string()),
        }
    }
}

/// The lowercased category folder names `categories` may use under `/content`: the
/// category as it is (1.x kept it) and as this version names the folder, plus
/// `uncategorized` for an empty one (the import from 1.x uses it). `*` and an empty
/// category also protect `manual`, where SAB puts NZBs sent with either.
pub(crate) fn protected_folders<'a>(
    categories: impl IntoIterator<Item = &'a String>,
    manual: &str,
) -> HashSet<String> {
    let mut folders = HashSet::new();
    let mut protect = |category: &str| {
        folders.insert(category.to_lowercase());
        let folder =
            infinidysk_queue::names::sanitize(category).unwrap_or_else(|| "default".to_owned());
        folders.insert(folder.to_lowercase());
        if category.trim().is_empty() {
            folders.insert("uncategorized".to_owned());
        }
    };
    for category in categories {
        protect(category);
        if category == "*" || category.trim().is_empty() {
            protect(manual);
        }
    }
    folders
}

/// Lowercased categories, with the media their Arrs import there and those Arrs.
type Owners = BTreeMap<String, (BTreeSet<Kind>, BTreeSet<Uuid>)>;

/// The categories of torrent clients whose login is known.
fn torrent_owners(known: &[Known]) -> Owners {
    let mut owners = Owners::new();
    for k in known {
        for client in k.torrents.iter().filter(|c| c.login.is_some()) {
            for (category, kinds) in &client.categories {
                let (media, ids) = owners.entry(category.to_lowercase()).or_default();
                media.extend(kinds.iter().copied());
                ids.insert(k.arr.id);
            }
        }
    }
    owners
}

/// The categories of verified SAB clients.
fn owners(known: &[Known]) -> Owners {
    let mut owners = Owners::new();
    for k in known {
        for client in k
            .clients
            .iter()
            .filter(|c| c.binding == ArrBinding::Verified)
        {
            for (category, kinds) in &client.categories {
                let (media, ids) = owners.entry(category.to_lowercase()).or_default();
                media.extend(kinds.iter().copied());
                ids.insert(k.arr.id);
            }
        }
    }
    owners
}

/// The item behind `path` in our tree, where an Arr imported from: the file itself, or
/// for a STRM handed off from it, the video it stands for (`<name>.<ext>.strm`, else
/// the one video in its folder with the same stem).
async fn item_at(db: &Db, path: &str) -> Result<Option<Item>, infinidysk_db::Error> {
    if let Some(item) = db.item_by_path(path).await? {
        return Ok(Some(item));
    }
    let Some(base) = path
        .len()
        .checked_sub(".strm".len())
        .filter(|&at| {
            path.get(at..)
                .is_some_and(|e| e.eq_ignore_ascii_case(".strm"))
        })
        .map(|at| &path[..at])
    else {
        return Ok(None);
    };
    if let Some(item) = db.item_by_path(base).await? {
        return Ok(Some(item));
    }
    let Some((dir, stem)) = base.rsplit_once('/') else {
        return Ok(None);
    };
    let Some(folder) = db.item_by_path(dir).await? else {
        return Ok(None);
    };
    let mut videos = db.children(folder.id).await?.into_iter().filter(|i| {
        media::is_video(&i.name)
            && i.name
                .rsplit_once('.')
                .is_some_and(|(s, _)| s.eq_ignore_ascii_case(stem))
    });
    Ok(match (videos.next(), videos.next()) {
        (Some(item), None) => Some(item),
        _ => None,
    })
}

/// Warning shown when a Lidarr writes tags into audio files.
const AUDIO_TAGS_WARNING: &str = "It writes metadata into audio files, which cannot change here. Set Write Metadata to Audio Files to Never in its metadata settings.";
/// Warning shown when an Arr still holds an enabled altmount webhook.
const ALTMOUNT_WEBHOOK_WARNING: &str = "An enabled altmount webhook (/api/arrs/webhook) is still configured. Remove or disable it in this Arr's Connect settings so it stops logging webhook errors.";

/// The warnings to show after one check: a check that read its setting decides its
/// warning, and a check whose read failed keeps what `previous` showed for it.
fn merge_warnings(previous: &[String], found: [(&'static str, Option<bool>); 2]) -> Vec<String> {
    found
        .into_iter()
        .filter(|(text, on)| on.unwrap_or_else(|| previous.iter().any(|p| p == text)))
        .map(|(text, _)| text.to_owned())
        .collect()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn a_failed_warning_read_keeps_only_its_own_previous_state() {
        let audio = AUDIO_TAGS_WARNING.to_owned();
        let webhook = ALTMOUNT_WEBHOOK_WARNING.to_owned();
        // First check: tags read, webhook read failed with nothing shown before.
        assert_eq!(
            merge_warnings(
                &[],
                [
                    (AUDIO_TAGS_WARNING, Some(true)),
                    (ALTMOUNT_WEBHOOK_WARNING, None)
                ]
            ),
            vec![audio.clone()]
        );
        // A failed tag read keeps the old tag warning; a read webhook decides its own.
        assert_eq!(
            merge_warnings(
                std::slice::from_ref(&audio),
                [
                    (AUDIO_TAGS_WARNING, None),
                    (ALTMOUNT_WEBHOOK_WARNING, Some(true))
                ]
            ),
            vec![audio.clone(), webhook.clone()]
        );
        assert_eq!(
            merge_warnings(
                &[audio, webhook.clone()],
                [
                    (AUDIO_TAGS_WARNING, Some(false)),
                    (ALTMOUNT_WEBHOOK_WARNING, None)
                ]
            ),
            vec![webhook]
        );
    }

    fn arr(profile: Profile) -> Arr {
        Arr {
            id: Uuid::new_v4(),
            name: "arr".to_owned(),
            profile,
            url: "http://arr".to_owned(),
            api_key: "arrkey".to_owned(),
        }
    }

    #[tokio::test]
    async fn bulk_arr_reads_outlast_the_default_timeout() {
        use axum::http::Uri;
        use axum::{Json, Router};
        use infinidysk_arr::{all_imports, inventory};
        use serde_json::json;
        use tokio::sync::{mpsc, oneshot};
        use tokio::time::{advance, pause, resume};

        let (reached, mut requests) = mpsc::channel(1);
        let api = Router::new().fallback(move |uri: Uri| {
            let reached = reached.clone();
            async move {
                let body = match uri.path() {
                    "/api" => return Json(json!({"current": "v5"})),
                    "/api/v5/history" => json!({"records": [{
                        "id": 1, "downloadId": "job",
                        "data": {"droppedPath": "/in/1.mkv", "importedPath": "/lib/1.mkv"}
                    }]}),
                    "/api/v3/system/status" => return Json(json!({"appName": "Radarr"})),
                    "/api/v3/movie" => return Json(json!([{"id": 2}])),
                    "/api/v3/moviefile" => json!([{"id": 8, "path": "/lib/8.mkv"}]),
                    _ => panic!("unexpected Arr request"),
                };
                let (release, wait) = oneshot::channel::<()>();
                reached.send(release).await.unwrap();
                let _ = wait.await;
                Json(body)
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, api).await.unwrap() });
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .build()
            .unwrap();
        let instance = |profile| Arr {
            url: url.clone(),
            api_key: "placeholder-arr".into(),
            ..arr(profile)
        };
        let reads = async {
            let imports = all_imports(&http, &instance(Profile::Sonarr))
                .await
                .unwrap();
            assert_eq!(imports[0].imported, "/lib/1.mkv");
            let files = inventory::files(&http, &instance(Profile::Radarr))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(files[0].id, 8);
        };
        tokio::pin!(reads);
        for seconds in [166, 45] {
            let release = tokio::select! {
                next = requests.recv() => next.unwrap(),
                () = &mut reads => panic!("the bulk request was skipped"),
            };
            pause();
            advance(Duration::from_secs(seconds)).await;
            resume();
            release.send(()).unwrap();
        }
        reads.await;
    }

    pub(super) fn known(arr: &Arr, key: &str, clients: &[(&str, ArrBinding)]) -> Known {
        Known {
            arr: arr.clone(),
            sab_key: key.to_owned(),
            checked_at_ms: Some(1),
            checking: false,
            version: None,
            error: None,
            clients: clients
                .iter()
                .map(|(category, binding)| DiscoveredClient {
                    name: "sab".to_owned(),
                    categories: vec![((*category).to_owned(), &[][..])],
                    uncategorized: false,
                    binding: *binding,
                })
                .collect(),
            torrents: Vec::new(),
            webhook_url: None,
            webhook_error: None,
            delivery_at_ms: None,
            delivery_error: None,
            queue_issues: Vec::new(),
            queue_partial: false,
            warnings: Vec::new(),
        }
    }

    #[test]
    fn sportarr_category_requires_a_current_verified_client() {
        let arr = arr(Profile::Sportarr);
        let sab = crate::config::Sab {
            manual_category: "manual".into(),
            ..Default::default()
        };
        let mut state = known(
            &arr,
            &sab.api_key.0,
            &[
                ("Sports", ArrBinding::Verified),
                ("separate", ArrBinding::Other),
                ("masked", ArrBinding::Unverified),
            ],
        );
        assert_eq!(
            state.owns_folder(&arr, &sab, "sports"),
            CategoryMatch::Owned
        );
        assert!(matches!(
            state.owns_folder(&arr, &sab, "masked"),
            CategoryMatch::Failed(_)
        ));
        for folder in ["separate", "unrelated", "manual"] {
            assert_eq!(state.owns_folder(&arr, &sab, folder), CategoryMatch::Other);
        }
        // A default category may have used an earlier manual folder of any name.
        let default = known(&arr, &sab.api_key.0, &[("*", ArrBinding::Verified)]);
        state.clients.extend(default.clients);
        for folder in ["manual", "old-manual", "unrelated"] {
            assert_eq!(state.owns_folder(&arr, &sab, folder), CategoryMatch::Owned);
        }
        state.clients[3].categories.clear();
        state.clients[3].uncategorized = true;
        for folder in ["manual", "old-manual"] {
            assert_eq!(state.owns_folder(&arr, &sab, folder), CategoryMatch::Owned);
        }
        // A masked key leaves the same folders uncertain instead of owned.
        state.clients[3].binding = ArrBinding::Unverified;
        for folder in ["manual", "old-manual", "unrelated"] {
            assert!(matches!(
                state.owns_folder(&arr, &sab, folder),
                CategoryMatch::Failed(_)
            ));
        }
        state.clients.truncate(3);
        state.checking = true;
        assert_eq!(
            state.owns_folder(&arr, &sab, "unrelated"),
            CategoryMatch::Pending
        );
        state.checking = false;
        state.error = Some(Arc::new(arr::Error::Rejected {
            status: reqwest::StatusCode::SERVICE_UNAVAILABLE,
            url: arr.url.clone(),
            reason: "offline".into(),
        }));
        assert_eq!(
            state.owns_folder(&arr, &sab, "sports"),
            CategoryMatch::Owned
        );
        assert_eq!(
            state.owns_folder(&arr, &sab, "unrelated"),
            CategoryMatch::Pending
        );
        let error = arr::Error::WrongApp {
            expected: "Sportarr",
            found: "Sonarr".into(),
        };
        let reason = error.to_string();
        state.clients.clear();
        state.error = Some(Arc::new(error));
        assert_eq!(
            state.owns_folder(&arr, &sab, "sports"),
            CategoryMatch::Failed(reason)
        );
        state.sab_key.push('x');
        assert_eq!(
            state.owns_folder(&arr, &sab, "sports"),
            CategoryMatch::Pending
        );
    }

    #[test]
    fn unread_ownership_is_scoped() {
        let mut map = HashMap::new();
        assert_eq!(
            unread_categories(&map, &[], "k"),
            Some(HashSet::new()),
            "no enabled Arr: ready and empty, even before any discovery"
        );

        let sonarr = arr(Profile::Sonarr);
        assert_eq!(
            unread_categories(&map, std::slice::from_ref(&sonarr), "k"),
            None
        );
        let mut fresh = known(&sonarr, "k", &[("TV", ArrBinding::Verified)]);
        fresh.checked_at_ms = None;
        map.insert(sonarr.id, fresh);
        assert_eq!(
            unread_categories(&map, std::slice::from_ref(&sonarr), "k"),
            None,
            "not checked since it changed"
        );
        map.insert(
            sonarr.id,
            known(
                &sonarr,
                "k",
                &[
                    ("TV", ArrBinding::Verified),
                    ("elsewhere", ArrBinding::Other),
                ],
            ),
        );
        let found = unread_categories(&map, std::slice::from_ref(&sonarr), "k").unwrap();
        assert_eq!(
            found,
            HashSet::from(["TV".to_owned()]),
            "other installs do not count"
        );
        if let Some(k) = map.get_mut(&sonarr.id) {
            k.checking = true;
        }
        assert_eq!(
            unread_categories(&map, std::slice::from_ref(&sonarr), "k"),
            None,
            "a check that is not recorded yet may have found new categories"
        );
        if let Some(k) = map.get_mut(&sonarr.id) {
            k.checking = false;
        }
        assert_eq!(
            unread_categories(&map, std::slice::from_ref(&sonarr), "new"),
            None,
            "a new SAB key needs a new check"
        );
        let changed = Arr {
            url: "http://moved".to_owned(),
            ..sonarr.clone()
        };
        assert_eq!(unread_categories(&map, &[changed], "k"), None);
        map.get_mut(&sonarr.id).unwrap().error = Some(Arc::new(arr::Error::Unexpected("down")));
        assert_eq!(
            unread_categories(&map, std::slice::from_ref(&sonarr), "k"),
            None
        );
        map.get_mut(&sonarr.id).unwrap().error = None;

        // An unverified client protects its own category, not unrelated ones.
        let sportarr = arr(Profile::Sportarr);
        map.insert(
            sportarr.id,
            known(&sportarr, "k", &[("sports", ArrBinding::Unverified)]),
        );
        let both = [sonarr, sportarr];
        let found = unread_categories(&map, &both, "k").unwrap();
        let folders = protected_folders(&found, "manual");
        assert!(folders.contains("sports") && folders.contains("tv"));
        assert!(!folders.contains("old-stuff"));
        assert!(
            !folders.contains("manual"),
            "the manual category is not used"
        );

        // A category the publisher renames protects the folder it lands in, and the
        // literal one 1.x may have kept; an empty one protects 1.x's folder for it.
        let odd = ["a:b".to_owned(), "a?b".to_owned(), String::new()];
        let folders = protected_folders(&odd, "Manual Grabs");
        for folder in [
            "a_b",
            "a:b",
            "a?b",
            "default",
            "uncategorized",
            "manual grabs",
        ] {
            assert!(folders.contains(folder), "{folder}");
        }

        // `*` sends downloads to the manual category, so it protects that folder.
        let folders = protected_folders(&["*".to_owned()], "Manual Grabs");
        assert!(folders.contains("manual grabs"));
    }

    /// Each route of a client, read from its raw fields, protects the folder SAB files
    /// it under; a blank one the manual category folder.
    #[test]
    fn blank_routes_protect_the_manual_folder() {
        let protected = |profile: Profile, fields: serde_json::Value| {
            let raw = serde_json::json!({
                "id": 1, "name": "sab", "implementation": "Sabnzbd", "enable": true,
                "fields": fields,
            });
            let client = infinidysk_arr::sab_client(&raw, profile).unwrap();
            let arr = arr(profile);
            let mut k = known(&arr, "k", &[]);
            k.clients = vec![DiscoveredClient::new(client, ArrBinding::Verified)];
            let map = HashMap::from([(arr.id, k)]);
            protected_folders(&unread_categories(&map, &[arr], "k").unwrap(), "manual")
        };
        let chaptarr = |audio: &str, ebook: &str, music: &str| {
            protected(
                Profile::Chaptarr,
                serde_json::json!([
                    { "name": "audiobookCategory", "value": audio },
                    { "name": "ebookCategory", "value": ebook },
                    { "name": "musicCategory", "value": music },
                ]),
            )
        };

        let sonarr = protected(
            Profile::Sonarr,
            serde_json::json!([{ "name": "tvCategory", "value": "" }]),
        );
        assert!(sonarr.contains("manual"), "blank Sonarr: {sonarr:?}");

        let blank = chaptarr("audio", "", "");
        assert!(
            blank.contains("audio") && blank.contains("manual"),
            "{blank:?}"
        );

        let shared = chaptarr("audio", "", "shared");
        assert!(
            shared.contains("audio") && shared.contains("shared"),
            "{shared:?}"
        );
        assert!(!shared.contains("manual"), "every route sends a category");
    }
}
