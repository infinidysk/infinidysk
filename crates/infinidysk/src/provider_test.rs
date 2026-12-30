//! Provider speed tests. A test leases one provider's own production workers while
//! nothing else uses the providers, downloads public test articles for a warm-up and a
//! measured window, and gives the workers back. Playback, a settings change, the user or
//! shutdown stops it at once. A verified speed is stored apart from the settings; a test
//! never changes a setting.
//!
//! One job runs at a time, from the start request through its cleanup. The admin API
//! starts a job for one saved provider, reports the current or last job with the stored
//! speeds and a preview of what a test would spend, and cancels a job by its id.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use axum::Json;
use axum::extract::rejection::JsonRejection;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use infinidysk_db::Db;
use infinidysk_nntp::ProviderRoute;
use infinidysk_queue::nzb;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::admin::{Admin, ApiError, Fail};
use crate::config::NzbUserAgent;
use crate::metrics::unix_ms;

mod budget;
mod policy;
mod run;
mod window;
mod workload;

use workload::{Corpus, MANIFEST, MANIFEST_MAX};

/// Config key of the latest verified speed per provider; not part of
/// [`config::Settings`](crate::config::Settings), so recording one never rebuilds the
/// provider pools.
const SPEEDS_KEY: &str = "provider_speeds";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum RunState {
    Pending,
    Running,
    /// Told to stop; still giving the connections back.
    Stopping,
    Done,
    Failed,
    Cancelled,
}

impl RunState {
    const fn ended(self) -> bool {
        matches!(self, Self::Done | Self::Failed | Self::Cancelled)
    }
}

/// What a running test is doing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
#[schema(as = TestPhase)]
pub enum Phase {
    /// Downloading the list of test articles.
    Preparing,
    /// Waiting for imports, background work and the providers to be idle.
    Waiting,
    /// Taking over idle connections and opening new ones.
    Opening,
    /// Requests run; their bytes do not count toward the speed yet.
    WarmingUp,
    Measuring,
    /// Reading replies still owed and giving the connections back.
    CleaningUp,
}

/// How a test reached the provider.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum Route {
    Direct,
    /// Through the provider proxy, which can change the throughput measured.
    Socks5,
}

impl Route {
    fn of(route: &ProviderRoute) -> Self {
        if route.proxied() {
            Self::Socks5
        } else {
            Self::Direct
        }
    }
}

/// Why a test stopped or failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
#[schema(as = TestReason)]
pub enum Reason {
    /// The user stopped it.
    Cancelled,
    Shutdown,
    /// A provider, proxy, download limit or quota edit, or a usage reset.
    SettingsChanged,
    Playback,
    /// Imports, background work or another test kept the providers busy.
    Busy,
    /// The test hit its 90-second limit.
    TimeLimit,
    /// The test NZB could not be downloaded or read.
    TestNzb,
    /// No connection to the provider opened.
    Connect,
    /// The test used its byte budget.
    Budget,
    /// A quota of this provider or one that likely shares its account is used up.
    Quota,
    /// The provider does not have a test article.
    ArticleMissing,
    /// A reply was corrupt, out of step or larger than its declared size.
    InvalidReply,
    /// A test connection closed.
    ConnectionLost,
    /// The measured window did not complete.
    Incomplete,
    /// A tested connection completed no article in the measured window.
    IdleConnections,
    /// No bytes arrived in the measured window.
    NoProgress,
    Internal,
}

/// A failure or stop, with an English detail safe to show.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, ToSchema)]
#[schema(as = TestProblem)]
pub struct Problem {
    reason: Reason,
    /// English text; the UI shows it next to its own words for `reason`.
    detail: String,
}

impl Problem {
    fn new(reason: Reason, detail: impl Into<String>) -> Self {
        Self {
            reason,
            detail: detail.into(),
        }
    }
}

