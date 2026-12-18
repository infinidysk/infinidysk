//! Provider speed tests. A test downloads a public test NZB from one provider while
//! nothing else uses the providers, and stops when playback starts. It records the speed
//! it measured and never changes the settings.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use futures_util::StreamExt as _;
use futures_util::stream::FuturesUnordered;
use infinidysk_db::Db;
use infinidysk_nntp::{
    Downloads, Endpoint, Error as NntpError, Pool, PoolConfig, ProviderRoute, Usage,
};
use infinidysk_queue::nzb;
use serde::{Deserialize, Serialize};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::admin::{Admin, ApiError, Fail};
use crate::app;
use crate::config;
use crate::metrics::unix_ms;

mod budget;
mod policy;
mod window;
mod workload;

use workload::{Corpus, Cursor, MANIFEST, MANIFEST_MAX, Workload};

/// How long running work gets to finish before a test gives up as busy.
const DRAIN: Duration = Duration::from_secs(10);
/// Connections ramp up and TCP windows open before the measurement starts. Tests run for
/// a fixed time, cycling through the test articles, so fast links are measured as well as
/// slow ones.
const SPEED_WARMUP: Duration = Duration::from_secs(5);
const SPEED_WINDOW: Duration = Duration::from_secs(20);
/// Config key of the latest speed per provider; not part of [`config::Settings`], so
/// recording one never rebuilds the provider pools.
const SPEEDS_KEY: &str = "provider_speeds";
const MB: f64 = 1_000_000.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum RunState {
    Pending,
    Running,
    Done,
    Failed,
    Cancelled,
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

#[derive(Clone, Serialize, ToSchema)]
pub struct Job {
    id: Uuid,
    state: RunState,
    /// The route every provider in the job is tested on: the one in effect at the start.
    route: Route,
    providers: Vec<Run>,
}

/// One provider's part of a job.
#[derive(Clone, Serialize, ToSchema)]
pub struct Run {
    provider_id: Uuid,
    name: String,
    state: RunState,
    /// What the test is doing now.
    phase: String,
    /// Connections the test opens.
    connections: usize,
    /// Speed test progress and result.
    sample: Option<Sample>,
    error: Option<String>,
}

/// NNTP data received in a timed run: a warm-up, then the measured window.
#[derive(Clone, Copy, Debug, Default, Serialize, ToSchema)]
pub struct Sample {
    depth: usize,
    /// NNTP bytes received since the first request, warm-up included; they count against
    /// the quota.
    bytes: u64,
    elapsed_ms: u64,
    /// Planned length of the run, warm-up included.
    duration_ms: u64,
    /// Still warming up; `mb_per_s` is then the rate since the start.
    warming: bool,
    articles: usize,
    failed: usize,
    /// Decimal MB per second of NNTP data received during the measured window; since
    /// the start while warming up.
    mb_per_s: f64,
}

#[derive(Clone, Serialize, Deserialize, ToSchema)]
pub struct Speed {
    /// Decimal MB per second of NNTP data received during the measured window.
    mb_per_s: f64,
    /// Unix milliseconds.
    at: i64,
    /// How the test reached the provider; absent on results saved before it was recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    route: Option<Route>,
}

#[derive(Serialize, ToSchema)]
pub struct TestStatus {
    /// The running or last job since start.
    job: Option<Job>,
    /// Latest speed test result by provider id.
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
    /// Test articles of the test NZB, fetched once.
    manifest: tokio::sync::Mutex<Option<Arc<Corpus>>>,
    http: reqwest::Client,
    db: Db,
}

struct Current {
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
            .user_agent(crate::fetch::USER_AGENT)
            .timeout(Duration::from_secs(30))
            .https_only(true)
            .redirect(reqwest::redirect::Policy::limited(3))
            .build()?;
        Ok(Self {
            current: Mutex::default(),
            speeds: Mutex::new(speeds),
            manifest: tokio::sync::Mutex::default(),
            http,
            db,
        })
    }

    async fn manifest(&self) -> Result<Arc<Corpus>, String> {
        let mut cached = self.manifest.lock().await;
        if let Some(ids) = &*cached {
            return Ok(Arc::clone(ids));
        }
        let failed = |e: reqwest::Error| format!("could not download the test NZB: {e}");
        let mut response = self
            .http
            .get(MANIFEST)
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

    async fn record(&self, id: Uuid, mb_per_s: f64, route: Route) {
        let json = {
            let mut speeds = self.speeds.lock().unwrap_or_else(PoisonError::into_inner);
            speeds.insert(
                id,
                Speed {
                    mb_per_s,
                    at: unix_ms(std::time::SystemTime::now()),
                    route: Some(route),
                },
            );
            serde_json::to_string(&*speeds)
        };
        let stored = match json {
            Ok(json) => self
                .db
                .write_config(&[(SPEEDS_KEY, &json)], &[])
                .await
                .map_err(|e| e.to_string()),
            Err(e) => Err(e.to_string()),
        };
        if let Err(reason) = stored {
            tracing::warn!(%reason, "could not store the provider speed");
        }
    }

    fn status(&self) -> TestStatus {
        let job = self
            .current
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .map(|c| lock(&c.job).clone());
        TestStatus {
            job,
            speeds: self
                .speeds
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone(),
            previews: HashMap::new(),
        }
    }
}

fn lock(job: &Mutex<Job>) -> std::sync::MutexGuard<'_, Job> {
    job.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Starts a speed test of one saved provider, enabled or not, at its saved settings. The
/// test records the speed and changes no setting.
#[utoipa::path(post, path = "/api/v1/providers/{id}/speed-test", tag = "settings",
    params(("id" = Uuid, Path)),
    responses((status = 202, body = Started), (status = 404, body = ApiError),
        (status = 409, body = ApiError, description = "A test is already running")))]
