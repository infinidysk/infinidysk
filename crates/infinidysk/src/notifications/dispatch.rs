//! One bounded FIFO per enabled destination. A slow endpoint only delays its own work.
use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::{BuildHasher as _, RandomState};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock, TryLockError};
use std::time::Duration;

use infinidysk_db::now_ms;
use infinidysk_queue::service::ImportReport;
use reqwest::Url;
use serde::Serialize;
use tokio::sync::mpsc;
use tokio::time::{Instant, sleep, sleep_until};
use tokio_util::sync::CancellationToken;
use utoipa::ToSchema;
use uuid::Uuid;

use super::adapters::{Destination, Outcome, Resume};
use super::delivery::{Delivery, Detail, Notice, Summary};
use crate::config::{NotificationDestination, NotificationEvent as Event};

const CAPACITY: usize = 256;
const COLLECT: Duration = Duration::from_secs(30);
// Give a brief network outage time to clear before the final attempt.
const RETRIES: [Duration; 2] = [Duration::from_secs(2), Duration::from_mins(1)];
/// How long one notification may keep retrying. Service pacing is not capped by it.
const MAX_WAIT: Duration = Duration::from_mins(5);
const QUOTA_FALLBACK_PAUSE: Duration = Duration::from_hours(1);
/// Longest pause or pacing wait a service can ask for.
const MAX_QUOTA_PAUSE: Duration = Duration::from_hours(24 * 32);
/// Gates kept for identities no saved destination uses, from tests of drafts.
const GATES: usize = 64;
const BUSY: &str = "A notification to this destination is being sent. Try again in a moment.";
const LIMITED: &str = "The service asked to wait before the next notification. Try again later.";
const REJECTED: &str = "The service rejected these settings. Change them and test again.";

fn retry_delay(
    backoff: Duration,
    jitter: Duration,
    min_retry: Duration,
    after: Option<Duration>,
) -> Duration {
    (backoff.max(min_retry) + jitter).max(after.unwrap_or_default())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pause {
    UntilReconfigured,
    Until(Instant),
}

impl Pause {
    fn from_resume(resume: Resume, now: jiff::Timestamp, monotonic: Instant) -> Self {
        pause_duration(resume, now)
            .and_then(|wait| monotonic.checked_add(wait))
            .map_or(Self::UntilReconfigured, Self::Until)
    }
}

fn pause_duration(resume: Resume, now: jiff::Timestamp) -> Option<Duration> {
    match resume {
        Resume::OnChange | Resume::OnApplicationChange => None,
        Resume::After(duration) => Some(duration.min(MAX_QUOTA_PAUSE)),
        Resume::At(until) => {
            let remaining = until.as_millisecond().saturating_sub(now.as_millisecond());
            if remaining <= 0 {
                Some(QUOTA_FALLBACK_PAUSE)
            } else {
                let wait = Duration::from_millis(u64::try_from(remaining).unwrap_or(u64::MAX));
                Some(wait.min(MAX_QUOTA_PAUSE))
            }
        }
    }
}

/// Pacing and pauses a service asked for. Workers and tests aimed at the same
/// service identity share one gate, so neither path can bypass the other.
#[derive(Default)]
struct Gate {
    /// Held for one attempt, or while the worker waits out pacing.
    turn: tokio::sync::Mutex<()>,
    ready_at: Mutex<Option<Instant>>,
    /// The pause and the service's reason for it. Written only to set a pause, so
    /// producers can check it without waiting.
    paused: RwLock<Option<(Pause, &'static str)>>,
}

/// The pause still in force at `now`.
fn in_force(paused: Option<(Pause, &'static str)>, now: Instant) -> Option<(Pause, &'static str)> {
    paused.filter(|&(pause, _)| !matches!(pause, Pause::Until(until) if now >= until))
}

impl Gate {
    fn ready_at(&self) -> MutexGuard<'_, Option<Instant>> {
        self.ready_at.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn pause_at(&self, now: Instant) -> Option<(Pause, &'static str)> {
        in_force(
            *self.paused.read().unwrap_or_else(PoisonError::into_inner),
            now,
        )
    }

    /// The service's reason while a pause is in force.
    fn paused(&self) -> Option<&'static str> {
        self.pause_at(Instant::now()).map(|(_, reason)| reason)
    }

    /// Never waits. A pause being written counts as in force.
    fn admits(&self, now: Instant) -> bool {
        match self.paused.try_read() {
            Ok(paused) => in_force(*paused, now).is_none(),
            Err(TryLockError::Poisoned(paused)) => in_force(*paused.into_inner(), now).is_none(),
            Err(TryLockError::WouldBlock) => false,
        }
    }

    /// Why a test may not send now.
    fn refusal(&self) -> Option<&'static str> {
        let now = Instant::now();
        match self.pause_at(now) {
            Some((Pause::UntilReconfigured, _)) => Some(REJECTED),
            Some(_) => Some(LIMITED),
            None => self.ready_at().filter(|&at| at > now).map(|_| LIMITED),
        }
    }

    fn pause(&self, pause: Pause, reason: &'static str) {
        *self.paused.write().unwrap_or_else(PoisonError::into_inner) = Some((pause, reason));
    }
}

/// The gates one destination's sends pass. `service` holds the turn, the pacing and
/// timed pauses and application rejections shared by all recipients.
/// `credentials` holds pauses until reconfigured, which bind only the credentials
/// the service rejected. Both are one gate unless the two identities differ.
#[derive(Clone, Default)]
struct Gates {
    service: Arc<Gate>,
    credentials: Arc<Gate>,
}

impl Gates {
    fn paused(&self) -> Option<&'static str> {
        self.credentials.paused().or_else(|| self.service.paused())
    }

    fn refusal(&self) -> Option<&'static str> {
        self.credentials
            .refusal()
            .or_else(|| self.service.refusal())
    }

    /// Pushover can reject a user key while the application still works. A manual
    /// test can verify a repair on the service side. Never bypass application
    /// quotas, cooldowns or a deleted Discord webhook (which shares one gate).
    fn test_refusal(&self) -> Option<&'static str> {
        self.service.refusal()
    }

    fn record_test(&self, outcome: Outcome, min_retry: Duration) {
        self.record(outcome, min_retry);
        if matches!(outcome, Outcome::Accepted | Outcome::AcceptedWait { .. })
            && !Arc::ptr_eq(&self.credentials, &self.service)
        {
            *self
                .credentials
                .paused
                .write()
                .unwrap_or_else(PoisonError::into_inner) = None;
        }
    }

    /// For producers: never waits on a lock.
    fn admits(&self) -> bool {
        let now = Instant::now();
        self.credentials.admits(now) && self.service.admits(now)
    }

    /// Waits for the turn and any pacing. `None` when paused, or when the attempt
    /// could only start after `deadline`.
    async fn turn(&self, deadline: Option<Instant>) -> Option<tokio::sync::MutexGuard<'_, ()>> {
        // Another sender may hold the turn through a long cooldown.
        let turn = match deadline {
            Some(by) => tokio::time::timeout_at(by, self.service.turn.lock())
                .await
                .ok()?,
            None => self.service.turn.lock().await,
        };
        if self.paused().is_some() {
            return None;
        }
        // Only the turn holder records limits, so this cannot change while we wait.
        let ready_at = *self.service.ready_at();
        if let Some(at) = ready_at {
            if deadline.is_some_and(|d| at > d) {
                return None;
            }
            sleep_until(at).await;
        }
        deadline.is_none_or(|d| Instant::now() <= d).then_some(turn)
    }

    /// `min_retry` holds every sender after a temporary failure, tests included, even
    /// when the service named no delay.
    fn record(&self, outcome: Outcome, min_retry: Duration) {
        let now = Instant::now();
        let wait = match outcome {
            Outcome::AcceptedWait { after }
            | Outcome::Unconfirmed {
                after: Some(after), ..
            } => after,
            Outcome::Retry { after, .. } => after.unwrap_or_default().max(min_retry),
            Outcome::Paused {
                resume: Resume::OnChange,
                reason,
            } => return self.credentials.pause(Pause::UntilReconfigured, reason),
            Outcome::Paused { resume, reason } => {
                let pause = Pause::from_resume(resume, jiff::Timestamp::now(), now);
                return self.service.pause(pause, reason);
            }
            Outcome::Accepted | Outcome::Rejected { .. } | Outcome::Unconfirmed { .. } => return,
        };
        if wait.is_zero() {
            return;
        }
        // Do not hold a queue of stale alerts beyond the retry window.
        if wait > MAX_WAIT {
            return self.service.pause(
                Pause::from_resume(Resume::After(wait), jiff::Timestamp::now(), now),
                LIMITED,
            );
        }
        match now.checked_add(wait) {
            Some(at) => {
                let mut ready_at = self.service.ready_at();
                *ready_at = Some(ready_at.map_or(at, |ready| ready.max(at)));
            }
            None => self.service.pause(Pause::UntilReconfigured, LIMITED),
        }
    }
}

#[derive(Clone, Default, Serialize, ToSchema)]
pub(crate) struct DestinationStatus {
    id: Uuid,
    last_attempt_ms: Option<i64>,
    last_success_ms: Option<i64>,
    sending: bool,
    error: Option<&'static str>,
    paused_reason: Option<&'static str>,
    retry_at_ms: Option<i64>,
    dropped: u64,
}

#[derive(Serialize, ToSchema)]
pub(crate) struct NotificationStatus {
    dropped: u64,
    destinations: Vec<DestinationStatus>,
}

/// The normalized POST endpoint plus any credential or topic outside the URL.
/// Telegram and Pushover have no configurable URL and compare their full settings.
fn receiver(service: &Destination) -> Option<(Url, &str, &str)> {
    let (credential, topic) = match service {
        Destination::Discord { .. } | Destination::Slack { .. } => ("", ""),
        Destination::Gotify { token, .. } => (token.as_str(), ""),
        Destination::Ntfy { token, topic, .. } => (token.as_str(), topic.as_str()),
        Destination::Webhook { secret, .. } => (secret.as_str(), ""),
        Destination::Telegram { .. } | Destination::Pushover { .. } => return None,
    };
    Some((service.endpoint().ok()?, credential, topic))
}

fn same_receiver(a: &Destination, b: &Destination) -> bool {
    a == b
        || (a.kind() == b.kind() && receiver(a).is_some_and(|target| Some(target) == receiver(b)))
}

/// Whether `a` and `b` deliver the same way. The name is only a label, so a rename keeps
/// the route, its queued work and its delivery history; routes never read the name.
fn delivers_like(a: &NotificationDestination, b: &NotificationDestination) -> bool {
    let NotificationDestination {
        id,
        name: _,
        enabled,
        allow_private,
        events,
        service,
    } = a;
    *id == b.id
        && *enabled == b.enabled
        && *allow_private == b.allow_private
        && *events == b.events
        && *service == b.service
}