/// Something about a finished run the user should know.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
#[schema(as = TestWarning)]
pub enum Warning {
    /// Fewer connections opened than configured.
    ReducedCapacity,
    /// Only one connection was usable, so the test kept one request in flight instead
    /// of the saved depth. The speed is not stored.
    SingleConnection,
    /// The request budgets admitted fewer requests than connections × depth. The speed
    /// is not stored.
    PermitsLimited,
    /// A tested connection received no byte for at least 1 s while it waited for a
    /// reply. Local bandwidth pacing does not count.
    Stalls,
    /// Test articles were downloaded again; the provider may have served them from a
    /// cache.
    RepeatedArticles,
    /// A connection did not confirm its goodbye or was lost while closing. The speed is
    /// not stored.
    CleanupUnverified,
    /// The speed was verified but could not be saved.
    NotStored,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum LimitKind {
    None,
    /// The provider named its connection limit.
    Explicit,
    /// A bare refusal, close or silence after the socket opened: possibly a limit.
    Suspected,
}

/// What opening the connections showed about the account's connection limit.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, ToSchema)]
pub struct LimitEvidence {
    kind: LimitKind,
    /// Where the refusal came: `greeting`, `auth`, `tcp` and so on.
    stage: Option<String>,
    /// English text, safe to show.
    reason: Option<String>,
}

/// Nearest-rank percentiles in milliseconds.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, ToSchema)]
#[schema(as = TestPercentiles)]
pub struct Percentiles {
    p50: f64,
    p90: f64,
    p99: f64,
}

/// Progress of a timed run and, once it ends, its result.
#[derive(Clone, Debug, Default, PartialEq, Serialize, ToSchema)]
pub struct Sample {
    /// Requests in flight per tested connection.
    depth: usize,
    warmup_ms: u64,
    window_ms: u64,
    /// From the first request to now, or to the end of the measurement once it ended.
    /// The drain of replies still owed after it is not included.
    elapsed_ms: u64,
    warming: bool,
    /// NNTP bytes from the first request, warm-up included, to the end of the
    /// measurement. The run's `received_bytes` counts setup, the drain and cleanup too.
    bytes: u64,
    /// NNTP bytes of the measured window so far; never the drain after it.
    window_bytes: u64,
    /// Decimal MB per second of NNTP data in the measured window; `null` while warming
    /// up, and after the run ends unless it is `done`.
    mb_per_s: Option<f64>,
    /// MB/s of each one-second interval of the measured window.
    seconds_mb_per_s: Vec<f64>,
    /// Valid article replies, warm-up included, to the end of the measurement.
    articles: usize,
    /// Valid article replies in the measured window.
    window_articles: usize,
    /// Decoded article bytes of the window's replies; the speed counts NNTP bytes.
    decoded_bytes: u64,
    /// Longest time a tested connection received no byte while it waited for a reply
    /// in the measured window. Local bandwidth pacing does not count.
    longest_silence_ms: Option<u64>,
    /// Silences of at least 1 s on a tested connection while it waited for a reply in
    /// the measured window; each silence counts once per connection, however many
    /// seconds it spans. Local bandwidth pacing does not count.
    stalls: usize,
    /// Socket wait for the status line once a request reached the head of its
    /// connection's queue, without local bandwidth pacing. Zero when the status line
    /// was already buffered behind the previous reply, as it usually is with several
    /// requests in flight, so it is a round trip only at depth 1, and then only when
    /// no download-limit wait overlapped it.
    status_wait: Option<Percentiles>,
    /// Socket wait for the rest of the reply after the status line, without local
    /// bandwidth pacing and decode work.
    body: Option<Percentiles>,
    /// Test articles this run downloaded that the job had handed out before.
    repeats: u64,
}

/// One provider's part of a job.
#[derive(Clone, Debug, Serialize, ToSchema)]
pub struct Run {
    provider_id: Uuid,
    name: String,
    state: RunState,
    /// `null` before the run starts and after it ends.
    phase: Option<Phase>,
    /// The saved connection limit.
    configured_connections: usize,
    /// Most authenticated connections open at once, the reserve included; `null` until
    /// the connections opened.
    peak_open_connections: Option<usize>,
    /// Idle connections kept for playback during the test.
    reserved_connections: Option<usize>,
    /// Connections the test sent requests on.
    tested_connections: Option<usize>,
    /// Tested connections that completed an article in the measured window; `null`
    /// until it ends.
    sustained_connections: Option<usize>,
    limit_evidence: Option<LimitEvidence>,
    sample: Option<Sample>,
    /// NNTP bytes read for this job, including setup, article checks and cleanup.
    received_bytes: u64,
    /// This run's speed replaced the stored one.
    saved: bool,
    warnings: Vec<Warning>,
    error: Option<Problem>,
}

#[derive(Clone, Debug, Serialize, ToSchema)]
pub struct Job {
    id: Uuid,
    state: RunState,
    /// The route the test reaches the provider on: the one in effect at the start.
    route: Route,
    /// Most bytes the job may download, held to the remaining quota at the start.
    budget_bytes: u64,
    /// The download limit the job runs under; `null` for none or when ignored.
    limit_mb_per_s: Option<u32>,
    ignore_download_limit: bool,
    providers: Vec<Run>,
}

/// A verified speed, stored apart from the settings.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct Speed {
    /// Decimal MB per second of NNTP data received during the measured window.
    mb_per_s: f64,
    /// Unix milliseconds.
    at: i64,
    /// How the test reached the provider. Speeds stored by older versions lack this and
    /// the fields below.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    route: Option<Route>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    depth: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    configured_connections: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    peak_open_connections: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reserved_connections: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tested_connections: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sustained_connections: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    limit_evidence: Option<LimitKind>,
    /// The download limit the test ran under; absent for none or when ignored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    limit_mb_per_s: Option<u32>,
    /// Test articles downloaded a second time in the job.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    repeats: Option<u64>,
    /// Whether this run bypassed the configured limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ignore_download_limit: Option<bool>,
    /// Decimal seed for replaying the shuffle, kept as text for a lossless JSON round trip.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    corpus_seed: Option<String>,
}