pub async fn post_speed_test(
    State(admin): State<Arc<Admin>>,
    Path(id): Path<Uuid>,
) -> Result<(StatusCode, Json<Started>), Fail> {
    let provider = admin
        .config
        .read()
        .await
        .settings()
        .providers
        .iter()
        .find(|p| p.id == id)
        .cloned()
        .ok_or(Fail::NotFound)?;
    start(&admin, vec![provider])
}

/// The running or last test job, the latest speed of each provider, and what a speed
/// test of each provider would run under.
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

/// Stops the running test job.
#[utoipa::path(delete, path = "/api/v1/provider-tests", tag = "settings",
    responses((status = 204)))]
pub async fn delete_provider_tests(State(admin): State<Arc<Admin>>) -> StatusCode {
    if let Some(current) = &*admin
        .tests
        .current
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
    {
        current.cancel.cancel();
    }
    StatusCode::NO_CONTENT
}

fn start(
    admin: &Arc<Admin>,
    providers: Vec<config::Provider>,
) -> Result<(StatusCode, Json<Started>), Fail> {
    let mut current = admin
        .tests
        .current
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if current
        .as_ref()
        .is_some_and(|c| lock(&c.job).state == RunState::Running)
    {
        return Err(Fail::Conflict(
            "a provider test is already running".to_owned(),
        ));
    }
    let id = Uuid::now_v7();
    let route = admin.live.route();
    let job = Arc::new(Mutex::new(Job {
        id,
        state: RunState::Running,
        route: Route::of(&route.1),
        providers: providers
            .iter()
            .map(|p| Run {
                provider_id: p.id,
                name: if p.name.is_empty() {
                    p.hostname.clone()
                } else {
                    p.name.clone()
                },
                state: RunState::Pending,
                phase: String::new(),
                connections: p.max_connections.into(),
                sample: None,
                error: None,
            })
            .collect(),
    }));
    let cancel = admin.cancel.child_token();
    *current = Some(Current {
        job: Arc::clone(&job),
        cancel: cancel.clone(),
    });
    drop(current);
    let test = Test {
        generation: route.0,
        proxy: route.1,
        cancel,
    };
    tokio::spawn(run(Arc::clone(admin), job, test, providers));
    Ok((StatusCode::ACCEPTED, Json(Started { id })))
}

/// What a job tests, on which route, and what stops it.
struct Test {
    /// [`Live::route`](crate::app::Live::route) provider generation when the job started.
    generation: u64,
    proxy: ProviderRoute,
    cancel: CancellationToken,
}