#[derive(Clone)]
struct Queued {
    event: Event,
    subject: Uuid,
    detail: Detail,
}

struct Route {
    settings: Arc<NotificationDestination>,
    tx: mpsc::Sender<Queued>,
    status: Arc<Progress>,
    retire: CancellationToken,
}

struct Progress {
    // An in-flight send can finish after a subscription edit. Its result belongs
    // to the same receiver, while a pending retry belongs only to this worker.
    last: Arc<Mutex<DestinationStatus>>,
    retry: Mutex<Option<i64>>,
    // Producers must not contend with the worker or a status request, even on overflow.
    // Shared with earlier workers for the same destination, which may still count the
    // work they retire after a replacement started.
    dropped: Arc<AtomicU64>,
    /// The part of `dropped` lost to a full queue.
    overflow: AtomicU64,
    /// Every destination's losses, shared with [`Notifications`].
    total: Arc<AtomicU64>,
    /// A pause shows whichever worker or test met it.
    gates: Gates,
}

impl Progress {
    fn new(id: Uuid, gates: Gates, total: Arc<AtomicU64>) -> Self {
        Self {
            last: Arc::new(Mutex::new(DestinationStatus {
                id,
                ..DestinationStatus::default()
            })),
            retry: Mutex::default(),
            dropped: Arc::default(),
            overflow: AtomicU64::new(0),
            total,
            gates,
        }
    }

    fn replacement(&self, gates: Gates, same_receiver: bool) -> Self {
        let mut next = Self::new(self.last().id, gates, Arc::clone(&self.total));
        next.dropped = Arc::clone(&self.dropped);
        if same_receiver {
            next.last = Arc::clone(&self.last);
        }
        next
    }

    fn set_retry(&self, at: Option<i64>) {
        *self.retry.lock().unwrap_or_else(PoisonError::into_inner) = at;
    }

    fn last(&self) -> MutexGuard<'_, DestinationStatus> {
        self.last.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn snapshot(&self) -> DestinationStatus {
        let mut status = self.last().clone();
        status.retry_at_ms = *self.retry.lock().unwrap_or_else(PoisonError::into_inner);
        status.dropped = self.dropped.load(Ordering::Relaxed);
        status.paused_reason = self.gates.paused();
        status
    }

    /// Counts events that will never be attempted.
    fn discard(&self, events: usize) {
        let events = u64::try_from(events).unwrap_or(u64::MAX);
        self.dropped.fetch_add(events, Ordering::Relaxed);
        self.total.fetch_add(events, Ordering::Relaxed);
    }
}

impl Drop for Route {
    fn drop(&mut self) {
        // An edit must not redirect queued messages or continue retries with old secrets.
        // The worker still finishes an attempt in flight, so the service's answer (a rate
        // limit or pause) reaches the shared gates, and counts what it will not send.
        self.retire.cancel();
    }
}

#[derive(Default)]
struct GateCache {
    gates: HashMap<u64, Arc<Gate>>,
    /// Identities of every saved destination, disabled ones included. Their limits
    /// must outlast any number of draft tests.
    configured: HashSet<u64>,
}

impl GateCache {
    /// Both draft tests and edits to saved destinations can leave unused gates.
    /// Keep configured identities and any gate that a sender still holds.
    fn trim_drafts(&mut self) {
        let Self { gates, configured } = self;
        let mut excess = gates
            .keys()
            .filter(|key| !configured.contains(*key))
            .count()
            .saturating_sub(GATES);
        // Prefer idle drafts without a limit. Only evict a live draft limit when
        // every spare gate has one, and only as many as needed to stay bounded.
        for limited in [false, true] {
            if excess == 0 {
                break;
            }
            gates.retain(|key, gate| {
                if excess == 0
                    || configured.contains(key)
                    || Arc::strong_count(gate) > 1
                    || (!limited && gate.refusal().is_some())
                {
                    return true;
                }
                excess -= 1;
                false
            });
        }
    }
}

pub(crate) struct Notifications {
    routes: RwLock<Vec<Route>>,
    delivery: Arc<Delivery>,
    gates: Mutex<GateCache>,
    keys: RandomState,
    dropped: Arc<AtomicU64>,
    cancel: CancellationToken,
}

impl Notifications {
    pub(crate) fn new(cancel: CancellationToken) -> Self {
        Self {
            routes: RwLock::default(),
            delivery: Arc::default(),
            gates: Mutex::default(),
            keys: RandomState::new(),
            dropped: Arc::default(),
            cancel,
        }
    }

    /// Keyed by what the service limits, so a rename keeps its limits and a corrected
    /// endpoint or secret starts fresh. Only keyed hashes of the settings are kept.
    fn gates(&self, service: &Destination) -> Gates {
        let (shared, own) = self.keys(service);
        let mut cache = self.gates.lock().unwrap_or_else(PoisonError::into_inner);
        let service = Arc::clone(cache.gates.entry(shared).or_default());
        let credentials = Arc::clone(cache.gates.entry(own).or_default());
        cache.trim_drafts();
        drop(cache);
        Gates {
            service,
            credentials,
        }
    }

    /// Hashes of what the service limits and of the credentials it can reject.
    /// Telegram paces a bot per chat, whatever the topic. Discord limits a webhook,
    /// whatever URL form or thread reaches it. Pushover counts its quota per
    /// application, but rejecting one user key leaves the others working.
    fn keys(&self, service: &Destination) -> (u64, u64) {
        match service {
            Destination::Telegram { token, chat_id, .. } => {
                let key = self.keys.hash_one(("telegram", token, chat_id));
                (key, key)
            }
            Destination::Pushover { token, user_key } => (
                self.keys.hash_one(("pushover", token)),
                self.keys.hash_one(("pushover-user", token, user_key)),
            ),
            _ => {
                let key = if let Some((mut endpoint, credential, topic)) = receiver(service) {
                    // Discord threads are distinct receivers but share one limit.
                    if matches!(service, Destination::Discord { .. }) {
                        endpoint.set_query(None);
                    }
                    self.keys
                        .hash_one((service.kind(), endpoint, credential, topic))
                } else {
                    // Unvalidated drafts have no usable endpoint.
                    self.keys
                        .hash_one(("service", serde_json::to_vec(service).unwrap_or_default()))
                };
                (key, key)
            }
        }
    }

    pub(crate) fn configure(&self, destinations: &[NotificationDestination]) {
        let configured = destinations
            .iter()
            .flat_map(|d| <[u64; 2]>::from(self.keys(&d.service)))
            .collect();
        {
            let mut cache = self.gates.lock().unwrap_or_else(PoisonError::into_inner);
            cache.configured = configured;
            cache.trim_drafts();
        }
        let active = || {
            destinations
                .iter()
                .filter(|d| d.enabled && !d.events.is_empty())
        };
        {
            let routes = self.routes.read().unwrap_or_else(PoisonError::into_inner);
            if active().count() == routes.len()
                && active().all(|d| routes.iter().any(|r| delivers_like(d, &r.settings)))
            {
                return;
            }
        }
        let mut routes = self.routes.write().unwrap_or_else(PoisonError::into_inner);
        // A rename keeps the worker, its queue and its history; any other change
        // retires it. The name never reaches a service.
        let mut retired = Vec::new();
        for route in std::mem::take(&mut *routes) {
            match active().find(|d| delivers_like(d, &route.settings)) {
                Some(d) => {
                    let mut route = route;
                    if d != route.settings.as_ref() {
                        route.settings = Arc::new(d.clone());
                    }
                    routes.push(route);
                }
                None => retired.push(route),
            }
        }
        for destination in active() {
            if routes.iter().any(|r| r.settings.id == destination.id) {
                continue;
            }
            let (tx, rx) = mpsc::channel(CAPACITY);
            let gates = self.gates(&destination.service);
            let status = Arc::new(
                match retired.iter().find(|r| r.settings.id == destination.id) {
                    Some(old) => old.status.replacement(
                        gates,
                        same_receiver(&old.settings.service, &destination.service),
                    ),
                    None => Progress::new(destination.id, gates, Arc::clone(&self.dropped)),
                },
            );
            let settings = Arc::new(destination.clone());
            let retire = CancellationToken::new();
            let worker = Worker {
                delivery: Arc::clone(&self.delivery),
                settings: Arc::clone(&settings),
                status: Arc::clone(&status),
                retire: retire.clone(),
            };
            let cancel = self.cancel.clone();
            tokio::spawn(async move {
                tokio::select! {
                    () = cancel.cancelled() => {}
                    () = worker.run(rx) => {}
                }
            });
            routes.push(Route {
                settings,
                tx,
                status,
                retire,
            });
        }
        // Cancel earlier workers before producers can see their replacements.
        drop(retired);
        drop(routes);
    }

    pub(super) fn tracks_providers(&self) -> bool {
        self.routes
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .any(|r| {
                r.settings.events.iter().any(|kind| {
                    matches!(kind, Event::ProviderUnavailable | Event::ProviderRecovered)
                })
            })
    }

    /// Called only for committed transitions. No network, task spawning or queue waits.
    pub(crate) fn emit_file(&self, event: Event, subject: Uuid, name: &str) {
        self.enqueue(&Queued {
            event,
            subject,
            detail: Detail::file(name),
        });
    }

    /// The same for files of one torrent that a debrid account serves: `name` is one of
    /// `files`.
    pub(crate) fn emit_hosted_file(
        &self,
        event: Event,
        subject: Uuid,
        name: &str,
        files: u64,
        service: &'static str,
    ) {
        self.enqueue(&Queued {
            event,
            subject,
            detail: Detail::hosted(name, files, service),
        });
    }

    pub(crate) fn emit_debrid_account(&self, event: Event, subject: Uuid, name: &str) {
        self.enqueue(&Queued {
            event,
            subject,
            detail: Detail::account(name),
        });
    }

    pub(super) fn emit_provider(&self, event: Event, subject: Uuid, name: &str) {
        self.enqueue(&Queued {
            event,
            subject,
            detail: Detail::provider(name),
        });
    }

    pub(crate) fn emit_import(&self, job: ImportReport<'_>) {
        let event = if job.result.is_ok() {
            Event::ImportCompleted
        } else {
            Event::ImportFailed
        };
        self.enqueue(&Queued {
            event,
            subject: job.id.0,
            detail: Detail::Import(job.into()),
        });
    }