#[derive(Serialize, ToSchema)]
pub struct TestStatus {
    /// The running or last job since start.
    job: Option<Job>,
    /// Latest verified speed by provider id.
    speeds: HashMap<Uuid, Speed>,
    /// What a speed test of each saved provider, enabled or not, would run under, by
    /// provider id. Computed for each request from the settings and usage counters.
    previews: HashMap<Uuid, policy::SpeedTestPreview>,
}

#[derive(Serialize, ToSchema)]
pub struct Started {
    id: Uuid,
}

pub struct Tests {
    current: Mutex<Option<Current>>,
    speeds: Mutex<HashMap<Uuid, Speed>>,
    /// Serializes a job's final recording decision with cancellation.
    commit: tokio::sync::Mutex<()>,
    /// Test articles of the test NZB, fetched once.
    manifest: tokio::sync::Mutex<Option<Arc<Corpus>>>,
    http: reqwest::Client,
    db: Db,
}

struct Current {
    id: Uuid,
    job: Arc<Mutex<Job>>,
    cancel: CancellationToken,
}

impl Tests {
    pub async fn load(db: Db) -> anyhow::Result<Self> {
        let speeds = db
            .config()
            .await?
            .into_iter()
            .find(|(key, _)| key == SPEEDS_KEY)
            .and_then(|(_, value)| serde_json::from_str(&value).ok())
            .unwrap_or_default();
        let http = reqwest::Client::builder()
            // The S3 client turns on reqwest's HTTP/2; this one stays on HTTP/1.1.
            .http1_only()
            .timeout(Duration::from_secs(30))
            .https_only(true)
            .redirect(reqwest::redirect::Policy::limited(3))
            .build()?;
        Ok(Self {
            current: Mutex::default(),
            speeds: Mutex::new(speeds),
            commit: tokio::sync::Mutex::default(),
            manifest: tokio::sync::Mutex::default(),
            http,
            db,
        })
    }