async fn run(
    admin: Arc<Admin>,
    job: Arc<Mutex<Job>>,
    test: Test,
    providers: Vec<config::Provider>,
) {
    let Test {
        generation,
        ref proxy,
        ref cancel,
    } = test;
    let mut changes = admin.live.provider_changes();
    let edit = |index: usize, f: &dyn Fn(&mut Run)| f(&mut lock(&job).providers[index]);
    edit(0, &|r| "downloading the test NZB".clone_into(&mut r.phase));
    let corpus = tokio::select! {
        biased;
        reason = test_cancelled(cancel, &mut changes, generation) => {
            let mut job = lock(&job);
            job.state = RunState::Cancelled;
            for run in &mut job.providers {
                run.state = RunState::Cancelled;
                run.phase.clear();
                run.error = Some(reason.to_owned());
            }
            drop(job);
            return;
        }
        corpus = admin.tests.manifest() => corpus,
    };
    let corpus = match corpus {
        Ok(corpus) => corpus,
        Err(reason) => {
            tracing::warn!(%reason, "provider test failed");
            let mut job = lock(&job);
            job.state = RunState::Failed;
            for r in &mut job.providers {
                r.state = RunState::Failed;
                r.phase.clear();
                r.error = Some(reason.clone());
            }
            drop(job);
            return;
        }
    };
    let (articles, median_bytes) = (corpus.len(), corpus.median_bytes());
    let workload = Arc::new(Workload::new(corpus, Workload::random_seed()));
    tracing::debug!(
        seed = workload.seed(),
        articles,
        median_bytes,
        "provider test articles"
    );

    let mut state = RunState::Done;
    for (index, provider) in providers.iter().enumerate() {
        if cancel.is_cancelled() || *changes.borrow() != generation {
            state = RunState::Cancelled;
        }
        if state == RunState::Cancelled {
            edit(index, &|r| r.state = RunState::Cancelled);
            continue;
        }
        edit(index, &|r| {
            r.state = RunState::Running;
            "waiting for the providers to be idle".clone_into(&mut r.phase);
        });
        let key = provider.id.to_string();
        let result = match tokio::select! {
            biased;
            reason = test_cancelled(cancel, &mut changes, generation) => Err(Stop::Cancelled(reason)),
            lease = admin.client.exclusive(&key, DRAIN) => lease.ok_or_else(|| Stop::Failed(
                "the providers are busy; try again when nothing is playing or importing".to_owned(),
            )),
        } {
            Err(stop) => Err(stop),
            Ok(lease) => {
                let progress = |sample: Sample| edit(index, &|r| r.sample = Some(sample));
                edit(index, &|r| {
                    "measuring download speed".clone_into(&mut r.phase);
                });
                let quota = admin.live.quotas().usage(provider.id);
                let cursor = workload.cursor();
                let measured = measure(provider, proxy, &quota, &cursor, &progress);
                let result = tokio::select! {
                    biased;
                    reason = test_cancelled(cancel, &mut changes, generation) => Err(Stop::Cancelled(reason)),
                    () = lease.token().cancelled() => Err(Stop::Cancelled("playback started")),
                    result = measured => result.map_err(Stop::Failed),
                };
                let exposure = cursor.exposure();
                if exposure.repeats > 0 {
                    tracing::info!(
                        repeats = exposure.repeats,
                        drawn = exposure.drawn,
                        "the test downloaded some test articles twice; the provider may have served them from a cache"
                    );
                }
                result
            }
        };
        // A change during the sample, even one undone since, keeps it from being saved.
        let result = result.and_then(|sample| {
            if *changes.borrow() == generation {
                Ok(sample)
            } else {
                Err(Stop::Cancelled(CHANGED))
            }
        });
        let outcome = match result {
            Ok(sample) => {
                let route = lock(&job).route;
                admin
                    .tests
                    .record(provider.id, sample.mb_per_s, route)
                    .await;
                Ok(())
            }
            Err(stop) => Err(stop),
        };
        let name = lock(&job).providers[index].name.clone();
        match outcome {
            Ok(()) => edit(index, &|r| r.state = RunState::Done),
            Err(Stop::Failed(reason)) => {
                tracing::warn!(provider = %name, %reason, "provider test failed");
                state = RunState::Failed;
                edit(index, &|r| {
                    r.state = RunState::Failed;
                    r.error = Some(reason.clone());
                });
            }
            Err(Stop::Cancelled(reason)) => {
                tracing::info!(provider = %name, %reason, "provider test stopped");
                state = RunState::Cancelled;
                edit(index, &|r| {
                    r.state = RunState::Cancelled;
                    r.error = Some(reason.to_owned());
                });
            }
        }
        edit(index, &|r| r.phase.clear());
    }
    lock(&job).state = state;
}

enum Stop {
    Failed(String),
    /// By the user, playback or shutdown.
    Cancelled(&'static str),
}

/// Why a test stopped when a provider, proxy, download limit or quota edit, or a usage
/// reset, counted a new provider generation.
const CHANGED: &str = "the provider settings or quota usage changed";

async fn test_cancelled(
    cancel: &CancellationToken,
    changes: &mut watch::Receiver<u64>,
    generation: u64,
) -> &'static str {
    tokio::select! {
        () = cancel.cancelled() => "cancelled",
        () = provider_changed(changes, generation) => CHANGED,
    }
}