    fn enqueue(&self, job: &Queued) {
        // A simultaneous settings replacement can briefly own the write lock.
        // Prefer a counted loss to delaying the producer or using old credentials.
        let Ok(routes) = self.routes.try_read() else {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            return;
        };
        for route in routes
            .iter()
            .filter(|r| r.settings.events.contains(&job.event))
        {
            // A pause may end before the worker reaches this event. It was emitted
            // during the pause, so it is lost now, not sent later.
            if !route.status.gates.admits() {
                route.status.discard(1);
            } else if route.tx.try_send(job.clone()).is_err() {
                route.status.overflow.fetch_add(1, Ordering::Relaxed);
                route.status.discard(1);
            }
        }
    }

    pub(crate) fn status(&self) -> NotificationStatus {
        let routes = self.routes.read().unwrap_or_else(PoisonError::into_inner);
        NotificationStatus {
            dropped: self.dropped.load(Ordering::Relaxed),
            destinations: routes.iter().map(|r| r.status.snapshot()).collect(),
        }
    }

    pub(crate) async fn test(
        &self,
        destination: &NotificationDestination,
    ) -> Result<(), &'static str> {
        let gates = self.gates(&destination.service);
        let Ok(_turn) = gates.service.turn.try_lock() else {
            return Err(gates.refusal().unwrap_or(BUSY));
        };
        if let Some(refusal) = gates.test_refusal() {
            return Err(refusal);
        }
        let outcome = tokio::select! {
            () = self.cancel.cancelled() => return Err("Notification delivery stopped."),
            outcome = self.delivery.test(destination) => outcome?,
        };
        gates.record_test(outcome, destination.service.min_retry());
        match outcome {
            Outcome::Accepted | Outcome::AcceptedWait { .. } => Ok(()),
            Outcome::Retry { reason, .. }
            | Outcome::Rejected { reason }
            | Outcome::Unconfirmed { reason, .. }
            | Outcome::Paused { reason, .. } => Err(reason),
        }
    }
}

struct Worker {
    delivery: Arc<Delivery>,
    settings: Arc<NotificationDestination>,
    status: Arc<Progress>,
    /// Cancelled when an edit replaces these settings.
    retire: CancellationToken,
}

/// Each outcome has its own deadline, set by the first job in the batch.
struct ImportBatch {
    jobs: HashSet<Uuid>,
    summary: Summary,
    flush_at: Instant,
}

impl ImportBatch {
    fn new() -> Self {
        Self {
            jobs: HashSet::new(),
            summary: Summary::default(),
            flush_at: Instant::now(),
        }
    }

    fn add(&mut self, job: Queued) {
        if self.jobs.is_empty() {
            self.flush_at = Instant::now() + COLLECT;
        }
        if self.jobs.insert(job.subject) {
            self.summary.add(job.detail);
        }
    }

    async fn ready(&self) {
        if self.jobs.len() < CAPACITY {
            sleep_until(self.flush_at).await;
        }
    }

    fn take(&mut self) -> Summary {
        self.jobs.clear();
        std::mem::take(&mut self.summary)
    }
}

/// Group consecutive health events already waiting for this receiver. Never wait
/// to fill a batch or combine opposite transitions.
fn batch(rx: &mut mpsc::Receiver<Queued>, pending: &mut Option<Queued>, first: Queued) -> Summary {
    let event = first.event;
    let mut summary = Summary::default();
    summary.add(first.detail);
    if matches!(event, Event::ActionNeeded | Event::HealthRecovered) {
        for _ in 1..CAPACITY {
            let Ok(next) = rx.try_recv() else { break };
            if next.event != event {
                *pending = Some(next);
                break;
            }
            summary.add(next.detail);
        }
    }
    summary
}

fn new_job(recent: &mut VecDeque<Uuid>, id: Uuid) -> bool {
    if recent.contains(&id) {
        return false;
    }
    if recent.len() == CAPACITY {
        recent.pop_front();
    }
    recent.push_back(id);
    true
}

impl Worker {
    async fn run(&self, rx: mpsc::Receiver<Queued>) {
        self.run_with(rx, |notice| {
            let delivery = Arc::clone(&self.delivery);
            let settings = Arc::clone(&self.settings);
            async move { delivery.attempt(&settings, &notice).await }
        })
        .await;
    }

    async fn run_with<F, Fut>(&self, mut rx: mpsc::Receiver<Queued>, attempt: F)
    where
        F: Fn(Arc<Notice>) -> Fut,
        Fut: Future<Output = Outcome>,
    {
        let gates = &self.status.gates;
        let mut failures = ImportBatch::new();
        let mut completions = ImportBatch::new();
        let mut recent = VecDeque::new();
        let mut pending = None;
        let mut reported = 0;
        let mut warn_after = Instant::now();
        loop {
            let (event, summary) = tokio::select! {
                biased;
                () = self.retire.cancelled() => {
                    rx.close();
                    let mut queued = failures.jobs.len() + completions.jobs.len()
                        + usize::from(pending.is_some());
                    while rx.try_recv().is_ok() {
                        queued += 1;
                    }
                    self.status.discard(queued);
                    return;
                }
                () = failures.ready(), if !failures.jobs.is_empty() => {
                    (Event::ImportFailed, failures.take())
                }
                () = completions.ready(), if !completions.jobs.is_empty() => {
                    (Event::ImportCompleted, completions.take())
                }
                msg = async {
                    match pending.take() {
                        Some(message) => Some(message),
                        None => rx.recv().await,
                    }
                } => {
                    let Some(job) = msg else { return };
                    let event = job.event;
                    // Another worker or a test may have paused these settings.
                    if gates.paused().is_some() {
                        self.status.discard(1);
                        continue;
                    }
                    // Each import result has an id of its own and is told once. Health and
                    // provider transitions can recur for the same id after a recovery.
                    let imports = match event {
                        Event::ImportFailed => Some(&mut failures),
                        Event::ImportCompleted => Some(&mut completions),
                        _ => None,
                    };
                    if let Some(imports) = imports {
                        if new_job(&mut recent, job.subject) {
                            imports.add(job);
                        }
                        continue;
                    }
                    (event, batch(&mut rx, &mut pending, job))
                }
            };
            let overflow = self.status.overflow.load(Ordering::Relaxed);
            if overflow > reported && Instant::now() >= warn_after {
                tracing::warn!(destination = %self.settings.id, dropped = overflow - reported, reason = "the destination queue filled up", "some notifications were dropped");
                reported = overflow;
                warn_after = Instant::now() + Duration::from_mins(1);
            }
            if !self.deliver_with(event, &summary, &attempt).await {
                self.status.discard(summary.count);
            }
            if gates.paused().is_some() {
                self.status
                    .discard(failures.take().count + completions.take().count);
            }
        }
    }