    async fn manifest(&self, agent: NzbUserAgent) -> Result<Arc<Corpus>, String> {
        #[cfg(test)]
        if let Some(corpus) = tests::SEEDED.get() {
            return Ok(Arc::clone(corpus));
        }
        let mut cached = self.manifest.lock().await;
        if let Some(ids) = &*cached {
            return Ok(Arc::clone(ids));
        }
        let failed = |e: reqwest::Error| format!("could not download the test NZB: {e}");
        let mut response = crate::fetch::nzb_get(&self.http, MANIFEST, agent)
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(failed)?;
        let mut raw = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(failed)? {
            raw.extend_from_slice(&chunk);
            if raw.len() > MANIFEST_MAX {
                return Err("the test NZB is too large".to_owned());
            }
        }
        let parsed = nzb::parse(&raw).map_err(|e| format!("the test NZB is invalid: {e}"))?;
        let corpus = Arc::new(Corpus::from_nzb(parsed).map_err(|e| e.to_string())?);
        *cached = Some(Arc::clone(&corpus));
        drop(cached);
        Ok(corpus)
    }

    /// Stores `speed` as provider `id`'s latest; memory changes only once the database
    /// has it.
    async fn store(&self, id: Uuid, speed: Speed) -> Result<(), String> {
        let mut speeds = self.speeds().clone();
        speeds.insert(id, speed);
        let json = serde_json::to_string(&speeds).map_err(|e| e.to_string())?;
        self.db
            .write_config(&[(SPEEDS_KEY, &json)], &[])
            .await
            .map_err(|e| e.to_string())?;
        *self.speeds() = speeds;
        Ok(())
    }

    fn speeds(&self) -> MutexGuard<'_, HashMap<Uuid, Speed>> {
        self.speeds.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn current(&self) -> MutexGuard<'_, Option<Current>> {
        self.current.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn status(&self) -> TestStatus {
        let job = self.current().as_ref().map(|c| lock(&c.job).clone());
        TestStatus {
            job,
            speeds: self.speeds().clone(),
            previews: HashMap::new(),
        }
    }
}

fn lock(job: &Mutex<Job>) -> MutexGuard<'_, Job> {
    job.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Job {
    /// Marks a job that has not ended, and its runs, as stopping, so no run of a
    /// stopping job still shows as running.
    fn begin_stop(&mut self) {
        if self.state.ended() {
            return;
        }
        self.state = RunState::Stopping;
        for run in &mut self.providers {
            if !run.state.ended() {
                run.state = RunState::Stopping;
            }
        }
    }
}

/// Starts a speed test of one saved provider, enabled or not, at its saved connection
/// limit and effective depth. The body states the most bytes the test may download and the
/// settings revision of the preview the user saw. The test stores a verified speed and
/// changes no setting.
#[utoipa::path(post, path = "/api/v1/providers/{id}/speed-test", tag = "settings",
    params(("id" = Uuid, Path)),
    request_body = policy::SpeedTestRequest,
    responses((status = 202, body = Started),
        (status = 400, body = ApiError, description = "Invalid options or missing consent"),
        (status = 404, body = ApiError),
        (status = 409, body = ApiError,
            description = "A test is running, playback is active, the quota is used up or the revision is stale")))]