/// Ends once the provider generation is no longer `generation`, also when an edit was
/// undone since.
async fn provider_changed(changes: &mut watch::Receiver<u64>, generation: u64) {
    if changes.wait_for(|now| *now != generation).await.is_err() {
        std::future::pending::<()>().await;
    }
}

/// Measures `provider` at its saved connections and pipeline depth.
async fn measure(
    provider: &config::Provider,
    proxy: &ProviderRoute,
    quota: &Arc<Usage>,
    cursor: &Cursor,
    progress: &(dyn Fn(Sample) + Sync),
) -> Result<Sample, String> {
    let endpoint = app::endpoint(provider, proxy).map_err(|e| e.to_string())?;
    let connections = usize::from(provider.max_connections);
    let depth = provider.pipeline_depth.into();
    let timing = (SPEED_WARMUP, SPEED_WINDOW);
    sample(
        endpoint,
        quota,
        connections,
        depth,
        cursor,
        timing,
        progress,
    )
    .await
}

/// Ends every test connection when the sample stops, finished or not.
struct Abort<'a>(&'a Pool);

impl Drop for Abort<'_> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Bytes this test's connections had read, and when.
#[derive(Clone, Copy)]
struct Reading {
    at: Instant,
    bytes: u64,
}

impl Reading {
    fn of(meter: &Usage) -> Self {
        Self {
            at: Instant::now(),
            bytes: meter.used(),
        }
    }

    /// Decimal MB per second from `self` to `to`.
    fn rate_to(self, to: Self) -> f64 {
        rate(to.bytes - self.bytes, to.at.duration_since(self.at))
    }
}

/// Downloads the cursor's articles through a pool of its own, with
/// `connections × depth` requests in flight, for `warmup` then `window`. Rates the NNTP
/// bytes its own connections read between two readings, so yEnc framing and the article
/// the window cuts off count, and TLS overhead does not. Those bytes count against
/// `quota` too. Prewarmed connections log in before the run; one opened later logs in
/// inside it. Stops early once the provider's quota is used up.
#[allow(clippy::significant_drop_tightening)] // False positive: `_abort` borrows `pool` to the end.
async fn sample(
    endpoint: Endpoint,
    quota: &Arc<Usage>,
    connections: usize,
    depth: usize,
    cursor: &Cursor,
    (warmup, window): (Duration, Duration),
    progress: &(dyn Fn(Sample) + Sync),
) -> Result<Sample, String> {
    let config = PoolConfig {
        max_connections: connections,
        pipeline_depth: depth,
        idle_timeout: warmup + window,
        min_connections: connections,
    };
    // Only this pool's connections add to `meter`; production traffic on the provider
    // adds to `quota` alone.
    let meter = Arc::new(Usage::within(Arc::clone(quota)));
    let endpoint = endpoint.with_usage(Arc::clone(&meter));
    let pool = Pool::new(endpoint, config, Downloads::new(connections * depth))
        .map_err(|e| e.to_string())?;
    let _abort = Abort(&pool);
    let used_up = || Err("the provider's download quota is used up".to_owned());
    if pool.exhausted() {
        return used_up();
    }
    pool.prewarm(connections).await;
    let in_flight = connections * depth;
    let mut fetches = FuturesUnordered::new();
    // Nothing is requested before the first poll below, so `opened` holds no article bytes.
    fetches.extend((0..in_flight).map(|_| pool.body(&cursor.next_body().article.id)));
    let opened = Reading::of(&meter);
    let warm = tokio::time::sleep_until((opened.at + warmup).into());
    let deadline = tokio::time::sleep_until((opened.at + warmup + window).into());
    tokio::pin!(warm, deadline);
    let mut sample = Sample {
        depth,
        duration_ms: millis(warmup + window),
        warming: true,
        ..Sample::default()
    };
    // Taken when the warm-up actually ended, so a late wake-up does not stretch the window.
    let mut warmed = None;
    let mut last_error = None;
    let end = loop {
        let now = tokio::select! {
            biased;
            () = &mut warm, if warmed.is_none() => {
                // Also this round's reading: a second one, nanoseconds later, would rate
                // one socket read over almost no time.
                let now = Reading::of(&meter);
                warmed = Some(now);
                sample.warming = false;
                now
            }
            () = &mut deadline => break Reading::of(&meter),
            Some(next) = fetches.next() => {
                match next {
                    Ok(_) => sample.articles += 1,
                    // The pool's last connect failure names the proxy when that failed.
                    Err(NntpError::Unavailable) => {
                        return Err(pool.connect_error().map_or_else(
                            || "cannot connect to the provider; the log has the reason".to_owned(),
                            |reason| reason.to_string(),
                        ));
                    }
                    Err(error @ (NntpError::Proxy(_) | NntpError::Tunnel(_))) => {
                        return Err(error.connect_problem());
                    }
                    Err(
                        error @ (NntpError::AuthRejected { .. }
                        | NntpError::ConnectionLimit { .. }),
                    ) => return Err(error.connect_problem()),
                    Err(error) => {
                        sample.failed += 1;
                        last_error = Some(error);
                    }
                }
                if pool.exhausted() {
                    return used_up();
                }
                fetches.push(pool.body(&cursor.next_body().article.id));
                Reading::of(&meter)
            }
        };
        sample.bytes = now.bytes - opened.bytes;
        sample.elapsed_ms = millis(now.at.duration_since(opened.at));
        sample.mb_per_s = warmed.unwrap_or(opened).rate_to(now);
        progress(sample);
    };
    sample.bytes = end.bytes - opened.bytes;
    sample.elapsed_ms = millis(end.at.duration_since(opened.at));
    sample.mb_per_s = warmed.unwrap_or(opened).rate_to(end);
    if sample.articles == 0 || sample.failed * 10 > sample.articles + sample.failed {
        let reason = last_error.map_or_else(|| "no article arrived".to_owned(), |e| e.to_string());
        return Err(format!(
            "{} of {} test articles failed: {reason}",
            sample.failed,
            sample.articles + sample.failed
        ));
    }
    // The final reading can hold bytes no progress update showed, such as the cut-off
    // article's.
    progress(sample);
    Ok(sample)
}

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

