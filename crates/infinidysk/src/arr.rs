//! Arr discovery (import policy §10.1): which SAB download clients in each enabled Arr
//! instance point at this installation, and the categories they own. Owners hear about
//! finished jobs (§10.2), get stuck imports cleared (§10.3) and tell us about theirs
//! through webhooks (§10.4).

pub(crate) mod holyarrs;
mod queue;
mod reconcile;
mod webhook;

use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use infinidysk_arr::{self as arr, Arr, Profile, SabClient};
use infinidysk_core::media::{self, Kind};
use infinidysk_db::{Change, Db, Item, ListingChange, now_ms};
use infinidysk_health::CategoryMatch;
use infinidysk_queue::Queue;
use serde::Serialize;
use tokio::sync::broadcast::error::{RecvError, TryRecvError};
use tokio::sync::{
    Notify, OnceCell, OwnedRwLockReadGuard, RwLock, RwLockReadGuard, broadcast, watch,
};
use utoipa::ToSchema;
use uuid::Uuid;

pub use queue::ArrQueueIssue;
pub use reconcile::{HeldFile, HeldReconcile};
pub use webhook::router;

use crate::config::ConfigStore;
use crate::rclone_rc::{Batch, RcClient};
use crate::sab;

const EVERY: Duration = Duration::from_hours(1);
/// Finished jobs within this window share one refresh per Arr.
const COALESCE: Duration = Duration::from_secs(5);
const RETRY_MIN: Duration = Duration::from_mins(1);
const RETRY_MAX: Duration = Duration::from_mins(15);
/// First retry of a failed discovery; Arrs starting alongside us are often up by then.
const DISCOVER_RETRY_MIN: Duration = Duration::from_secs(15);
/// URL-base suffix that marks an Arr's test calls as our probe.
const MARKER: &str = "infinidysk-probe-";

/// Probes in flight: nonce → whether its calls arrived with a valid API key.
#[derive(Default)]
pub struct Probes(Mutex<HashMap<String, bool>>);

/// A probe nonce, carried from the rewritten request path to the SAB API.
#[derive(Clone)]
pub struct Probe(pub String);