pub async fn post_speed_test(
    State(admin): State<Arc<Admin>>,
    Path(id): Path<Uuid>,
    body: Result<Json<policy::SpeedTestRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<Started>), Fail> {
    let store = admin.config.read().await;
    // Under the guard every provider, route, quota and limit edit holds, so the
    // generation, route and settings are of one moment.
    let (generation, route) = admin.live.route();
    let changes = admin.live.provider_changes();
    let settings = store.settings();
    let admission = policy::admit(
        body,
        id,
        settings,
        store.revision(),
        Route::of(&route),
        |id| admin.live.quotas().usage(id),
    )?;
    let roles = run::Roles::of(settings, &admission);
    drop(store);
    // Taken before the job exists, so a read that starts from here on stops it.
    let playback = admin.vfs.sessions().watch_while_idle().ok_or_else(|| {
        Fail::Conflict("playback is active; try again when nothing is playing".to_owned())
    })?;
    let mut current = admin.tests.current();
    if current
        .as_ref()
        .is_some_and(|c| !lock(&c.job).state.ended())
    {
        return Err(Fail::Conflict(
            "a provider test is already running".to_owned(),
        ));
    }
    let provider = &admission.provider;
    let id = Uuid::now_v7();
    let job = Arc::new(Mutex::new(Job {
        id,
        state: RunState::Pending,
        route: admission.route,
        budget_bytes: admission.budget_bytes,
        limit_mb_per_s: admission.limit_mb_per_s,
        ignore_download_limit: admission.ignore_download_limit,
        providers: vec![Run {
            provider_id: provider.id,
            name: if provider.name.is_empty() {
                provider.hostname.clone()
            } else {
                provider.name.clone()
            },
            state: RunState::Pending,
            phase: None,
            configured_connections: provider.max_connections.into(),
            peak_open_connections: None,
            reserved_connections: None,
            tested_connections: None,
            sustained_connections: None,
            limit_evidence: None,
            sample: None,
            received_bytes: 0,
            saved: false,
            warnings: Vec::new(),
            error: None,
        }],
    }));
    let cancel = admin.cancel.child_token();
    *current = Some(Current {
        id,
        job: Arc::clone(&job),
        cancel: cancel.clone(),
    });
    drop(current);
    let start = run::Start {
        admission,
        route,
        roles,
        guard: run::Guard {
            job: cancel,
            shutdown: admin.cancel.clone(),
            changes,
            generation,
            playback,
        },
    };
    tokio::spawn(run::run(Arc::clone(&admin), job, start));
    Ok((StatusCode::ACCEPTED, Json(Started { id })))
}

/// The running or last test job, the latest verified speed of each provider, and what a
/// speed test of each provider would run under.
#[utoipa::path(get, path = "/api/v1/provider-tests", tag = "settings",
    responses((status = 200, body = TestStatus)))]
pub async fn get_provider_tests(State(admin): State<Arc<Admin>>) -> Json<TestStatus> {
    let mut status = admin.tests.status();
    let store = admin.config.read().await;
    status.previews = policy::previews(
        store.settings(),
        store.revision(),
        Route::of(&admin.live.route().1),
        &status.speeds,
        unix_ms(std::time::SystemTime::now()),
        |id| admin.live.quotas().usage(id),
    );
    drop(store);
    Json(status)
}

/// Stops test job `id`. Stopping a job that already ended changes nothing.
#[utoipa::path(delete, path = "/api/v1/provider-tests/{id}", tag = "settings",
    params(("id" = Uuid, Path)),
    responses((status = 204),
        (status = 404, body = ApiError, description = "Not the current or last job")))]
pub async fn delete_provider_test(
    State(admin): State<Arc<Admin>>,
    Path(id): Path<Uuid>,
) -> Result<StatusCode, Fail> {
    // A job deciding whether to store its speed decides before or after this.
    let _commit = admin.tests.commit.lock().await;
    let (cancel, job) = admin
        .tests
        .current()
        .as_ref()
        .filter(|c| c.id == id)
        .map(|c| (c.cancel.clone(), Arc::clone(&c.job)))
        .ok_or(Fail::NotFound)?;
    cancel.cancel();
    // A job that already committed its result published it under the commit lock, so
    // this changes nothing then.
    lock(&job).begin_stop();
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests;