#[allow(clippy::cast_precision_loss)] // Byte counts stay far below 2^52.
fn rate(bytes: u64, elapsed: Duration) -> f64 {
    let secs = elapsed.as_secs_f64();
    if secs > 0.0 {
        bytes as f64 / MB / secs
    } else {
        0.0
    }
}

#[cfg(test)]
mod tests {
    use infinidysk_nntp::TlsMode;
    use infinidysk_testkit::{Corpus, LoopbackServer};

    use super::*;

    #[tokio::test]
    async fn a_change_undone_since_still_stops_the_test() {
        let (tx, mut rx) = watch::channel(3);
        let mut waiting = Box::pin(provider_changed(&mut rx, 3));
        assert!(futures_util::poll!(&mut waiting).is_pending());
        // Off and on again: the same proxy settings, but a new route generation.
        tx.send_modify(|generation| *generation += 2);
        tokio::time::timeout(Duration::from_secs(1), waiting)
            .await
            .expect("a newer generation ends the wait");
    }

    #[test]
    fn speeds_saved_before_routes_were_recorded_still_load() {
        let old: HashMap<Uuid, Speed> = serde_json::from_str(&format!(
            r#"{{"{}":{{"mb_per_s":12.5,"at":1}}}}"#,
            Uuid::nil()
        ))
        .unwrap_or_default();
        assert!(old[&Uuid::nil()].route.is_none());
        let new = Speed {
            mb_per_s: 1.0,
            at: 2,
            route: Some(Route::Socks5),
        };
        assert_eq!(
            serde_json::to_value(&new).ok(),
            Some(serde_json::json!({ "mb_per_s": 1.0, "at": 2, "route": "socks5" }))
        );
    }

    /// Two test articles, the provider's quota counter, and a plain endpoint to the server.
    async fn loopback() -> (
        LoopbackServer,
        Vec<infinidysk_testkit::Article>,
        Arc<Usage>,
        Endpoint,
    ) {
        let corpus = Corpus::generate(1025, 2, 100_000);
        let server = LoopbackServer::start(corpus.articles.clone())
            .await
            .expect("the loopback server starts");
        let endpoint = Endpoint::new(
            "127.0.0.1",
            server.addr().port(),
            TlsMode::Plain,
            None,
            Duration::from_secs(5),
        )
        .expect("a plain loopback endpoint is valid");
        (
            server,
            corpus.articles,
            Arc::new(Usage::default()),
            endpoint,
        )
    }