    /// `false` when a pause discarded the notification before its first attempt.
    async fn deliver_with<F, Fut>(&self, event: Event, summary: &Summary, attempt: &F) -> bool
    where
        F: Fn(Arc<Notice>) -> Fut,
        Fut: Future<Output = Outcome>,
    {
        let gates = &self.status.gates;
        let mut delays = RETRIES.into_iter();
        let min_retry = self.settings.service.min_retry();
        let mut first: Option<(Instant, Arc<Notice>)> = None;
        // ponytail: a fixed 0–255 ms offset spreads a small set of destinations.
        // Draw fresh jitter per retry if synchronized retries become a problem.
        let jitter = Duration::from_millis(u64::from(self.settings.id.as_bytes()[15]));
        loop {
            // The first attempt waits out any pacing. Retries keep within the budget.
            let retry_by = first.as_ref().map(|f| f.0);
            let Some(turn) = (tokio::select! {
                biased;
                () = self.retire.cancelled() => None,
                turn = gates.turn(retry_by) => turn,
            }) else {
                // Retired settings, a pause, or a later limit that would outlast the
                // retry budget. A first attempt that never started is counted as
                // dropped by the caller.
                self.status.set_retry(None);
                return first.is_some();
            };
            // Only mark a send once a slot is available. A retry can expire in
            // the Pushover queue even after passing the service cooldown.
            let slot = self.delivery.acquire_slot(&self.settings.service);
            let slot = async {
                tokio::select! {
                    biased;
                    () = self.retire.cancelled() => None,
                    permit = slot => Some(permit),
                }
            };
            let permit = if let Some(by) = retry_by {
                match tokio::time::timeout_at(by, slot).await {
                    Ok(Some(permit)) if Instant::now() <= by => permit,
                    Ok(None) => {
                        self.status.set_retry(None);
                        return true;
                    }
                    _ => {
                        self.status.set_retry(None);
                        tracing::warn!(destination = %self.settings.id, reason = "the retry window ended while waiting for a free connection", "notification delivery failed");
                        return true;
                    }
                }
            } else {
                let Some(permit) = slot.await else {
                    return false;
                };
                permit
            };
            if self.retire.is_cancelled() {
                self.status.set_retry(None);
                return first.is_some();
            }
            // Build the notice once the first turn and pacing are over, so its signed
            // timestamp and the retry budget start together. Retries reuse both.
            let (deadline, notice) = first.get_or_insert_with(|| {
                let deadline = Instant::now() + MAX_WAIT;
                (deadline, Arc::new(Notice::new(Some(event), summary)))
            });
            let deadline = *deadline;
            {
                let mut status = self.status.last();
                status.last_attempt_ms = Some(now_ms());
                status.sending = true;
            }
            self.status.set_retry(None);
            let result = attempt(Arc::clone(notice)).await;
            drop(permit);
            gates.record(result, min_retry);
            let (reason, retry, paused) = {
                let mut status = self.status.last();
                status.sending = false;
                let (reason, retry, paused) = match result {
                    Outcome::Accepted | Outcome::AcceptedWait { .. } => {
                        status.error = None;
                        status.last_success_ms = Some(now_ms());
                        return true;
                    }
                    // An unread receipt is never retried: the service may already
                    // have the notification.
                    Outcome::Rejected { reason } | Outcome::Unconfirmed { reason, .. } => {
                        (reason, None, false)
                    }
                    Outcome::Paused { reason, .. } => (reason, None, true),
                    Outcome::Retry { reason, after } => {
                        let remaining = deadline.saturating_duration_since(Instant::now());
                        let retry = delays
                            .next()
                            .map(|backoff| retry_delay(backoff, jitter, min_retry, after))
                            .filter(|&delay| delay <= remaining);
                        (reason, retry, false)
                    }
                };
                status.error = Some(reason);
                if let Some(delay) = retry {
                    self.status.set_retry(Some(
                        now_ms()
                            + i64::try_from(delay.as_millis()).expect("bounded to five minutes"),
                    ));
                }
                drop(status);
                (reason, retry, paused)
            };
            // Publish the result before another worker can take the turn.
            drop(turn);
            if paused {
                tracing::warn!(destination = %self.settings.id, reason, "notification delivery paused");
                return true;
            }
            let Some(delay) = retry else {
                tracing::warn!(destination = %self.settings.id, reason, "notification delivery failed");
                return true;
            };
            tokio::select! {
                biased;
                () = self.retire.cancelled() => {
                    self.status.set_retry(None);
                    return true;
                }
                () = sleep(delay) => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::notifications::adapters::Destination;
    use axum::Router;
    use axum::http::StatusCode;
    use axum::routing::post;
    use tokio::task::JoinHandle;
    use tokio::time::timeout;

    async fn serve(router: Router) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, router).await });
        url
    }

    fn queued(event: Event) -> Queued {
        Queued {
            event,
            subject: Uuid::new_v4(),
            detail: Detail::File("file.mkv".into()),
        }
    }

    fn imported<'a>(
        id: Uuid,
        name: &'a str,
        result: Result<usize, &'static str>,
    ) -> ImportReport<'a> {
        ImportReport {
            id: infinidysk_core::JobId(id),
            name,
            category: "tv",
            total_bytes: 1_200_000_000,
            result,
        }
    }

    fn hook(url: String) -> NotificationDestination {
        NotificationDestination {
            id: Uuid::new_v4(),
            name: "test".into(),
            enabled: true,
            allow_private: true,
            events: vec![Event::ActionNeeded, Event::ImportFailed],
            service: Destination::Webhook {
                url,
                secret: String::new(),
            },
        }
    }

    fn worker(settings: NotificationDestination) -> (Worker, Arc<Progress>) {
        let status = Arc::new(Progress::new(settings.id, Gates::default(), Arc::default()));
        let worker = Worker {
            delivery: Arc::default(),
            settings: Arc::new(settings),
            status: Arc::clone(&status),
            retire: CancellationToken::new(),
        };
        (worker, status)
    }

    /// Fails instead of hanging when a worker never returns. A paused clock jumps
    /// to the bound once every task is idle.
    async fn join(task: JoinHandle<()>) {
        timeout(Duration::from_hours(1), task)
            .await
            .expect("the worker finished")
            .expect("the worker did not panic");
    }

    /// Polls `done` until it holds. `false` when `bound` passes first.
    async fn wait_for(bound: Duration, done: impl Fn() -> bool) -> bool {
        timeout(bound, async {
            while !done() {
                sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .is_ok()
    }

    #[tokio::test]
    async fn stalled_destinations_do_not_delay_another_and_subscriptions_filter() {
        let (tx, mut received) = mpsc::channel(4);
        let (arrive, mut arrived) = mpsc::channel(4);
        let url = serve(
            Router::new()
                .route(
                    "/stall/{n}",
                    post(move || async move {
                        arrive.send(()).await.unwrap();
                        std::future::pending::<StatusCode>().await
                    }),
                )
                .route(
                    "/ok",
                    post(move |body: String| async move {
                        tx.send(body).await.unwrap();
                        StatusCode::NO_CONTENT
                    }),
                ),
        )
        .await;
        let app = Notifications::new(CancellationToken::new());
        let ok = hook(format!("{url}/ok"));
        let mut active: Vec<_> = (0..4)
            .map(|n| NotificationDestination {
                events: vec![Event::HealthRecovered],
                ..hook(format!("{url}/stall/{n}"))
            })
            .collect();
        active.push(ok.clone());
        app.configure(&active);
        app.emit_file(Event::HealthRecovered, Uuid::new_v4(), "file.mkv");
        for _ in 0..4 {
            timeout(Duration::from_secs(2), arrived.recv())
                .await
                .unwrap()
                .unwrap();
        }
        let id = Uuid::new_v4();
        app.emit_import(imported(id, "job", Ok(1)));
        app.emit_file(Event::ActionNeeded, id, "file.mkv");
        let raw = timeout(Duration::from_secs(2), received.recv())
            .await
            .unwrap()
            .unwrap();
        let body: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(body["event"], "health.action_needed");
        assert_eq!(body["message"], "file.mkv\nOpen Health for details.");
        assert_eq!(
            body["data"],
            serde_json::json!({"count": 1, "files": ["file.mkv"]})
        );
        assert!(!raw.contains(&id.to_string()));
        app.configure(std::slice::from_ref(&ok));
        assert_eq!(app.status().destinations.len(), 1);
        app.configure(&[]);
        assert!(app.status().destinations.is_empty());
    }

    #[tokio::test]
    async fn overflow_is_counted_and_disabling_discards_queued_work() {
        let app = Notifications::new(CancellationToken::new());
        let mut d = hook("http://127.0.0.1:1".into());
        app.configure(std::slice::from_ref(&d));
        // The current-thread runtime won't poll the worker until we yield.
        for _ in 0..=CAPACITY {
            app.emit_file(Event::ActionNeeded, Uuid::new_v4(), "file.mkv");
        }
        let status = app.status();
        assert_eq!(status.dropped, 1);
        assert_eq!(status.destinations[0].dropped, 1);
        // A rename keeps the route, its queued work and its history.
        d.name = "renamed".into();
        app.configure(std::slice::from_ref(&d));
        assert_eq!(app.status().destinations[0].dropped, 1);
        d.enabled = false;
        app.configure(&[d]);
        assert!(app.status().destinations.is_empty());
    }

    #[tokio::test]
    async fn a_rename_keeps_the_worker_and_its_collected_failures() {
        let (tx, mut received) = mpsc::channel(4);
        let url = serve(Router::new().route(
            "/",
            post(move |body: String| async move {
                tx.send(body).await.unwrap();
                StatusCode::OK
            }),
        ))
        .await;
        let app = Notifications::new(CancellationToken::new());
        let mut d = hook(url);
        app.configure(std::slice::from_ref(&d));
        tokio::time::pause();
        app.emit_import(imported(Uuid::new_v4(), "job", Err("Missing articles.")));
        tokio::task::yield_now().await;
        d.name = "renamed".into();
        app.configure(std::slice::from_ref(&d));
        tokio::time::advance(COLLECT).await;
        tokio::time::resume();
        let raw = timeout(Duration::from_secs(2), received.recv())
            .await
            .expect("the collected failure is still sent")
            .unwrap();
        let body: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(body["data"]["count"], 1);
        assert_eq!(app.status().dropped, 0);
        app.configure(&[]);
    }

    #[tokio::test(start_paused = true)]
    async fn an_edit_counts_retired_work_on_the_same_destination() {
        let app = Notifications::new(CancellationToken::new());
        let mut d = hook("http://127.0.0.1:1".into());
        d.events.push(Event::ImportCompleted);
        app.configure(std::slice::from_ref(&d));
        app.emit_import(imported(Uuid::new_v4(), "job", Ok(1)));
        app.emit_import(imported(Uuid::new_v4(), "job", Err("Missing articles.")));
        tokio::task::yield_now().await;
        // Both import outcomes are still waiting for delivery.
        d.events.push(Event::HealthRecovered);
        app.configure(std::slice::from_ref(&d));
        assert!(
            wait_for(Duration::from_secs(1), || app.status().dropped == 2).await,
            "both retired imports are counted"
        );
        let status = app.status();
        assert_eq!(status.destinations.len(), 1);
        assert_eq!(status.destinations[0].id, d.id);
        assert_eq!(status.destinations[0].dropped, 2);
        app.configure(&[]);
    }

    #[tokio::test]
    async fn an_edit_during_a_send_keeps_the_answer_of_that_send() {
        let (arrived, mut sending) = mpsc::channel(1);
        let release = Arc::new(tokio::sync::Notify::new());
        let answer = Arc::clone(&release);
        let url = serve(Router::new().route(
            "/",
            post(move || {
                let (arrived, answer) = (arrived.clone(), Arc::clone(&answer));
                async move {
                    arrived.send(()).await.unwrap();
                    answer.notified().await;
                    (StatusCode::TOO_MANY_REQUESTS, [("retry-after", "600")])
                }
            }),
        ))
        .await;
        let app = Notifications::new(CancellationToken::new());
        let mut d = hook(url);
        app.configure(std::slice::from_ref(&d));
        app.emit_file(Event::ActionNeeded, Uuid::new_v4(), "file.mkv");
        timeout(Duration::from_secs(2), sending.recv())
            .await
            .expect("the request reached the server");
        // The same service, other subscriptions: the worker is replaced mid-send.
        d.events.push(Event::ImportCompleted);
        app.configure(std::slice::from_ref(&d));
        assert!(app.status().destinations[0].sending);
        release.notify_one();
        assert!(
            wait_for(Duration::from_secs(5), || app.gates(&d.service).refusal()
                == Some(LIMITED))
            .await,
            "the retired worker recorded the service's cooldown"
        );
        app.configure(&[]);
    }

    #[tokio::test]
    async fn late_success_follows_subscriptions_but_not_a_new_receiver() {
        let app = Notifications::new(CancellationToken::new());
        let mut d = hook("http://127.0.0.1:1".into());
        app.configure(std::slice::from_ref(&d));
        let old = Arc::clone(&app.routes.read().unwrap()[0].status);
        old.last().sending = true;
        old.set_retry(Some(123));
        d.events.push(Event::ImportCompleted);
        app.configure(std::slice::from_ref(&d));
        assert!(app.status().destinations[0].sending);
        assert_eq!(app.status().destinations[0].retry_at_ms, None);
        old.last().sending = false;
        old.last().last_success_ms = Some(456);
        assert_eq!(app.status().destinations[0].last_success_ms, Some(456));
        d.service = hook("http://127.0.0.1:2".into()).service;
        app.configure(&[d]);
        assert_eq!(app.status().destinations[0].last_success_ms, None);
    }

    #[tokio::test]
    async fn discord_aliases_keep_late_results_only_for_the_same_thread() {
        let app = Notifications::new(CancellationToken::new());
        let discord = |url: &str| Destination::Discord { url: url.into() };
        let mut d = NotificationDestination {
            service: discord("https://discord.com/api/webhooks/1/tok?thread_id=9"),
            allow_private: false,
            ..hook(String::new())
        };
        app.configure(std::slice::from_ref(&d));
        let old = Arc::clone(&app.routes.read().unwrap()[0].status);
        old.last().sending = true;
        d.service = discord("https://discordapp.com/api/v10/webhooks/1/tok/?thread_id=9");
        app.configure(std::slice::from_ref(&d));
        assert!(app.status().destinations[0].sending);
        old.last().sending = false;
        old.last().last_success_ms = Some(456);
        assert_eq!(app.status().destinations[0].last_success_ms, Some(456));
        d.service = discord("https://discord.com/api/webhooks/1/tok?thread_id=10");
        app.configure(&[d]);
        assert_eq!(app.status().destinations[0].last_success_ms, None);
    }

    #[tokio::test]
    async fn health_transitions_pass_through_a_window_of_completed_imports() {
        let (tx, mut responses) = mpsc::channel(4);
        let url = serve(Router::new().route(
            "/",
            post(move |body: String| async move {
                tx.send(serde_json::from_str::<serde_json::Value>(&body).unwrap())
                    .await
                    .unwrap();
                StatusCode::NO_CONTENT
            }),
        ))
        .await;
        let app = Notifications::new(CancellationToken::new());
        let mut d = hook(url);
        d.events
            .extend([Event::HealthRecovered, Event::ImportCompleted]);
        app.configure(&[d]);
        let id = Uuid::new_v4();
        app.emit_import(imported(id, "job 1", Ok(2)));
        let names: Vec<_> = (1..=200).map(|n| format!("file-{n}.mkv")).collect();
        for name in &names {
            app.emit_file(Event::ActionNeeded, Uuid::new_v4(), name);
        }
        let recovered = format!(r"{}\part (2).mkv", "a".repeat(230));
        app.emit_file(Event::HealthRecovered, Uuid::new_v4(), &recovered);
        for (event, count) in [("health.action_needed", 200), ("health.recovered", 1)] {
            let body = timeout(Duration::from_secs(2), responses.recv())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(body["event"], event);
            assert_eq!(body["data"]["count"], count);
            if count > 1 {
                assert_eq!(body["data"]["files"], serde_json::json!(names));
                assert_eq!(
                    body["message"],
                    "200 files need attention. Open Health for details.\n• file-1.mkv\n• file-2.mkv\n• file-3.mkv\n… and 197 more"
                );
            } else {
                assert_eq!(body["data"]["files"], serde_json::json!([recovered]));
                assert_eq!(
                    body["message"],
                    format!("{recovered}\nThis file passed its health check.")
                );
            }
        }
        // Finish the HTTP response before advancing the clock past its timeout.
        assert!(
            wait_for(Duration::from_secs(2), || !app.status().destinations[0]
                .sending)
            .await
        );
        // A second completion after the health alerts joins the first window.
        tokio::time::pause();
        tokio::time::advance(COLLECT / 2).await;
        app.emit_import(imported(id, "job 1", Ok(2)));
        app.emit_import(imported(Uuid::new_v4(), "job 2", Ok(1)));
        tokio::task::yield_now().await;
        tokio::time::advance(COLLECT / 2).await;
        tokio::time::resume();
        let body = timeout(Duration::from_secs(2), responses.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(body["event"], "queue.import.completed");
        assert_eq!(
            body["data"],
            serde_json::json!({"count": 2, "imports": [
                {"name":"job 1", "category":"tv", "total_bytes":1_200_000_000, "files":2},
                {"name":"job 2", "category":"tv", "total_bytes":1_200_000_000, "files":1},
            ]})
        );
        assert_eq!(
            body["message"],
            "3 files imported from 2 downloads.\n• job 1 — tv · 1.2 GB · 2 files\n• job 2 — tv · 1.2 GB · 1 file"
        );
        assert_eq!(app.status().dropped, 0);
        app.configure(&[]);
    }

    #[tokio::test]
    async fn provider_alerts_include_the_sampled_name_on_outage_and_recovery() {
        use crate::notifications::{ProviderAlerts, providers::blocked_provider};

        let (tx, mut received) = mpsc::channel(2);
        let url = serve(Router::new().route(
            "/",
            post(
                move |axum::Json(body): axum::Json<serde_json::Value>| async move {
                    tx.send(body).await.unwrap();
                    StatusCode::NO_CONTENT
                },
            ),
        ))
        .await;
        let app = Notifications::new(CancellationToken::new());
        let mut d = hook(url);
        d.events = vec![Event::ProviderUnavailable, Event::ProviderRecovered];
        app.configure(&[d]);
        let mut alerts = ProviderAlerts::default();
        let mut provider = blocked_provider(Uuid::new_v4());
        let start = std::time::Instant::now();
        for minute in 0..=5 {
            alerts.sample(
                std::slice::from_ref(&provider),
                start + Duration::from_mins(minute),
                &app,
            );
        }
        provider.name = "Backup".into();
        provider.open_for = None;
        alerts.sample(&[provider], start + Duration::from_mins(6), &app);
        for (event, name, message) in [
            (
                "provider.unavailable",
                "Primary / EU",
                "Primary / EU has been unavailable for five minutes. Open the Usenet settings for details.",
            ),
            ("provider.recovered", "Backup", "Backup is available again."),
        ] {
            let body = timeout(Duration::from_secs(2), received.recv())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(body["event"], event);
            assert_eq!(body["message"], message);
            assert_eq!(
                body["data"],
                serde_json::json!({"count": 1, "provider": name})
            );
        }
        app.configure(&[]);
    }

    #[tokio::test]
    async fn failures_are_coalesced_by_job_and_retries_keep_the_same_body() {
        let (tx, mut received) = mpsc::channel(4);
        let url = serve(Router::new().route(
            "/",
            post(move |body: String| async move {
                tx.send(body).await.unwrap();
                StatusCode::SERVICE_UNAVAILABLE
            }),
        ))
        .await;
        let app = Notifications::new(CancellationToken::new());
        let d = hook(url);
        app.configure(std::slice::from_ref(&d));
        tokio::time::pause();
        let first = Uuid::new_v4();
        for (job, name) in [
            (first, "job 1"),
            (first, "job 1"),
            (Uuid::new_v4(), "job{{placeholder-password}}"),
            (Uuid::new_v4(), "job 2"),
            (Uuid::new_v4(), "job 3"),
            (Uuid::new_v4(), "job 4"),
        ] {
            app.emit_import(imported(job, name, Err("Missing articles.")));
        }
        tokio::task::yield_now().await;
        tokio::time::advance(COLLECT).await;
        tokio::time::resume();
        let raw = timeout(Duration::from_secs(2), received.recv())
            .await
            .unwrap()
            .unwrap();
        let body: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(body["event"], "queue.import.failed");
        assert_eq!(body["data"]["count"], 5);
        let imports = body["data"]["imports"].as_array().unwrap();
        assert_eq!(imports.len(), 5);
        assert_eq!(imports[4]["name"], "job 4");
        assert_eq!(imports[4]["reason"], "Missing articles.");
        assert!(imports[4].get("files").is_none());
        assert_eq!(
            body["message"],
            "5 imports failed.\n• job 1 — tv · 1.2 GB · Missing articles.\n• Unnamed import — tv · 1.2 GB · Missing articles.\n• job 2 — tv · 1.2 GB · Missing articles.\n… and 2 more"
        );
        assert!(!raw.contains("placeholder-password"));
        let retry = timeout(Duration::from_secs(5), received.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(raw, retry);
        assert!(app.status().destinations[0].error.is_some());
        app.configure(&[]);
    }

    fn pushover_destination() -> NotificationDestination {
        NotificationDestination {
            id: Uuid::from_bytes([0; 16]),
            name: "pushover".into(),
            enabled: true,
            allow_private: false,
            events: vec![Event::ActionNeeded, Event::ImportFailed],
            service: Destination::Pushover {
                token: "a".repeat(30),
                user_key: "u".repeat(30),
            },
        }
    }

    #[test]
    fn retry_delay_respects_pushover_five_second_minimum() {
        let min_retry = pushover_destination().service.min_retry();
        let jitter = Duration::from_millis(120);
        // Both 5xx and transport failures (after: None) wait at least 5 seconds on Pushover.
        assert_eq!(
            retry_delay(RETRIES[0], jitter, min_retry, None),
            Duration::from_millis(5_120)
        );
        assert_eq!(
            retry_delay(RETRIES[0], jitter, min_retry, Some(Duration::from_secs(3))),
            Duration::from_millis(5_120)
        );
        assert_eq!(
            retry_delay(RETRIES[0], jitter, min_retry, Some(Duration::from_secs(30))),
            Duration::from_secs(30)
        );
        assert_eq!(
            retry_delay(RETRIES[1], jitter, min_retry, None),
            Duration::from_millis(60_120)
        );
        assert_eq!(
            retry_delay(RETRIES[0], jitter, Duration::ZERO, None),
            Duration::from_millis(2_120)
        );
    }

    #[test]
    fn pause_duration_handles_reset_timestamps_and_bounds() {
        let now = jiff::Timestamp::from_second(1_700_000_000).expect("valid timestamp");
        assert_eq!(pause_duration(Resume::OnChange, now), None);
        assert_eq!(
            pause_duration(Resume::After(Duration::from_mins(10)), now),
            Some(Duration::from_mins(10))
        );
        let soon = jiff::Timestamp::from_second(1_700_000_600).expect("valid timestamp");
        assert_eq!(
            pause_duration(Resume::At(soon), now),
            Some(Duration::from_secs(600))
        );
        let past = jiff::Timestamp::from_second(1_699_999_000).expect("valid timestamp");
        assert_eq!(
            pause_duration(Resume::At(past), now),
            Some(QUOTA_FALLBACK_PAUSE)
        );
        let far = jiff::Timestamp::from_second(2_000_000_000).expect("valid timestamp");
        assert_eq!(pause_duration(Resume::At(far), now), Some(MAX_QUOTA_PAUSE));
        // Unrepresentable waits hold the destination instead of panicking.
        let gates = Gates::default();
        gates.record(
            Outcome::AcceptedWait {
                after: Duration::MAX,
            },
            Duration::ZERO,
        );
        assert_eq!(gates.refusal(), Some(LIMITED));
    }

    #[tokio::test(start_paused = true)]
    async fn an_unconfirmed_delivery_is_reported_and_never_retried() {
        const REASON: &str = "the service accepted the request, but its reply could not be read; \
                              the notification may have been delivered";
        let (worker, status) = worker(pushover_destination());
        let (tx, rx) = mpsc::channel(8);
        let calls = Arc::new(AtomicU64::new(0));
        let attempt_calls = Arc::clone(&calls);
        let task = tokio::spawn(async move {
            worker
                .run_with(rx, move |_notice| {
                    attempt_calls.fetch_add(1, Ordering::SeqCst);
                    std::future::ready(Outcome::Unconfirmed {
                        reason: REASON,
                        after: Some(Duration::from_secs(7)),
                    })
                })
                .await;
        });
        tx.send(queued(Event::ActionNeeded)).await.unwrap();
        // The worker finishes its queue, retries included, before it stops. The
        // paused clock skips every retry wait and the five-minute deadline.
        drop(tx);
        join(task).await;
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "a retry could deliver twice"
        );
        let snapshot = status.snapshot();
        assert_eq!(snapshot.error, Some(REASON));
        assert_eq!(status.gates.refusal(), Some(LIMITED));
        assert_eq!(snapshot.retry_at_ms, None);
        assert_eq!(snapshot.last_success_ms, None);
        assert_eq!(snapshot.paused_reason, None);
    }

    #[tokio::test(start_paused = true)]
    async fn worker_waits_pushover_retry_floor_and_pauses_on_credential_or_quota_errors() {
        let (worker, status) = worker(pushover_destination());
        let (tx, rx) = mpsc::channel(8);
        let calls = Arc::new(AtomicU64::new(0));
        let attempt_calls = Arc::clone(&calls);
        let task = tokio::spawn(async move {
            worker
                .run_with(rx, move |_notice| {
                    let step = attempt_calls.fetch_add(1, Ordering::SeqCst);
                    async move {
                        match step {
                            // First delivery fails once with a 5xx/transport error, then succeeds.
                            0 => Outcome::Retry {
                                after: None,
                                reason: "the service is unavailable",
                            },
                            // Second delivery hits quota pause for 60s.
                            2 => Outcome::Paused {
                                resume: Resume::After(Duration::from_secs(60)),
                                reason: "pushover monthly message limit reached",
                            },
                            // Third delivery after quota expires hits credential error and pauses until reconfigured.
                            3 => Outcome::Paused {
                                resume: Resume::OnChange,
                                reason: "pushover rejected the application token or user key",
                            },
                            _ => Outcome::Accepted,
                        }
                    }
                })
                .await;
        });

        // First event triggers a retry; Pushover must wait at least 5 seconds before retrying.
        tx.send(queued(Event::ActionNeeded)).await.unwrap();
        tokio::task::yield_now().await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        tokio::time::advance(Duration::from_secs(4)).await;
        tokio::task::yield_now().await;
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "Pushover must not retry before 5 seconds"
        );
        tokio::time::advance(Duration::from_secs(2)).await;
        tokio::task::yield_now().await;
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(status.snapshot().error, None);

        // Quota exhaustion pauses subsequent events until the reset window elapses.
        tx.send(queued(Event::ActionNeeded)).await.unwrap();
        tokio::task::yield_now().await;
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        assert_eq!(
            status.snapshot().error,
            Some("pushover monthly message limit reached")
        );
        assert_eq!(status.snapshot().retry_at_ms, None);
        assert_eq!(
            status.snapshot().paused_reason,
            Some("pushover monthly message limit reached")
        );
        assert_eq!(
            status.snapshot().dropped,
            0,
            "an attempted event is no loss"
        );

        tx.send(queued(Event::ActionNeeded)).await.unwrap();
        tokio::task::yield_now().await;
        assert_eq!(
            calls.load(Ordering::SeqCst),
            3,
            "events during quota pause must not be sent"
        );
        assert_eq!(status.snapshot().dropped, 1);

        // Once the quota reset passes, the next event is attempted; a 400 pauses until reconfigured.
        tokio::time::advance(Duration::from_secs(61)).await;
        assert_eq!(status.snapshot().paused_reason, None);
        tx.send(queued(Event::ActionNeeded)).await.unwrap();
        tokio::task::yield_now().await;
        assert_eq!(calls.load(Ordering::SeqCst), 4);
        assert_eq!(
            status.snapshot().error,
            Some("pushover rejected the application token or user key")
        );

        for _ in 0..3 {
            tx.send(queued(Event::ActionNeeded)).await.unwrap();
        }
        tokio::task::yield_now().await;
        assert_eq!(
            calls.load(Ordering::SeqCst),
            4,
            "burst after 400 must not send additional requests"
        );
        assert_eq!(
            status.snapshot().paused_reason,
            Some("pushover rejected the application token or user key")
        );
        assert_eq!(status.snapshot().dropped, 4);
        assert_eq!(status.total.load(Ordering::Relaxed), 4);

        drop(tx);
        join(task).await;
    }

    #[tokio::test(start_paused = true)]
    async fn worker_paces_exhausted_buckets_and_stops_on_discord_404() {
        let settings = NotificationDestination {
            id: Uuid::new_v4(),
            name: "discord".into(),
            enabled: true,
            allow_private: false,
            events: vec![Event::ActionNeeded],
            service: Destination::Discord {
                url: "https://discord.com/api/webhooks/1/tok".into(),
            },
        };
        let (worker, status) = worker(settings);
        let (tx, rx) = mpsc::channel(8);
        let calls = Arc::new(AtomicU64::new(0));
        let attempt_calls = Arc::clone(&calls);
        let task = tokio::spawn(async move {
            worker
                .run_with(rx, move |_notice| {
                    let n = attempt_calls.fetch_add(1, Ordering::SeqCst);
                    async move {
                        match n {
                            0 => Outcome::AcceptedWait {
                                after: Duration::from_millis(1500),
                            },
                            1 => Outcome::Paused {
                                resume: Resume::OnChange,
                                reason: "the destination does not exist",
                            },
                            _ => Outcome::Accepted,
                        }
                    }
                })
                .await;
        });

        // First send succeeds and asks for a 1.5 s pause before the next send.
        tx.send(queued(Event::ActionNeeded)).await.unwrap();
        tx.send(queued(Event::HealthRecovered)).await.unwrap();
        tokio::task::yield_now().await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(status.snapshot().error, None);
        assert_eq!(status.snapshot().retry_at_ms, None);

        tokio::time::advance(Duration::from_millis(1400)).await;
        tokio::task::yield_now().await;
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "second send must wait until the rate-limit bucket resets"
        );

        // At 1.5 s the second send runs and receives 404 (Paused OnChange).
        tokio::time::advance(Duration::from_millis(200)).await;
        tokio::task::yield_now().await;
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(
            status.snapshot().error,
            Some("the destination does not exist")
        );

        // Further events must not send again until settings change.
        tx.send(queued(Event::ActionNeeded)).await.unwrap();
        tx.send(queued(Event::ActionNeeded)).await.unwrap();
        tokio::task::yield_now().await;
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "events after 404 must not send additional requests"
        );

        drop(tx);
        join(task).await;
    }

    #[tokio::test(start_paused = true)]
    async fn retries_expire_while_waiting_for_a_pushover_slot() {
        let (worker, status) = worker(pushover_destination());
        let calls = AtomicU64::new(0);
        let attempt = |_| {
            calls.fetch_add(1, Ordering::Relaxed);
            std::future::ready(Outcome::Retry {
                after: None,
                reason: "temporary failure",
            })
        };
        let summary = Summary::new(1);
        let result = worker.deliver_with(Event::ActionNeeded, &summary, &attempt);
        tokio::pin!(result);
        // Stop during the five-second backoff and take both slots.
        assert!(timeout(Duration::from_secs(1), &mut result).await.is_err());
        let previous = status.snapshot();
        assert!(previous.retry_at_ms.is_some());
        let service = &worker.settings.service;
        let _first = worker.delivery.acquire_slot(service).await.unwrap();
        let _second = worker.delivery.acquire_slot(service).await.unwrap();
        assert!(timeout(MAX_WAIT, result).await.expect("retry expired"));
        let expired = status.snapshot();
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        assert_eq!(expired.last_attempt_ms, previous.last_attempt_ms);
        assert_eq!(expired.error, Some("temporary failure"));
        assert_eq!(expired.retry_at_ms, None);
        assert!(!expired.sending);
    }

    #[tokio::test(start_paused = true)]
    async fn retries_stop_at_their_deadline_while_another_sender_holds_the_turn() {
        let (worker, status) = worker(hook("http://127.0.0.1:9/hook".into()));
        let calls = AtomicU64::new(0);
        let attempt = |_| {
            calls.fetch_add(1, Ordering::Relaxed);
            std::future::ready(Outcome::Retry {
                after: None,
                reason: "temporary failure",
            })
        };
        let origin = Instant::now();
        let summary = Summary::new(1);
        let result = worker.deliver_with(Event::ActionNeeded, &summary, &attempt);
        tokio::pin!(result);
        assert!(timeout(Duration::from_secs(1), &mut result).await.is_err());
        // During the backoff another worker takes the turn to wait out a cooldown.
        let gates = status.gates.clone();
        *gates.service.ready_at() = Some(Instant::now() + Duration::from_mins(10));
        let other = tokio::spawn(async move { gates.turn(None).await.is_some() });
        tokio::task::yield_now().await;
        assert!(status.gates.service.turn.try_lock().is_err());
        assert!(timeout(MAX_WAIT, result).await.expect("the retry gave up"));
        assert_eq!(origin.elapsed(), MAX_WAIT);
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        assert_eq!(status.snapshot().retry_at_ms, None);
        assert!(
            timeout(Duration::from_mins(6), other)
                .await
                .unwrap()
                .unwrap(),
            "a first turn has no retry deadline"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn retries_stop_after_five_minutes_but_cooldowns_last_their_full_length() {
        let settings = NotificationDestination {
            id: Uuid::from_bytes([0; 16]),
            ..hook("http://127.0.0.1:9/hook".into())
        };
        let (worker, status) = worker(settings);
        let (tx, rx) = mpsc::channel(4);
        let starts = Arc::new(Mutex::new(Vec::new()));
        let record = Arc::clone(&starts);
        let task = tokio::spawn(async move {
            worker
                .run_with(rx, move |_notice| {
                    let step = {
                        let mut log = record.lock().unwrap();
                        log.push(Instant::now());
                        log.len() - 1
                    };
                    async move {
                        let secs = match step {
                            0 | 1 => 300,
                            2 => 600,
                            _ => return Outcome::Accepted,
                        };
                        Outcome::Retry {
                            after: Some(Duration::from_secs(secs)),
                            reason: "the service is rate limiting notifications",
                        }
                    }
                })
                .await;
        });

        let origin = Instant::now();
        for event in [
            Event::ActionNeeded,
            Event::HealthRecovered,
            Event::ActionNeeded,
        ] {
            tx.send(queued(event)).await.unwrap();
        }
        drop(tx);
        join(task).await;

        let offsets: Vec<_> = starts
            .lock()
            .unwrap()
            .iter()
            .map(|at| at.duration_since(origin).as_secs())
            .collect();
        // The second event sees a long pause. Drop the queued third event
        // instead of delivering it ten minutes late.
        assert_eq!(offsets, [0, 300, 600]);
        assert_eq!(status.snapshot().dropped, 1);
        assert_eq!(status.snapshot().retry_at_ms, None);
        assert_eq!(status.snapshot().paused_reason, Some(LIMITED));
        tokio::time::advance(Duration::from_secs(599)).await;
        assert!(!status.gates.admits());
        tokio::time::advance(Duration::from_secs(1)).await;
        assert!(status.gates.admits());
    }

    #[tokio::test]
    async fn tests_and_workers_share_service_limits() {
        let hits = Arc::new(AtomicU64::new(0));
        let count = Arc::clone(&hits);
        let url = serve(Router::new().route(
            "/{path}",
            post(move || {
                count.fetch_add(1, Ordering::SeqCst);
                async { (StatusCode::TOO_MANY_REQUESTS, [("retry-after", "600")]) }
            }),
        ))
        .await;
        let app = Notifications::new(CancellationToken::new());
        // A worker's cooldown refuses a test of the same service at once.
        let saved = hook(format!("{url}/saved"));
        app.configure(std::slice::from_ref(&saved));
        app.emit_file(Event::ActionNeeded, Uuid::new_v4(), "file.mkv");
        timeout(Duration::from_secs(5), async {
            while app.status().destinations[0].error.is_none() {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let draft = NotificationDestination {
            name: "renamed".into(),
            enabled: false,
            ..saved.clone()
        };
        assert_eq!(app.test(&draft).await, Err(LIMITED));
        // A disabled draft's cooldown refuses its repeat test and holds a new worker.
        let draft = NotificationDestination {
            enabled: false,
            ..hook(format!("{url}/draft"))
        };
        assert_eq!(
            app.test(&draft).await,
            Err("the service is rate limiting notifications")
        );
        assert_eq!(app.test(&draft).await, Err(LIMITED));
        app.configure(&[NotificationDestination {
            enabled: true,
            ..draft.clone()
        }]);
        app.emit_file(Event::ActionNeeded, Uuid::new_v4(), "file.mkv");
        assert_eq!(app.status().destinations[0].paused_reason, Some(LIMITED));
        assert_eq!(app.status().destinations[0].dropped, 1);
        assert_eq!(hits.load(Ordering::SeqCst), 2, "the worker has not sent");
        assert_eq!(app.test(&draft).await, Err(LIMITED));
        // A changed secret is a different service and can be tested.
        let changed = NotificationDestination {
            service: Destination::Webhook {
                url: format!("{url}/draft"),
                secret: "s".repeat(32),
            },
            ..draft.clone()
        };
        assert!(app.gates(&changed.service).refusal().is_none());
        app.configure(&[]);
    }

    #[tokio::test(start_paused = true)]
    async fn worker_paces_slack_sends_and_honors_retry_after_cooldown() {
        let slack = Destination::Slack {
            url: "https://hooks.slack.com/services/T0000/B0000/XXXXXXXXXXXXXXXX".into(),
        };
        let settings = NotificationDestination {
            id: Uuid::from_bytes([0; 16]),
            name: "slack".into(),
            enabled: true,
            allow_private: false,
            events: vec![Event::ActionNeeded],
            service: slack.clone(),
        };
        let (worker, _) = worker(settings);
        let (tx, rx) = mpsc::channel(8);
        let starts = Arc::new(Mutex::new(Vec::new()));
        let record = Arc::clone(&starts);
        let task = tokio::spawn(async move {
            worker
                .run_with(rx, move |_notice| {
                    let step = {
                        let mut log = record.lock().unwrap();
                        log.push(Instant::now());
                        log.len() - 1
                    };
                    let service = slack.clone();
                    async move {
                        let mut headers = reqwest::header::HeaderMap::new();
                        match step {
                            // Fourth event exhausts all three attempts on 429 Retry-After: 30.
                            3..=5 => {
                                headers.insert(
                                    reqwest::header::RETRY_AFTER,
                                    reqwest::header::HeaderValue::from_static("30"),
                                );
                                service.interpret(StatusCode::TOO_MANY_REQUESTS, &headers, b"")
                            }
                            // The first three events succeed, with Slack pacing each by
                            // 1 second. The fifth runs only after the 30-second cooldown.
                            _ => service.interpret(StatusCode::OK, &headers, b"ok"),
                        }
                    }
                })
                .await;
        });

        for event in [
            Event::ActionNeeded,
            Event::HealthRecovered,
            Event::ActionNeeded,
            Event::HealthRecovered,
            Event::ActionNeeded,
        ] {
            tx.send(queued(event)).await.unwrap();
        }
        drop(tx);
        join(task).await;

        let attempts = starts.lock().unwrap().clone();
        assert_eq!(attempts.len(), 7);
        assert!(
            attempts[1].duration_since(attempts[0]) >= Duration::from_secs(1),
            "second Slack send must wait at least 1 s"
        );
        assert!(
            attempts[2].duration_since(attempts[1]) >= Duration::from_secs(1),
            "third Slack send must wait at least 1 s"
        );
        assert!(
            attempts[3].duration_since(attempts[2]) >= Duration::from_secs(1),
            "fourth Slack send must wait at least 1 s"
        );
        // Attempts 3, 4, 5 are the three tries of event 4 (30 s apart); attempt 6 is event 5.
        assert!(
            attempts[6].duration_since(attempts[5]) >= Duration::from_secs(30),
            "next queued event must honor Retry-After cooldown after retries exhaust"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn worker_paces_telegram_group_bursts() {
        let telegram = Destination::Telegram {
            token: "123456:ABCdefGHIjklMNOpqrSTUvwxYZ0123456789".into(),
            chat_id: "-1001234567890".into(),
            topic_id: None,
        };
        let settings = NotificationDestination {
            id: Uuid::new_v4(),
            name: "telegram".into(),
            enabled: true,
            allow_private: false,
            events: vec![Event::ActionNeeded, Event::HealthRecovered],
            service: telegram.clone(),
        };
        let (worker, _) = worker(settings);
        let (tx, rx) = mpsc::channel(8);
        let starts = Arc::new(Mutex::new(Vec::new()));
        let record = Arc::clone(&starts);
        let task = tokio::spawn(async move {
            let headers = reqwest::header::HeaderMap::new();
            worker
                .run_with(rx, move |_notice| {
                    record.lock().unwrap().push(Instant::now());
                    let outcome =
                        telegram.interpret(StatusCode::OK, &headers, br#"{"ok":true,"result":{}}"#);
                    async move { outcome }
                })
                .await;
        });

        let origin = Instant::now();
        for event in [
            Event::ActionNeeded,
            Event::HealthRecovered,
            Event::ActionNeeded,
        ] {
            tx.send(queued(event)).await.unwrap();
        }
        drop(tx);
        join(task).await;

        let times = starts.lock().unwrap().clone();
        assert_eq!(times.len(), 3);
        assert_eq!(times[0].duration_since(origin), Duration::ZERO);
        assert_eq!(times[1].duration_since(times[0]), Duration::from_secs(3));
        assert_eq!(times[2].duration_since(times[1]), Duration::from_secs(3));
    }

    #[test]
    fn self_hosted_limits_follow_the_post_endpoint_and_credentials() {
        let app = Notifications::new(CancellationToken::new());
        let gotify = |url: &str, token: &str| Destination::Gotify {
            url: url.into(),
            token: token.into(),
        };
        let ntfy = |url: &str, token: &str, topic: &str| Destination::Ntfy {
            url: url.into(),
            token: token.into(),
            topic: topic.into(),
        };
        let base = "https://example.invalid/notify";
        let alias = "https://EXAMPLE.invalid:443/notify/";
        for (saved, other) in [
            (gotify(base, "a"), gotify(alias, "a")),
            (ntfy(base, "a", "alerts"), ntfy(alias, "a", "alerts")),
        ] {
            assert!(app.gates(&saved).admits());
            app.gates(&saved).record(
                Outcome::Retry {
                    after: Some(Duration::from_secs(30)),
                    reason: LIMITED,
                },
                Duration::ZERO,
            );
            assert_eq!(app.gates(&other).test_refusal(), Some(LIMITED));
        }
        assert!(app.gates(&gotify(base, "b")).admits());
        assert!(app.gates(&ntfy(base, "b", "alerts")).admits());
        assert!(app.gates(&ntfy(base, "a", "different")).admits());
    }

    #[test]
    fn a_rejected_application_token_stops_every_pushover_recipient() {
        let app = Notifications::new(CancellationToken::new());
        let destination = |token: &str, user: &str| Destination::Pushover {
            token: token.repeat(30),
            user_key: user.repeat(30),
        };
        let sender = destination("a", "u");
        let other = app.gates(&destination("a", "v"));
        let rejected = sender.interpret(
            StatusCode::BAD_REQUEST,
            &reqwest::header::HeaderMap::new(),
            br#"{"status":0,"token":"invalid","errors":["application token is invalid"]}"#,
        );
        app.gates(&sender).record(rejected, sender.min_retry());
        assert!(!other.admits());
        assert_eq!(other.test_refusal(), Some(REJECTED));
        assert!(app.gates(&destination("b", "v")).admits());
    }

    #[tokio::test(start_paused = true)]
    async fn gates_follow_what_each_service_limits() {
        let app = Notifications::new(CancellationToken::new());
        let shared = |a: &Destination, b: &Destination| {
            Arc::ptr_eq(&app.gates(a).service, &app.gates(b).service)
        };
        let telegram = |chat_id: &str, topic_id| Destination::Telegram {
            token: "123456:ABCdefGHIjklMNOpqrSTUvwxYZ0123456789".into(),
            chat_id: chat_id.into(),
            topic_id,
        };
        // Topics of one chat share the bot's pacing for that chat.
        assert!(shared(
            &telegram("-100123", None),
            &telegram("-100123", Some(7))
        ));
        assert!(!shared(
            &telegram("-100123", None),
            &telegram("-100456", None)
        ));
        let slack = |url: &str| Destination::Slack { url: url.into() };
        assert!(shared(
            &slack("https://hooks.slack.com/services/A/B/C"),
            &slack("  https://HOOKS.SLACK.COM:443/services/A/B/C ")
        ));
        assert!(!shared(
            &slack("https://hooks.slack.com/services/A/B/C"),
            &slack("https://hooks.slack.com/services/A/B/D")
        ));
        let discord = |url: &str| Destination::Discord { url: url.into() };
        let webhook = discord("https://discord.com/api/webhooks/1/tok");
        for url in [
            "https://discordapp.com/api/webhooks/1/tok",
            "https://discord.com/api/v10/webhooks/1/tok/",
            "https://discord.com/api/webhooks/1/tok?thread_id=9",
        ] {
            assert!(shared(&webhook, &discord(url)), "{url}");
        }
        assert!(!shared(
            &webhook,
            &discord("https://discord.com/api/webhooks/1/other")
        ));

        let pushover = |user: &str| Destination::Pushover {
            token: "a".repeat(30),
            user_key: user.repeat(30),
        };
        let (user, other) = (app.gates(&pushover("u")), app.gates(&pushover("v")));
        assert!(Arc::ptr_eq(&user.service, &other.service));
        // A rejected user key pauses only itself.
        let rejected = "pushover rejected the application token or user key";
        user.record(
            Outcome::Paused {
                resume: Resume::OnChange,
                reason: rejected,
            },
            Duration::ZERO,
        );
        assert_eq!(user.refusal(), Some(REJECTED));
        assert_eq!(other.refusal(), None);
        // A temporary failure holds every user key of the application, tests
        // included, for five seconds even when Pushover named no delay.
        let min_retry = pushover("v").min_retry();
        other.record(
            Outcome::Retry {
                after: None,
                reason: "the service is unavailable",
            },
            min_retry,
        );
        let third = app.gates(&pushover("w"));
        assert_eq!(third.refusal(), Some(LIMITED));
        assert_eq!(min_retry, Duration::from_secs(5));
        tokio::time::advance(Duration::from_millis(4_999)).await;
        assert_eq!(third.refusal(), Some(LIMITED));
        tokio::time::advance(Duration::from_millis(1)).await;
        assert_eq!(third.refusal(), None);
        // The monthly quota pauses the whole application until its reset.
        let quota = "pushover monthly message limit reached";
        third.record(
            Outcome::Paused {
                resume: Resume::After(Duration::from_hours(1)),
                reason: quota,
            },
            min_retry,
        );
        assert_eq!(other.refusal(), Some(LIMITED));

        // Status shows a pause met elsewhere, after a rename too, until it ends.
        let renamed = NotificationDestination {
            name: "renamed".into(),
            ..pushover_destination()
        };
        let colleague = NotificationDestination {
            id: Uuid::new_v4(),
            service: pushover("v"),
            ..pushover_destination()
        };
        app.configure(&[renamed, colleague]);
        let reasons = || {
            app.status()
                .destinations
                .iter()
                .map(|d| d.paused_reason)
                .collect::<Vec<_>>()
        };
        assert_eq!(reasons(), [Some(rejected), Some(quota)]);
        tokio::time::advance(Duration::from_hours(1)).await;
        assert_eq!(reasons(), [Some(rejected), None]);
        app.configure(&[]);
    }

    #[tokio::test(start_paused = true)]
    async fn only_a_confirmed_pushover_test_can_end_a_user_pause() {
        let app = Notifications::new(CancellationToken::new());
        let gates = app.gates(&pushover_destination().service);
        let rejected = Outcome::Paused {
            resume: Resume::OnChange,
            reason: "rejected",
        };
        gates.record(rejected, Duration::ZERO);
        assert!(!gates.admits());
        assert_eq!(gates.test_refusal(), None);
        gates.record_test(
            Outcome::Retry {
                after: None,
                reason: "timeout",
            },
            Duration::from_secs(5),
        );
        assert_eq!(gates.test_refusal(), Some(LIMITED));
        tokio::time::advance(Duration::from_secs(5)).await;
        assert!(!gates.admits());
        assert_eq!(gates.test_refusal(), None);
        gates.record_test(Outcome::Accepted, Duration::ZERO);
        assert!(gates.admits());
        let discord = app.gates(&Destination::Discord {
            url: "https://discord.com/api/webhooks/1/tok".into(),
        });
        discord.record(rejected, Duration::ZERO);
        assert_eq!(discord.test_refusal(), Some(REJECTED));
    }

    #[tokio::test(start_paused = true)]
    async fn paused_workers_show_the_pause_and_count_what_they_discard() {
        let (worker, status) = worker(hook("http://127.0.0.1:9/hook".into()));
        let gates = status.gates.clone();
        let rejected = "the service rejected the credentials";
        let (tx, rx) = mpsc::channel(8);
        let calls = Arc::new(AtomicU64::new(0));
        let attempt_calls = Arc::clone(&calls);
        let task = tokio::spawn(async move {
            worker
                .run_with(rx, move |_notice| {
                    let n = attempt_calls.fetch_add(1, Ordering::SeqCst);
                    async move {
                        if n == 1 {
                            Outcome::Paused {
                                resume: Resume::OnChange,
                                reason: rejected,
                            }
                        } else {
                            Outcome::Accepted
                        }
                    }
                })
                .await;
        });

        // The failure is collected. The later event is sent at once.
        tx.send(queued(Event::ImportFailed)).await.unwrap();
        tx.send(queued(Event::ActionNeeded)).await.unwrap();
        assert!(
            wait_for(Duration::from_secs(1), || calls.load(Ordering::SeqCst) == 1).await,
            "the first send"
        );
        // A test of the same service meets a pause.
        let reason = "the destination does not exist";
        gates.record(
            Outcome::Paused {
                resume: Resume::After(Duration::from_mins(10)),
                reason,
            },
            Duration::ZERO,
        );
        tx.send(queued(Event::ActionNeeded)).await.unwrap();
        // The collected failure is discarded when it would have been sent.
        assert!(
            wait_for(COLLECT * 2, || status.snapshot().dropped == 2).await,
            "both events are discarded"
        );
        let snapshot = status.snapshot();
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "nothing is sent while paused"
        );
        assert_eq!(status.total.load(Ordering::Relaxed), 2);
        assert_eq!(snapshot.paused_reason, Some(reason));
        // The worker's own last result stays.
        assert_eq!(snapshot.error, None);
        assert!(snapshot.last_success_ms.is_some());
        tokio::time::advance(Duration::from_mins(10)).await;
        assert_eq!(status.snapshot().paused_reason, None);

        // The worker's own pause discards failures it collected, without waiting
        // for their flush, and does not count the event it attempted.
        tx.send(queued(Event::ImportFailed)).await.unwrap();
        tx.send(queued(Event::ActionNeeded)).await.unwrap();
        assert!(
            wait_for(Duration::from_secs(1), || calls.load(Ordering::SeqCst) == 2
                && status.snapshot().dropped == 3)
            .await,
            "the collected failure is discarded with the pause"
        );
        assert_eq!(status.snapshot().paused_reason, Some(rejected));
        assert_eq!(status.snapshot().error, Some(rejected));
        assert_eq!(status.total.load(Ordering::Relaxed), 3);

        drop(tx);
        join(task).await;
    }

    #[tokio::test(start_paused = true)]
    async fn events_emitted_during_a_pause_are_lost_even_when_it_ends_first() {
        let app = Notifications::new(CancellationToken::new());
        let settings = hook("http://127.0.0.1:9/hook".into());
        let (worker, status) = worker(settings.clone());
        let retire = worker.retire.clone();
        let (tx, rx) = mpsc::channel(CAPACITY);
        let calls = Arc::new(AtomicU64::new(0));
        let count = Arc::clone(&calls);
        tokio::spawn(async move {
            worker
                .run_with(rx, move |_notice| {
                    std::future::ready(match count.fetch_add(1, Ordering::SeqCst) {
                        0 => Outcome::Retry {
                            after: None,
                            reason: "temporary failure",
                        },
                        _ => Outcome::Accepted,
                    })
                })
                .await;
        });
        app.routes.write().unwrap().push(Route {
            settings: Arc::new(settings),
            tx,
            status: Arc::clone(&status),
            retire,
        });
        app.emit_file(Event::ActionNeeded, Uuid::new_v4(), "file.mkv");
        assert!(wait_for(Duration::from_secs(1), || calls.load(Ordering::SeqCst) == 1).await);
        // During the two-second backoff a test meets a one-second pause.
        status.gates.record(
            Outcome::Paused {
                resume: Resume::After(Duration::from_secs(1)),
                reason: "the service is rate limiting notifications",
            },
            Duration::ZERO,
        );
        app.emit_file(Event::ActionNeeded, Uuid::new_v4(), "file.mkv");
        {
            // A pause being written counts as in force. The producer does not wait.
            let _writer = status.gates.service.paused.write().unwrap();
            app.emit_file(Event::ActionNeeded, Uuid::new_v4(), "file.mkv");
        }
        assert_eq!(status.snapshot().dropped, 2);
        // Only the retry goes out once the pause ends.
        assert!(wait_for(Duration::from_secs(5), || calls.load(Ordering::SeqCst) >= 2).await);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(status.snapshot().dropped, 2);
        assert_eq!(status.total.load(Ordering::Relaxed), 2);
        assert_eq!(status.overflow.load(Ordering::Relaxed), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn draft_tests_never_evict_the_limits_of_saved_destinations() {
        let app = Notifications::new(CancellationToken::new());
        let pushover = |n: usize| NotificationDestination {
            id: Uuid::new_v4(),
            service: Destination::Pushover {
                token: format!("{n:030}"),
                user_key: "u".repeat(30),
            },
            ..pushover_destination()
        };
        let rejected = Outcome::Paused {
            resume: Resume::OnChange,
            reason: "the destination does not exist",
        };
        // Leave room for two disabled destinations in the list of 32.
        let mut saved: Vec<_> = (0..30).map(pushover).collect();
        let discord = NotificationDestination {
            service: Destination::Discord {
                url: "https://discord.com/api/webhooks/1/tok".into(),
            },
            ..pushover(31)
        };
        saved.push(discord.clone());
        app.configure(&saved);
        app.gates(&discord.service).record(rejected, Duration::ZERO);
        saved.last_mut().unwrap().enabled = false;
        app.configure(&saved);
        // A rejected draft saved disabled changes no worker, and still counts.
        let draft = NotificationDestination {
            enabled: false,
            ..pushover(32)
        };
        app.gates(&draft.service).record(rejected, Duration::ZERO);
        saved.push(draft.clone());
        app.configure(&saved);
        // Tests of many other applications, each left with a cooldown.
        for n in 100..100 + 2 * GATES {
            let wait = Outcome::AcceptedWait {
                after: Duration::from_hours(1),
            };
            app.gates(&pushover(n).service).record(wait, Duration::ZERO);
        }
        assert_eq!(app.gates(&discord.service).refusal(), Some(REJECTED));
        assert_eq!(app.gates(&draft.service).refusal(), Some(REJECTED));
        let cache = app.gates.lock().unwrap();
        let drafts: Vec<_> = cache
            .gates
            .iter()
            .filter(|(key, _)| !cache.configured.contains(key))
            .map(|(_, gate)| gate.refusal().is_some())
            .collect();
        drop(cache);
        assert_eq!(drafts.len(), GATES);
        // Only the newest draft's user gate has no limit. Earlier user gates
        // are free to be evicted before any application's cooldown.
        assert_eq!(drafts.iter().filter(|&&limited| limited).count(), GATES - 1);
    }

    #[tokio::test]
    async fn editing_a_saved_endpoint_also_bounds_the_draft_cache() {
        let app = Notifications::new(CancellationToken::new());
        let mut settings = hook(String::new());
        for n in 0..GATES + 5 {
            settings.service = Destination::Webhook {
                url: format!("http://127.0.0.1:9/{n}"),
                secret: String::new(),
            };
            app.configure(std::slice::from_ref(&settings));
            tokio::task::yield_now().await;
        }
        let cache = app.gates.lock().unwrap();
        assert_eq!(cache.gates.len(), GATES + 1);
    }
}