impl Probes {
    fn start(&self) -> Pending<'_> {
        let nonce = Uuid::new_v4().simple().to_string();
        self.lock().insert(nonce.clone(), false);
        Pending {
            probes: self,
            nonce,
        }
    }

    /// Records that a probe's call arrived with this installation's API key.
    pub fn arrived(&self, nonce: &str) {
        if let Some(seen) = self.lock().get_mut(nonce) {
            *seen = true;
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, bool>> {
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

    fn arrived(&self) -> bool {
        self.probes.lock().get(&self.nonce) == Some(&true)
    }
}

impl Drop for Pending<'_> {
    fn drop(&mut self) {
        self.probes.lock().remove(&self.nonce);
    }
}

/// The nonce of a probe call path, `…/infinidysk-probe-<nonce>/api`.
pub fn nonce(path: &str) -> Option<&str> {
    let nonce = path
        .strip_suffix("/api")?
        .rsplit('/')
        .next()?
        .strip_prefix(MARKER)?;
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

#[derive(Clone)]
struct Known {
    arr: Arr,
    sab_key: String,
    checked_at_ms: Option<i64>,
    /// A check fetched or is fetching newer clients that are not recorded yet, so
    /// `clients` may be outdated for remove unread downloads.
    checking: bool,
    /// Successful status check, independent of access to download clients.
    identified: bool,
    mapping: Vec<crate::config::LibraryDir>,
    version: Option<String>,
    error: Option<Arc<arr::Error>>,
    clients: Vec<DiscoveredClient>,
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
pub struct CategoryOwners {
    pub category: String,
    /// A download in this category must contain one of these.
    pub media: Vec<MediaKind>,
    pub instances: Vec<Uuid>,
}

/// Only a running remove-unlinked job owns the set. Cancellation drops
/// the last strong reference, including on the early hold and dry-run exits.
pub(crate) type LinkScan = std::sync::Weak<Mutex<HashSet<infinidysk_core::ItemId>>>;

/// Hold the settings and discovery identity stable through a claim write.
/// Take these guards after network and filesystem reads.
struct ClaimWrite<'a> {
    _identity: RwLockReadGuard<'a, Uuid>,
    store: RwLockReadGuard<'a, ConfigStore>,
    arrs: Vec<Arr>,
}

pub struct Discovery {
    http: reqwest::Client,
    config: Arc<RwLock<ConfigStore>>,
    probes: Arc<Probes>,
    queue: Arc<Queue>,
    known: Mutex<HashMap<Uuid, Known>>,
    /// Readers keep identity and category checks stable through writes.
    /// Losing a verified identity invalidates existing conversion snapshots,
    /// even if the same endpoint is verified again before a worker resumes.
    /// Acquire after `link_lock` and before reading settings.
    pub(crate) identity: Arc<RwLock<Uuid>>,
    /// Wakes the webhook worker.
    wake: Notify,
    /// Starts a discovery now.
    rediscover: Notify,
    install: OnceCell<String>,
    /// Keep a link scan and a webhook from publishing the same path out of order.
    pub(crate) link_lock: tokio::sync::Mutex<LinkScan>,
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
            known: Mutex::default(),
            identity: Arc::default(),
            wake: Notify::new(),
            rediscover: Notify::new(),
            install: OnceCell::new(),
            link_lock: tokio::sync::Mutex::default(),
            held_lock: tokio::sync::Mutex::default(),
            discovered: watch::channel(false).0,
            reconcile_requests: Mutex::default(),
            reconcile_wake: Notify::new(),
            rebinds: Mutex::default(),
            imported: Mutex::default(),
        })
    }

    pub(crate) fn check_edit(
        &self,
        entry: &crate::config::ArrInstance,
        old: &crate::config::ArrInstance,
    ) -> Result<(), crate::config::Error> {
        entry.check_edit(old)?;
        if entry.api_key.0 == crate::config::MASK
            && entry.migration_from(old)
            && !self.lock().get(&old.id).is_some_and(|k| {
                k.arr == crate::app::to_arr(old)
                    && matches!(k.error.as_deref(), Some(arr::Error::Emulated))
            })
        {
            return Err(crate::config::Error::Invalid {
                path: "arr_instances".into(),
                message: "Verify the HolyArrs endpoint or enter its API key".into(),
            });
        }
        Ok(())
    }

    /// A pending identity still protects downloads but cannot authorize writes.
    pub(crate) fn eligible(&self, arr: &Arr) -> bool {
        !matches!(
            arr.profile,
            Profile::Sonarr | Profile::Radarr | Profile::HolyArrs
        ) || self
            .lock()
            .get(&arr.id)
            .is_some_and(|k| k.arr == *arr && k.identified && !k.checking)
    }

    /// A settings save may need a database write permit through cache pins.
    /// A worker with a permit or the link lock must retry instead of waiting.
    pub(crate) fn claim_settings(&self) -> Result<RwLockReadGuard<'_, ConfigStore>, String> {
        self.config
            .try_read()
            .map_err(|_| "settings are being saved".to_owned())
    }

    /// Keep both checks stable through a database commit or blocking unlink.
    /// A worker with a database permit cannot wait behind a settings save.
    pub(crate) fn deletion_guard(
        &self,
    ) -> Option<(
        OwnedRwLockReadGuard<Uuid>,
        OwnedRwLockReadGuard<ConfigStore>,
    )> {
        let identity = Arc::clone(&self.identity).try_read_owned().ok()?;
        let store = Arc::clone(&self.config).try_read_owned().ok()?;
        Some((identity, store))
    }

    async fn claim_write(
        &self,
        arr: &Arr,
        revision: Option<Uuid>,
    ) -> Result<ClaimWrite<'_>, String> {
        let identity = self.identity.read().await;
        let store = self.claim_settings()?;
        let arrs = crate::app::arr_instances(&store.settings().arr_instances);
        if revision.is_some_and(|r| r != store.revision())
            || !arrs.contains(arr)
            || !self.eligible(arr)
        {
            return Err("Arr settings or identity changed".into());
        }
        Ok(ClaimWrite {
            _identity: identity,
            store,
            arrs,
        })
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

    /// Each discovery pass publishes when its identity checks finish, even
    /// when the readiness flag was already true.
    pub(crate) fn subscribe_passes(&self) -> watch::Receiver<bool> {
        self.discovered.subscribe()
    }

    /// Asks for a discovery now, such as after an Arr came back online.
    pub fn rediscover(&self) {
        self.rediscover.notify_one();
    }

    /// One pass over `arrs`; `true` when every Arr answered and took our webhook.
    async fn discover(&self, arrs: &[Arr]) -> bool {
        let (sab_key, mapping) = {
            let store = self.config.read().await;
            let key = store.settings().sab.api_key.0.clone();
            let dirs = store.settings().imports.library_dirs.clone();
            drop(store);
            (key, dirs)
        };
        {
            // Removed instances go at once; changed ones start over.
            let _identity = self.identity.write().await;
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
                            identified: false,
                            mapping: Vec::new(),
                            version: None,
                            error: None,
                            clients: Vec::new(),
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
        // Pruning the last instance also releases its paused deliveries.
        self.wake.notify_one();
        let mut ok = true;
        let mut checked = Vec::new();
        for arr in arrs {
            // Cleanup waits from here: the Arr may route new categories before `record`.
            {
                let _identity = self.identity.write().await;
                if let Some(k) = self.lock().get_mut(&arr.id) {
                    k.checking = true;
                }
            }
            let found = self.check(arr, &sab_key).await;
            let check_ok = found.is_ok();
            let hook = match &found {
                Ok((_, clients)) => Some(self.register(arr, clients, &sab_key).await),
                Err(_) => None,
            };
            ok &= check_ok && !matches!(hook, Some(Err(_)));
            self.record(arr, found, &mapping).await;
            self.wake.notify_one();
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
        self.discovered.send_replace(true);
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

    /// Hands the queue what each owned category must contain.
    fn publish(&self) {
        let known: Vec<Known> = self.lock().values().cloned().collect();
        let owners = owners(&known)
            .into_iter()
            .map(|(category, (media, _))| (category, media.into_iter().collect()))
            .collect();
        self.queue.update_rules(|r| r.owners = owners);
    }

    /// Stores a discovery result; a transient failure keeps what was found before.
    async fn record(
        &self,
        arr: &Arr,
        found: Result<(String, Vec<(SabClient, ArrBinding)>), arr::Error>,
        mapping: &[crate::config::LibraryDir],
    ) {
        // Cancellation while waiting must leave the previous mapping intact.
        // Publish the new mapping and request its scan without another await.
        let _identity = self.identity.write().await;
        let (update, error) = match found {
            Ok((version, clients)) => {
                let clients = clients
                    .into_iter()
                    .map(|(client, binding)| DiscoveredClient::new(client, binding))
                    .collect();
                (Some((Some(version), clients)), None)
            }
            Err(error) => {
                tracing::warn!(arr = %arr.name, reason = %error, "Arr discovery failed");
                (
                    (!error.is_transient()).then(|| (None, Vec::new())),
                    Some(Arc::new(error)),
                )
            }
        };
        let mut scan = false;
        if let Some(k) = self.lock().get_mut(&arr.id) {
            k.checked_at_ms = Some(now_ms());
            k.checking = false;
            if matches!(error.as_deref(), Some(arr::Error::Emulated)) {
                k.warnings.clear();
                k.webhook_url = None;
                k.webhook_error = None;
                k.queue_issues.clear();
            }
            k.error = error;
            if let Some((version, clients)) = update {
                scan = version.is_some() && arr.profile.link_only() && k.version.is_none();
                if version.is_some() && arr.profile == Profile::HolyArrs && k.mapping != mapping {
                    mapping.clone_into(&mut k.mapping);
                    scan = true;
                }
                k.version = version;
                k.clients = clients;
            }
        }
        if scan {
            self.request_reconcile(arr.id);
        }
    }

    async fn check(
        &self,
        arr: &Arr,
        sab_key: &str,
    ) -> Result<(String, Vec<(SabClient, ArrBinding)>), arr::Error> {
        let status = arr::version(&self.http, arr).await;
        let mut identity = self.identity.write().await;
        if let Some(k) = self.lock().get_mut(&arr.id)
            && k.arr == *arr
            && k.sab_key == sab_key
        {
            // An outage is not evidence that the same endpoint changed identity.
            let identified = status.is_ok()
                || (k.identified && status.as_ref().is_err_and(arr::Error::is_transient));
            if k.identified && !identified {
                *identity = Uuid::new_v4();
            }
            k.identified = identified;
        }
        drop(identity);
        let version = status?;
        let mut clients = Vec::new();
        for mut client in arr::sab_clients(&self.http, arr).await? {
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
        Ok((version, clients))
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
        let pending = self.probes.start();
        let sent = arr::probe(&self.http, arr, id, &pending.marker()).await;
        if pending.arrived() {
            return ArrBinding::Verified;
        }
        if let Err(error) = sent {
            tracing::debug!(arr = %arr.name, reason = %error, "download client probe failed");
        }
        ArrBinding::Unverified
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
                        Ok(Change::History) | Err(RecvError::Lagged(_)) => break,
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
                    Ok(Change::History) | Err(TryRecvError::Lagged(_)) => need_arr = true,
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
                    let _writing = db.write_permit().await;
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
        let _writing = db.write_permit().await;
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
        let owners = owners(&known);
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
                if !self.eligible(&k.arr) {
                    told = false;
                    continue;
                }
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
            } else if let Err(error) = db.refreshed(&category, generation).await {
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
                version: if k.arr.profile == Profile::HolyArrs {
                    None
                } else {
                    k.version.clone()
                },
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

/// Lowercased categories of verified clients, with the media their Arrs import there.
fn owners(known: &[Known]) -> BTreeMap<String, (BTreeSet<Kind>, BTreeSet<Uuid>)> {
    let mut owners: BTreeMap<String, (BTreeSet<Kind>, BTreeSet<Uuid>)> = BTreeMap::new();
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

    pub(crate) async fn enable_sonarr(discovery: &Discovery, arr: &Arr) {
        let mut store = discovery.config.write().await;
        let mut settings = store.settings().clone();
        settings.arr_instances.push(crate::config::ArrInstance {
            id: arr.id,
            name: arr.name.clone(),
            profile: crate::config::ArrProfile::Sonarr,
            url: arr.url.clone(),
            api_key: crate::config::Secret(arr.api_key.clone()),
            enabled: true,
        });
        store.save(settings).await.unwrap();
        let verified = known(arr, &store.settings().sab.api_key.0, &[]);
        drop(store);
        discovery.lock().insert(arr.id, verified);
    }

    pub(super) fn known(arr: &Arr, key: &str, clients: &[(&str, ArrBinding)]) -> Known {
        Known {
            arr: arr.clone(),
            sab_key: key.to_owned(),
            checked_at_ms: Some(1),
            checking: false,
            identified: true,
            mapping: Vec::new(),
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