    /// A cursor over the loopback articles, and the two in the order it hands them out.
    fn cursor(
        articles: &[infinidysk_testkit::Article],
    ) -> (Cursor, [&infinidysk_testkit::Article; 2]) {
        let corpus = Arc::new(
            workload::Corpus::from_segments(articles.iter().map(|a| workload::Article {
                id: a.message_id.clone(),
                bytes: u32::try_from(a.wire.len()).expect("a test article is small"),
            }))
            .expect("the loopback articles are test articles"),
        );
        let order = |workload: Workload| {
            let cursor = Arc::new(workload).cursor();
            [(); 2].map(|()| cursor.next_body().article.id.clone())
        };
        // The same seed walks the same order, so a second workload shows it.
        let ids = order(Workload::new(Arc::clone(&corpus), 1025));
        let ordered = ids.map(|id| {
            articles
                .iter()
                .find(|a| a.message_id == id)
                .expect("the cursor hands out loopback articles")
        });
        (Arc::new(Workload::new(corpus, 1025)).cursor(), ordered)
    }

    fn status_line(id: &str) -> u64 {
        format!("222 0 <{id}> body follows\r\n").len() as u64
    }

    const WARM_UP: Duration = Duration::from_millis(100);

    #[tokio::test]
    async fn the_window_counts_wire_bytes_and_the_article_it_cuts_off() {
        let (server, articles, quota, endpoint) = loopback().await;
        let (cursor, [a, b]) = cursor(&articles);
        // a is held until well after the warm-up, so every byte arrives in the window.
        let (asked, release) = server.hold_article(&a.message_id);
        let held = WARM_UP * 5;
        tokio::spawn(async move {
            let _ = asked.await;
            tokio::time::sleep(held).await;
            let _ = release.send(());
        });
        // b's data lines arrive; its `=yend` trailer is held past the window.
        let (_arrived, _release) = server.hold_trailer(&b.message_id);
        // Production traffic on the same provider while the test runs.
        let shown = Mutex::new(None);
        let production = |update: Sample| {
            quota.set_used(quota.used() + 5_000_000);
            *shown.lock().unwrap_or_else(PoisonError::into_inner) = Some(update);
        };
        // Long enough for a loaded machine to read both articles' data.
        let window = Duration::from_secs(2);
        let sample = sample(
            endpoint,
            &quota,
            1,
            1,
            &cursor,
            (WARM_UP, window),
            &production,
        )
        .await
        .expect("the sample succeeds");

        let cut = b
            .wire
            .windows(5)
            .rposition(|w| w == b"=yend")
            .expect("a yEnc article has a trailer");
        let expected = status_line(&a.message_id)
            + a.wire.len() as u64
            + status_line(&b.message_id)
            + cut as u64;
        assert_eq!(sample.bytes, expected);
        let shown = shown
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner)
            .expect("progress was shown");
        assert_eq!(
            (shown.bytes, shown.mb_per_s.to_bits()),
            (sample.bytes, sample.mb_per_s.to_bits()),
            "the job shows the final sample"
        );
        assert!(expected > 2 * 100_000, "yEnc framing counts");
        assert_eq!((sample.articles, sample.failed), (1, 0));
        assert!(
            quota.used() >= 5_000_000 + expected,
            "the quota counts the test"
        );
        assert!(sample.elapsed_ms >= 2100, "{}", sample.elapsed_ms);
        // The window runs from the warm-up reading, taken on time while a is held.
        let observed = rate(
            expected,
            Duration::from_millis(sample.elapsed_ms).saturating_sub(WARM_UP),
        );
        assert!(
            (sample.mb_per_s - observed).abs() <= observed * 0.02,
            "{} MB/s rated, {observed} MB/s observed",
            sample.mb_per_s
        );
    }

    #[tokio::test]
    async fn bytes_from_the_warm_up_do_not_raise_the_rate() {
        let (server, articles, quota, endpoint) = loopback().await;
        let (cursor, [a, b]) = cursor(&articles);
        // Nothing of b arrives, so all bytes are a's, read during the warm-up.
        let (_arrived, _release) = server.hold_article(&b.message_id);
        let timing = (Duration::from_secs(2), Duration::from_millis(300));
        let sample = sample(endpoint, &quota, 1, 1, &cursor, timing, &|_| {})
            .await
            .expect("the sample succeeds");
        assert_eq!(
            sample.bytes,
            status_line(&a.message_id) + a.wire.len() as u64
        );
        assert!(sample.mb_per_s.abs() < f64::EPSILON, "{}", sample.mb_per_s);
    }
}
