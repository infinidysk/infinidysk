//! One provider's speed test, from admission to its verdict.
//!
//! The runner holds new queue claims, leases the provider's own workers through
//! [`Client::diagnose`](infinidysk_nntp::Client::diagnose), opens a fixed cohort, warms
//! up, measures a [`Window`], drains every reply it is owed and gives the workers back.
//! Every BODY is reserved in the job's [`Ledger`] before it is sent and reconciled
//! exactly once from its completion. A stop of any kind ends the lease at once; owed
//! replies still drain to the job's meter.
//!
//! The NNTP side owns sockets, permits and preemption; this module owns the job: what to
//! send, budgets, the verdict and what is stored.

use std::collections::HashMap;
use std::num::NonZeroU64;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use infinidysk_nntp::{
    Busy, Cleanup, Completion, Diagnostic, DiagnosticRequest, DiagnosticTarget, Error as NntpError,
    OpenPlan, Opening, ProviderRoute, Refused as SendRefused, Reserve, Sibling,
};
use infinidysk_queue::{DiagnosticHold, Queue};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use super::budget::{Command, Ledger, Outcome, Refused, Ticket};
use super::policy::{self, Admission};
use super::window::{MEASURED, Reply, Report, STALL, Tick, WARMUP, Window};
use super::workload::{Cursor, Draw, Workload};
use super::{
    Job, LimitEvidence, LimitKind, Percentiles, Phase, Problem, Reason, Run, RunState, Sample,
    Speed, Warning, lock,
};
use crate::admin::Admin;
use crate::config::Settings;
use crate::metrics::unix_ms;

/// Queue hold, background gate and quiescence, in all.
const ACQUIRE: Duration = Duration::from_secs(10);
/// From the first hold to the end of cleanup.
const HARD_LIMIT: Duration = Duration::from_secs(90);
const SECOND: Duration = Duration::from_secs(1);
/// The first pause between queue hold attempts.
const FIRST_HOLD_PAUSE: Duration = Duration::from_millis(100);
const OPEN_PLAN_PARALLEL: usize = 8;
const OPEN_PLAN_STARTS_PER_SECOND: u32 = 20;
/// Progress shows at most this often while articles complete.
const PROGRESS_EVERY: Duration = Duration::from_millis(250);
const MB: f64 = 1_000_000.0;

/// Why a run stopped before its verdict.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Stop {
    Cancelled,
    Shutdown,
    Changed,
    Playback,
    Deadline,
}

impl Stop {
    fn problem(self) -> Problem {
        match self {
            Self::Cancelled => Problem::new(Reason::Cancelled, "stopped"),
            Self::Shutdown => Problem::new(Reason::Shutdown, "the server is shutting down"),
            Self::Changed => Problem::new(
                Reason::SettingsChanged,
                "the provider settings or quota usage changed",
            ),
            Self::Playback => Problem::new(Reason::Playback, "playback started"),
            Self::Deadline => Problem::new(
                Reason::TimeLimit,
                "the test did not finish within 90 seconds",
            ),
        }
    }
}

/// What stops a job besides playback on the providers, which ends the lease itself.
#[derive(Clone)]
pub(super) struct Guard {
    /// The job's own token: `DELETE`, and shutdown through its parent.
    pub job: CancellationToken,
    pub shutdown: CancellationToken,
    /// The provider generation; see [`Live::route`](crate::app::Live::route).
    pub changes: watch::Receiver<u64>,
    pub generation: u64,
    /// Marked by the next tracked read start; see
    /// [`Sessions::watch_while_idle`](infinidysk_vfs::Sessions::watch_while_idle).
    pub playback: watch::Receiver<()>,
}

impl Guard {
    /// A stop already signalled; never waits.
    fn check(&self) -> Option<Stop> {
        if self.shutdown.is_cancelled() {
            Some(Stop::Shutdown)
        } else if self.job.is_cancelled() {
            Some(Stop::Cancelled)
        } else if *self.changes.borrow() != self.generation {
            Some(Stop::Changed)
        } else {
            match self.playback.has_changed() {
                Ok(false) => None,
                Ok(true) => Some(Stop::Playback),
                Err(_) => Some(Stop::Shutdown),
            }
        }
    }

    /// Waits for the next stop.
    async fn wait(&mut self) -> Stop {
        let generation = self.generation;
        tokio::select! {
            biased;
            () = self.shutdown.cancelled() => Stop::Shutdown,
            () = self.job.cancelled() => Stop::Cancelled,
            changed = self.changes.wait_for(|now| *now != generation) => {
                if changed.is_ok() {
                    Stop::Changed
                } else {
                    // The settings are gone with the server.
                    Stop::Shutdown
                }
            }
            read = self.playback.changed() => {
                if read.is_ok() { Stop::Playback } else { Stop::Shutdown }
            }
        }
    }
}

/// The first stop of a run. Cancelling `token` ends the lease, if any.
#[derive(Default)]
pub(super) struct Stops {
    pub token: CancellationToken,
    why: OnceLock<Stop>,
}

impl Stops {
    pub fn stop(&self, why: Stop) {
        let _ = self.why.set(why);
        self.token.cancel();
    }

    pub fn why(&self) -> Option<Stop> {
        self.why.get().copied()
    }

    fn problem(&self) -> Problem {
        self.why().unwrap_or(Stop::Cancelled).problem()
    }
}

/// How the target and its likely siblings keep playback capacity during the test.
pub(super) struct Roles {
    reserve: Reserve,
    siblings: Vec<Sibling>,
}

impl Roles {
    /// Enabled entries of the first priority level keep a primary's reserve, later
    /// levels a fallback's. A disabled target and disabled siblings run no pool.
    pub fn of(settings: &Settings, admission: &Admission) -> Self {
        let primary = policy::primary_priority(settings);
        let role = |id| {
            settings
                .providers
                .iter()
                .find(|p| p.id == id)
                .map_or(Reserve::None, |p| policy::reserve_for(p, primary))
        };
        Self {
            reserve: role(admission.provider.id),
            siblings: admission
                .account
                .siblings
                .iter()
                // A disabled sibling can still have sockets on a retired route.
                .map(|m| Sibling {
                    key: m.id.to_string(),
                    reserve: role(m.id),
                })
                .collect(),
        }
    }
}

/// What a job runs with, snapshotted under the settings read guard.
pub(super) struct Start {
    pub admission: Admission,
    pub route: ProviderRoute,
    pub roles: Roles,
    pub guard: Guard,
}

/// Runs the job to its end, cleanup included, and records the outcome.
pub(super) async fn run(admin: Arc<Admin>, job: Arc<Mutex<Job>>, start: Start) {
    let stops = Arc::new(Stops::default());
    let done = CancellationToken::new();
    let (deadline_tx, deadline_rx) = watch::channel(None);
    {
        let mut job = lock(&job);
        // `DELETE` may have marked it stopping already.
        if job.state == RunState::Pending {
            job.state = RunState::Running;
        }
        job.providers[0].state = job.state;
    }
    let watcher = watch_stops(
        &admin,
        start.guard.clone(),
        Arc::clone(&stops),
        deadline_rx,
        done.clone(),
        Arc::clone(&job),
    );
    let work = async {
        let job_cx = Cx {
            admin: &admin,
            job: &job,
            stops: &stops,
        };
        let id = start.admission.provider.id;
        let guard = start.guard.clone();
        let outcome = provider(&job_cx, start, &deadline_tx).await;
        let outcome = match outcome {
            // A stop during cleanup still voids the speed.
            Ok(_) | Err(_) if stops.why().is_some() => Err(stops.problem()),
            Ok(verified) => commit(&job_cx, &guard, id, verified).await,
            Err(problem) => Err(problem),
        };
        done.cancel();
        outcome
    };
    let ((), outcome) = tokio::join!(watcher, work);
    let name = lock(&job).providers[0].name.clone();
    let state = match &outcome {
        Ok(()) => RunState::Done,
        Err(problem) => {
            let cancelled = matches!(
                problem.reason,
                Reason::Cancelled | Reason::Shutdown | Reason::SettingsChanged | Reason::Playback
            );
            if cancelled {
                tracing::info!(provider = %name, reason = %problem.detail, "provider test stopped");
                RunState::Cancelled
            } else {
                tracing::warn!(provider = %name, reason = %problem.detail, "provider test failed");
                RunState::Failed
            }
        }
    };
    let mut job = lock(&job);
    let run = &mut job.providers[0];
    if state != RunState::Done
        && let Some(sample) = &mut run.sample
    {
        // Only a run that ends with a verdict shows its window's speed.
        sample.mb_per_s = None;
    }
    run.state = state;
    run.phase = None;
    run.error = outcome.err();
    job.state = state;
}

/// Ends with the first stop and records it; `done` ends it quietly. Records under the
/// commit lock, as `DELETE` does, so a stop either lands before [`commit`] checks for
/// one or finds the job already ended and changes nothing.
async fn watch_stops(
    admin: &Admin,
    mut guard: Guard,
    stops: Arc<Stops>,
    mut deadline: watch::Receiver<Option<tokio::time::Instant>>,
    done: CancellationToken,
    job: Arc<Mutex<Job>>,
) {
    let mut armed = true;
    let why = loop {
        let at = *deadline.borrow_and_update();
        tokio::select! {
            biased;
            () = done.cancelled() => return,
            why = guard.wait() => break why,
            () = sleep_until(at) => break Stop::Deadline,
            changed = deadline.changed(), if armed => armed = changed.is_ok(),
        }
    };
    // Only `DELETE`, which stops the job anyway, or this job's own commit holds the
    // lock; the lease is over before the commit takes it.
    let _commit = admin.tests.commit.lock().await;
    let mut job = lock(&job);
    if !job.state.ended() {
        stops.stop(why);
        job.begin_stop();
    }
}

async fn sleep_until(at: Option<tokio::time::Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

fn edit(job: &Mutex<Job>, f: impl FnOnce(&mut Run)) {
    f(&mut lock(job).providers[0]);
}

struct Cx<'a> {
    admin: &'a Arc<Admin>,
    job: &'a Arc<Mutex<Job>>,
    stops: &'a Arc<Stops>,
}

impl Cx<'_> {
    fn edit(&self, f: impl FnOnce(&mut Run)) {
        edit(self.job, f);
    }

    fn phase(&self, phase: Phase) {
        self.edit(|run| run.phase = Some(phase));
    }
}

/// A run that measured a speed the verdict accepts.
struct Verified {
    speed: Speed,
    store: bool,
}

/// Admission, lease, measurement and cleanup of the job's provider.
#[expect(
    clippy::significant_drop_tightening,
    reason = "false positive: `finish` consumes the lease; early returns drop it at once"
)]
async fn provider(
    cx: &Cx<'_>,
    start: Start,
    deadline: &watch::Sender<Option<tokio::time::Instant>>,
) -> Result<Verified, Problem> {
    let Cx { admin, stops, .. } = *cx;
    let target = target(cx, &start)?;
    let admission = start.admission;
    let provider = &admission.provider;
    cx.phase(Phase::Preparing);
    let corpus = tokio::select! {
        biased;
        () = stops.token.cancelled() => return Err(stops.problem()),
        corpus = admin.tests.manifest() => corpus.map_err(|e| Problem::new(Reason::TestNzb, e))?,
    };
    let (workload_len, median_bytes) = (corpus.len(), corpus.median_bytes());
    let min_body = corpus
        .articles()
        .iter()
        .map(|a| Command::Body(a).reservation())
        .min()
        .unwrap_or(0);
    let workload = Arc::new(Workload::new(corpus, Workload::random_seed()));
    tracing::debug!(
        seed = workload.seed(),
        articles = workload_len,
        median_bytes,
        "provider test articles"
    );
    let cursor = workload.cursor();
    let used_up = || {
        Problem::new(
            Reason::Quota,
            "the download quota of this provider or one that likely shares its account is used up",
        )
    };
    let budget = NonZeroU64::new(admission.budget_bytes).ok_or_else(used_up)?;
    let ledger = Ledger::new(admission.account, budget).map_err(|_| used_up())?;
    lock(cx.job).budget_bytes = ledger.budget();
    let depth = crate::app::pipeline_depth(provider);
    let plan = OpenPlan {
        connections: usize::from(provider.max_connections),
        parallel: OPEN_PLAN_PARALLEL,
        starts_per_second: OPEN_PLAN_STARTS_PER_SECOND,
    };
    cx.phase(Phase::Waiting);
    let acquire = tokio::time::Instant::now() + ACQUIRE;
    let hold = hold_queue(&admin.queue, acquire, stops).await?;
    let hard = tokio::time::Instant::now() + HARD_LIMIT;
    deadline.send_replace(Some(hard));
    let request = DiagnosticRequest {
        target,
        siblings: start.roles.siblings,
        depth,
        meter: Arc::clone(ledger.meter()),
        uncapped: admission.ignore_download_limit,
        wait: acquire.saturating_duration_since(tokio::time::Instant::now()),
        cancel: stops.token.clone(),
    };
    let mut diagnostic = admin
        .client
        .diagnose(request)
        .await
        .map_err(|busy| match busy {
            Busy::Playback => {
                stops.stop(Stop::Playback);
                stops.problem()
            }
            Busy::Cancelled => stops.problem(),
            busy => Problem::new(Reason::Busy, busy.to_string()),
        })?;
    // A read can start, or the settings change, while the lease waited.
    if let Some(why) = start.guard.check() {
        stops.stop(why);
        return Err(stops.problem());
    }

    // Imports could have spent quota during the wait. Admit only after the
    // gate is held, with the latest balances for every entry on this account.
    // Both stages can spend bytes even on a failed test. Reserve for every
    // possible attempt and goodbye before the first dial, then settle actuals.
    let reserve = |command| {
        ledger.admit(command).map_err(|reason| match reason {
            Refused::Quota => used_up(),
            _ => Problem::new(
                Reason::Budget,
                "the budget does not cover opening and closing the connections",
            ),
        })
    };
    let setup = reserve(Command::Setup(plan.max_attempts()))?;
    let mut quit = reserve(Command::Quit(plan.connections))?;

    cx.phase(Phase::Opening);
    let opening = diagnostic.open(plan).await;
    // Cleanup says QUIT on the cohort at most: the reserve stays in production, and
    // nothing joins the cohort after it opened. Free the rest for test articles.
    quit.shrink(Command::Quit(opening.tested));
    let setup_result = setup.finish(Outcome::Complete {
        bytes: opening.setup_bytes,
    });
    cx.edit(|run| {
        run.received_bytes = ledger.meter().used();
        run.peak_open_connections = Some(opening.peak_open);
        run.reserved_connections = Some(opening.reserved);
        run.tested_connections = Some(opening.tested);
        run.limit_evidence = Some(limit_evidence(&opening));
    });
    let measured = if opening.ended {
        Err(Halt::Ended)
    } else if setup_result.is_err() {
        Err(fail(
            Reason::InvalidReply,
            "the provider sent more setup data than reserved",
        ))
    } else if opening.tested == 0 {
        let detail = opening.failures.last().map_or_else(
            || "no connection to the provider opened".to_owned(),
            |f| f.reason.clone(),
        );
        Err(Halt::Fail(Problem::new(Reason::Connect, detail)))
    } else if let Err(halt) = check_pipeline_budget(&opening, &ledger, min_body) {
        Err(halt)
    } else if let Err(halt) = preflight(&mut diagnostic, &opening, &ledger, &cursor, hard).await {
        Err(halt)
    } else {
        let mut progress = |phase, sample| {
            cx.edit(|run| {
                run.received_bytes = ledger.meter().used();
                run.phase = Some(phase);
                run.sample = Some(sample);
            });
        };
        Ok(measure(
            &mut diagnostic,
            &opening,
            &ledger,
            &cursor,
            hard,
            &mut progress,
        )
        .await)
    };
    if diagnostic.preempted() {
        stops.stop(Stop::Playback);
    }

    cx.phase(Phase::CleaningUp);
    // The sampler reconciles its last outstanding reply before cleanup.
    let before_close = ledger.meter().used();
    let cleanup = tokio::time::timeout_at(hard, diagnostic.finish()).await;
    if cleanup.as_ref().is_ok_and(|c| c.preempted) {
        // Ended by a stop already recorded, or by playback during cleanup.
        stops.stop(Stop::Playback);
    }
    drop(hold);
    let quit_result = quit.finish(Outcome::Complete {
        bytes: ledger.meter().used().saturating_sub(before_close),
    });
    let spend = ledger.spend();
    let repeats = cursor.exposure().repeats;
    // The window's evidence, also when the run gives no speed; see `run` for the rate.
    let report = measured.as_ref().ok().and_then(|m| m.report.as_ref());
    cx.edit(|run| {
        run.received_bytes = spend.received;
        if let Some(sample) = &mut run.sample {
            finish_sample(sample, report, repeats);
        }
    });
    if stops.why().is_some() {
        return Err(stops.problem());
    }
    let Ok(cleanup) = cleanup else {
        return Err(Stop::Deadline.problem());
    };
    if quit_result.is_err() || spend.received > spend.budget {
        return Err(Problem::new(
            Reason::InvalidReply,
            "the provider sent more data than reserved",
        ));
    }
    let measurement = match measured {
        Ok(measurement) => measurement,
        Err(Halt::Ended) => return Err(stops.problem()),
        Err(Halt::Fail(problem)) => return Err(problem),
    };
    if let Some(halt) = measurement.halt {
        return Err(match halt {
            Halt::Ended => stops.problem(),
            Halt::Fail(problem) => problem,
        });
    }
    let verdict =
        verdict(&opening, depth, &measurement, &cleanup, repeats).map(|(speed, mut warnings)| {
            // A reply whose end was never seen may still be counted by the provider.
            if (spend.reconciled.abandoned > 0
                || spend.open != 0
                || !cleanup.completions.is_empty())
                && !warnings.contains(&Warning::CleanupUnverified)
            {
                warnings.push(Warning::CleanupUnverified);
            }
            (speed, warnings)
        });
    cx.edit(|run| {
        run.sustained_connections = measurement.report.as_ref().map(|r| r.sustained);
        if let Ok((_, warnings)) = &verdict {
            run.warnings.clone_from(warnings);
        }
    });
    let (mb_per_s, warnings) = verdict?;
    let store = !warnings.iter().any(|w| {
        matches!(
            w,
            Warning::SingleConnection | Warning::PermitsLimited | Warning::CleanupUnverified
        )
    });
    let sustained = measurement.report.as_ref().map(|r| r.sustained);
    Ok(Verified {
        speed: Speed {
            mb_per_s,
            at: unix_ms(std::time::SystemTime::now()),
            route: Some(admission.route),
            depth: Some(opening.depth),
            configured_connections: Some(opening.configured),
            peak_open_connections: Some(opening.peak_open),
            reserved_connections: Some(opening.reserved),
            tested_connections: Some(opening.tested),
            sustained_connections: sustained,
            limit_evidence: Some(limit_evidence(&opening).kind),
            limit_mb_per_s: admission.limit_mb_per_s,
            repeats: Some(repeats),
            ignore_download_limit: Some(admission.ignore_download_limit),
            corpus_seed: Some(workload.seed().to_string()),
        },
        store,
    })
}

/// Stores a verified speed, when it is one to store, unless anything stopped the job
/// first, and publishes the job as done. Under the settings read guard and the commit
/// lock, so no settings save or cancellation lands between the last check and the
/// write, and a `DELETE` after it finds the job ended.
async fn commit(
    cx: &Cx<'_>,
    guard: &Guard,
    id: uuid::Uuid,
    verified: Verified,
) -> Result<(), Problem> {
    let Verified { speed, store } = verified;
    let tests = &cx.admin.tests;
    let settings = cx.admin.config.read().await;
    let commit = tests.commit.lock().await;
    if let Some(why) = guard.check() {
        cx.stops.stop(why);
    }
    if cx.stops.why().is_some() {
        return Err(cx.stops.problem());
    }
    let stored = if store {
        Some(tests.store(id, speed).await)
    } else {
        None
    };
    if let Some(Err(reason)) = &stored {
        tracing::warn!(%reason, "could not store the provider speed");
    }
    {
        let mut job = lock(cx.job);
        let run = &mut job.providers[0];
        match stored {
            Some(Ok(())) => run.saved = true,
            Some(Err(_)) => run.warnings.push(Warning::NotStored),
            None => {}
        }
        run.state = RunState::Done;
        run.phase = None;
        job.state = RunState::Done;
    }
    drop(commit);
    drop(settings);
    Ok(())
}

/// The lease target: the provider's production pool, or a pool of its own for a
/// disabled entry.
fn target(cx: &Cx<'_>, start: &Start) -> Result<DiagnosticTarget, Problem> {
    let provider = &start.admission.provider;
    let key = provider.id.to_string();
    if provider.enabled {
        return Ok(DiagnosticTarget::Enabled {
            key,
            reserve: start.roles.reserve,
        });
    }
    let endpoint = crate::app::endpoint(provider, &start.route)
        .map_err(|e| Problem::new(Reason::Connect, e.connect_problem()))?
        .with_usage(cx.admin.live.quotas().usage(provider.id))
        // Detached replies may still drain when playback starts. Share the limit
        // through handover. The job's uncapped flag applies only to its own reads.
        .with_bandwidth(Arc::clone(cx.admin.live.bandwidth()));
    Ok(DiagnosticTarget::Detached {
        key,
        endpoint,
        max_connections: provider.max_connections.into(),
        weight_large: infinidysk_core::experiment("weight-large"),
    })
}

/// Holds new queue claims, retrying with backoff until `until`.
async fn hold_queue<'q>(
    queue: &'q Queue,
    until: tokio::time::Instant,
    stops: &Stops,
) -> Result<DiagnosticHold<'q>, Problem> {
    let busy = || Problem::new(Reason::Busy, "the import queue did not become idle in time");
    let mut pause = FIRST_HOLD_PAUSE;
    loop {
        // The claim lock and the database query share the acquisition deadline.
        let hold = tokio::select! {
            biased;
            () = stops.token.cancelled() => return Err(stops.problem()),
            () = tokio::time::sleep_until(until) => return Err(busy()),
            hold = queue.try_hold_for_diagnostic() => hold,
        };
        if tokio::time::Instant::now() >= until {
            return Err(busy());
        }
        if let Some(hold) = hold {
            return Ok(hold);
        }
        let wait = hold_pause(
            pause,
            until.saturating_duration_since(tokio::time::Instant::now()),
        );
        tokio::select! {
            () = stops.token.cancelled() => {}
            () = tokio::time::sleep(wait) => {}
        }
        pause = (pause * 2).min(SECOND);
    }
}

/// Near the deadline, leave half the remaining time for another attempt.
/// Bound the final retries to one per millisecond.
fn hold_pause(pause: Duration, left: Duration) -> Duration {
    pause
        .min((left / 2).max(Duration::from_millis(1)))
        .min(left)
}

fn limit_evidence(opening: &Opening) -> LimitEvidence {
    use infinidysk_nntp::LimitEvidence as Evidence;
    let (kind, failure) = match &opening.limit {
        Evidence::None => (LimitKind::None, opening.failures.last()),
        Evidence::Explicit(f) => (LimitKind::Explicit, Some(f)),
        Evidence::Suspected(f) => (LimitKind::Suspected, Some(f)),
    };
    LimitEvidence {
        kind,
        stage: failure.map(|f| f.stage.to_owned()),
        reason: failure.map(|f| f.reason.clone()),
    }
}

/// Why a measurement ended early.
#[derive(Debug)]
pub(super) enum Halt {
    /// The lease ended: playback, a stop or the time limit.
    Ended,
    Fail(Problem),
}

/// What [`measure`] saw.
pub(super) struct Measurement {
    pub halt: Option<Halt>,
    /// `None` when the warm-up did not end.
    pub report: Option<Report>,
    /// A worker could not take its depth without the playback reserve's permits.
    pub permits_limited: bool,
}

/// Requests in flight, each with its ledger ticket.
struct Flight<'a> {
    ledger: &'a Arc<Ledger>,
    cursor: &'a Cursor,
    /// Each request's ticket, worker, and whether its article is a repeat.
    tickets: HashMap<u64, (Ticket, usize, bool)>,
    owed: Vec<usize>,
    /// Drawn but not sent; sent next, so no article is skipped.
    held: Option<Draw<'a>>,
    depth: usize,
    permits_limited: bool,
    articles: usize,
    /// In the measured window, a request the budget holds back would lower the depth
    /// the speed is measured at, so the budget refuses it instead of waiting.
    measuring: bool,
}

/// Checks that the remaining budget and quota can at least hold one full pipeline
/// fill and one completed article per tested worker before any STAT or BODY is sent.
fn check_pipeline_budget(opening: &Opening, ledger: &Ledger, min_body: u64) -> Result<(), Halt> {
    let in_flight = opening
        .permit_limit
        .min(opening.tested.saturating_mul(opening.depth));
    if in_flight == 0 || min_body == 0 {
        return Ok(());
    }
    let pipeline_bytes = (in_flight as u64).saturating_mul(min_body);
    let needed = (in_flight.saturating_add(opening.tested) as u64).saturating_mul(min_body);
    let (room, tight) = ledger.room();
    if room >= needed {
        return Ok(());
    }
    let spend = ledger.spend();
    let quit_bytes = Command::Quit(opening.tested).reservation();
    let (reason, detail) = if tight == Refused::Quota {
        (
            Reason::Quota,
            format!(
                "{} at depth {} reserve at least {} in flight (plus {} to close), which exceeds the remaining quota",
                connections_label(opening.tested),
                opening.depth,
                fmt_bytes(pipeline_bytes),
                fmt_bytes(quit_bytes),
            ),
        )
    } else {
        (
            Reason::Budget,
            format!(
                "{} at depth {} reserve at least {} in flight (plus {} to close), leaving no room in the {} budget",
                connections_label(opening.tested),
                opening.depth,
                fmt_bytes(pipeline_bytes),
                fmt_bytes(quit_bytes),
                fmt_bytes(spend.budget),
            ),
        )
    };
    Err(fail(reason, detail))
}

fn connections_label(count: usize) -> String {
    if count == 1 {
        "1 connection".to_owned()
    } else {
        format!("{count} connections")
    }
}

/// Formats a byte count in decimal units (`B`, `KB`, `MB`, `GB`, `TB`).
#[expect(
    clippy::cast_precision_loss,
    reason = "human-readable display with at most one decimal"
)]
fn fmt_bytes(bytes: u64) -> String {
    const UNITS: [(&str, u64); 4] = [
        ("TB", 1_000_000_000_000),
        ("GB", 1_000_000_000),
        ("MB", 1_000_000),
        ("KB", 1_000),
    ];
    for (unit, scale) in UNITS {
        if bytes >= scale {
            let value = bytes as f64 / scale as f64;
            return if value >= 100.0 {
                format!("{value:.0} {unit}")
            } else {
                format!("{value:.1} {unit}")
            };
        }
    }
    format!("{bytes} B")
}

/// Check up to three shuffled articles outside the timed workload. Wait for
/// each reply before sending the next, so a missing corpus costs only one STAT.
async fn preflight(
    diagnostic: &mut Diagnostic,
    opening: &Opening,
    ledger: &Arc<Ledger>,
    cursor: &Cursor,
    hard: tokio::time::Instant,
) -> Result<(), Halt> {
    for i in 0..3 {
        check_reserve(diagnostic)?;
        let Some(article) = cursor.next_stat() else {
            break;
        };
        let ticket = ledger.admit(Command::Stat(article)).map_err(|reason| {
            let why = if reason == Refused::Quota {
                Reason::Quota
            } else {
                Reason::Budget
            };
            fail(why, reason.to_string())
        })?;
        let sequence = match diagnostic.stat(i % opening.tested, &article.id) {
            Ok(sequence) => sequence,
            Err(reason) => {
                let _ = ticket.finish(Outcome::Unsent);
                return Err(match reason {
                    SendRefused::Ended => Halt::Ended,
                    SendRefused::Exhausted => fail(Reason::Quota, reason.to_string()),
                    _ => fail(Reason::ConnectionLost, reason.to_string()),
                });
            }
        };
        let completion = tokio::time::timeout_at(hard, diagnostic.next())
            .await
            .map_err(|_| Halt::Fail(Stop::Deadline.problem()))?
            .ok_or_else(|| fail(Reason::Internal, "the article check returned no reply"))?;
        if completion.sequence != sequence {
            return Err(fail(
                Reason::Internal,
                "the article check completed out of order",
            ));
        }
        settle_reply(ticket, &completion)?;
        match completion.result {
            Ok(0) if completion.sent => {}
            Err(NntpError::NotFound) => {
                return Err(fail(
                    Reason::ArticleMissing,
                    "the provider does not have a test article",
                ));
            }
            _ if !completion.sent => return Err(Halt::Ended),
            _ => {
                return Err(fail(
                    Reason::ConnectionLost,
                    "the provider could not check the test article",
                ));
            }
        }
    }
    Ok(())
}

fn settle_reply(mut ticket: Ticket, completion: &Completion) -> Result<(), Halt> {
    let outcome = match (&completion.result, completion.sent) {
        (_, false) => Outcome::Unsent,
        (Ok(_), true) => Outcome::Complete {
            bytes: completion.wire_bytes,
        },
        (Err(NntpError::NotFound), true) => Outcome::Missing,
        (Err(_), true) => Outcome::Closed,
    };
    // `arrived` reports an overrun of any sent reply, `finish` only of a complete one;
    // the ticket is reconciled either way.
    let arrived = if completion.sent {
        ticket.arrived(completion.wire_bytes)
    } else {
        Ok(())
    };
    let finished = ticket.finish(outcome);
    if arrived.is_err() || finished.is_err() {
        return Err(fail(
            Reason::InvalidReply,
            "a reply was larger than its declared size",
        ));
    }
    Ok(())
}

fn check_reserve(diagnostic: &Diagnostic) -> Result<(), Halt> {
    if diagnostic.token().is_cancelled() {
        Err(Halt::Ended)
    } else if diagnostic.reserve_intact() {
        Ok(())
    } else {
        Err(fail(
            Reason::ConnectionLost,
            "a connection reserved for playback closed",
        ))
    }
}

impl Flight<'_> {
    /// Reports bytes already metered and consumed on active replies to their tickets so
    /// tight budgets do not count in-flight reads twice.
    fn reconcile(&mut self, diagnostic: &Diagnostic) -> Result<(), Halt> {
        let mut overrun = false;
        diagnostic.progress(|sequence, arrived| {
            if let Some((ticket, _, _)) = self.tickets.get_mut(&sequence)
                && ticket.arrived(arrived).is_err()
            {
                overrun = true;
            }
        });
        if overrun {
            return Err(fail(
                Reason::InvalidReply,
                "a reply was larger than its declared size",
            ));
        }
        Ok(())
    }

    /// Settles completions already waiting on `diagnostic` before checking the budget.
    fn drain_ready(
        &mut self,
        diagnostic: &mut Diagnostic,
        window: &mut Option<(Window, Instant, u64)>,
    ) -> Result<(), Halt> {
        while let Some(completion) = diagnostic.try_next() {
            self.complete(&completion, window.as_mut().map(|(w, _, _)| w))?;
        }
        Ok(())
    }

    /// Tops the workers up to the depth one level at a time, so a permit shortage
    /// leaves no worker without a request, as far as the budget allows.
    fn fill(&mut self, diagnostic: &mut Diagnostic) -> Result<(), Halt> {
        check_reserve(diagnostic)?;
        for level in 1..=self.depth {
            for worker in 0..self.owed.len() {
                if self.owed[worker] >= level {
                    continue;
                }
                let draw = self.held.take().unwrap_or_else(|| self.cursor.next_body());
                let article = draw.article;
                let command = Command::Body(article);
                // Reconcile active replies only when the budget looks tight, then hold
                // to `admit_now` in the measured window or when nothing is in flight.
                let ticket = match self.ledger.admit(command) {
                    Ok(ticket) => Ok(ticket),
                    Err(Refused::Pending) => {
                        self.reconcile(diagnostic)?;
                        if self.measuring || self.tickets.is_empty() {
                            self.ledger.admit_now(command)
                        } else {
                            self.ledger.admit(command)
                        }
                    }
                    Err(other) => Err(other),
                };
                let ticket = match ticket {
                    Ok(ticket) => ticket,
                    Err(Refused::Pending) => {
                        // Retried after the next completion or the window start.
                        self.held = Some(draw);
                        return Ok(());
                    }
                    Err(Refused::Budget) => {
                        let spend = self.ledger.spend();
                        return Err(fail(
                            Reason::Budget,
                            format!(
                                "{} at depth {} had {} reserved in flight and {} received of the {} budget",
                                connections_label(self.owed.len()),
                                self.depth,
                                fmt_bytes(spend.owed),
                                fmt_bytes(spend.received),
                                fmt_bytes(spend.budget),
                            ),
                        ));
                    }
                    Err(Refused::Quota) => {
                        return Err(fail(Reason::Quota, "the provider's quota is used up"));
                    }
                    Err(Refused::Overrun) => {
                        return Err(fail(
                            Reason::InvalidReply,
                            "a reply was larger than its declared size",
                        ));
                    }
                };
                match diagnostic.send(worker, &article.id, Some(article.bytes)) {
                    Ok(sequence) => {
                        self.tickets.insert(sequence, (ticket, worker, draw.repeat));
                        self.owed[worker] += 1;
                    }
                    Err(refused) => {
                        let _ = ticket.finish(Outcome::Unsent);
                        self.held = Some(draw);
                        match refused {
                            // Busy with replies of its own; try the next worker.
                            SendRefused::Full => {}
                            SendRefused::Permits => {
                                self.permits_limited = true;
                                return Ok(());
                            }
                            SendRefused::Ended => return Err(Halt::Ended),
                            SendRefused::Lost => {
                                return Err(fail(
                                    Reason::ConnectionLost,
                                    "a test connection closed",
                                ));
                            }
                            SendRefused::Exhausted => {
                                return Err(fail(Reason::Quota, "the provider's quota is used up"));
                            }
                            SendRefused::NoWorker | SendRefused::Invalid => {
                                return Err(fail(Reason::Internal, refused.to_string()));
                            }
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// Reconciles one completion with its ticket and reports a valid reply to `window`.
    fn complete(
        &mut self,
        completion: &Completion,
        window: Option<&mut Window>,
    ) -> Result<(), Halt> {
        let Some((ticket, worker, repeat)) = self.tickets.remove(&completion.sequence) else {
            return Err(fail(
                Reason::Internal,
                "an article reply has no matching request",
            ));
        };
        self.owed[worker] -= 1;
        if repeat && completion.sent {
            self.cursor.sent_repeat();
        }
        settle_reply(ticket, completion)?;
        match completion.result {
            Ok(decoded) => {
                self.articles += 1;
                if let (Some(window), Some(status_wait), Some(body)) =
                    (window, completion.status_wait, completion.body_time)
                {
                    window.complete(Reply {
                        worker,
                        at: completion.at,
                        decoded_bytes: u64::try_from(decoded).unwrap_or(u64::MAX),
                        status_wait,
                        body,
                    });
                }
                Ok(())
            }
            // Discarded unsent after the lease ended; it cost nothing.
            Err(_) if !completion.sent => Ok(()),
            Err(NntpError::NotFound) => Err(fail(
                Reason::ArticleMissing,
                "the provider does not have a test article",
            )),
            Err(NntpError::Closed | NntpError::Io(_) | NntpError::Timeout) => Err(fail(
                Reason::ConnectionLost,
                "a test connection closed before its reply ended",
            )),
            Err(_) => Err(fail(
                Reason::InvalidReply,
                "the provider sent an invalid article reply",
            )),
        }
    }
}

fn fail(reason: Reason, detail: impl Into<String>) -> Halt {
    Halt::Fail(Problem::new(reason, detail))
}

/// Sends test articles on every cohort worker at `opening.depth`, warms up, measures
/// the window and drains every reply it is owed, until `hard` at the latest. Ends early
/// when the lease ends or a request fails; the lease itself is left to the caller.
pub(super) async fn measure(
    diagnostic: &mut Diagnostic,
    opening: &Opening,
    ledger: &Arc<Ledger>,
    cursor: &Cursor,
    hard: tokio::time::Instant,
    progress: &mut (dyn FnMut(Phase, Sample) + Send),
) -> Measurement {
    let lease = diagnostic.token().clone();
    let meter = Arc::clone(ledger.meter());
    let mut flight = Flight {
        ledger,
        cursor,
        tickets: HashMap::new(),
        owed: vec![0; opening.tested],
        held: None,
        depth: opening.depth,
        permits_limited: opening.permit_limit < opening.tested * opening.depth,
        articles: 0,
        measuring: false,
    };
    let first = Instant::now();
    let base = meter.used();
    let warm = tokio::time::Instant::from_std(first + WARMUP);
    // One-second snapshots from the actual window start.
    let mut ticks = tokio::time::interval(SECOND);
    let mut window: Option<(Window, Instant, u64)> = None;
    // The window's last snapshot, once it ran its full length.
    let mut end = None;
    let mut shown = first;
    // The test so far at `now`, with `used` bytes on the meter.
    let sample = |now: Instant, used: u64, window: Option<(Instant, u64)>, articles| Sample {
        depth: opening.depth,
        warmup_ms: millis(WARMUP),
        window_ms: millis(MEASURED),
        elapsed_ms: millis(now - first),
        warming: window.is_none(),
        bytes: used - base,
        window_bytes: window.map_or(0, |(_, wire)| used - wire),
        mb_per_s: window.map(|(at, wire)| rate(used - wire, now - at)),
        articles,
        ..Sample::default()
    };
    let show = |phase,
                window: Option<(Instant, u64)>,
                articles,
                progress: &mut (dyn FnMut(Phase, Sample) + Send)| {
        progress(
            phase,
            sample(Instant::now(), meter.used(), window, articles),
        );
    };
    show(Phase::WarmingUp, None, 0, progress);
    let mut halt = flight.fill(diagnostic).err();
    while halt.is_none() {
        let phase = if window.is_some() {
            Phase::Measuring
        } else {
            Phase::WarmingUp
        };
        tokio::select! {
            biased;
            () = lease.cancelled() => halt = Some(Halt::Ended),
            () = tokio::time::sleep_until(warm), if window.is_none() => {
                if let Err(err) = flight.drain_ready(diagnostic, &mut window) {
                    halt = Some(err);
                    continue;
                }
                // A request the budget held back in the warm-up goes out now, or the
                // run fails for the budget before a zero-length window starts.
                flight.measuring = true;
                if let Err(err) = flight.fill(diagnostic) {
                    halt = Some(err);
                    continue;
                }
                let now = Instant::now();
                let wire = meter.used();
                diagnostic.watch(STALL);
                window = Some((Window::start(now, wire, opening.tested), now, wire));
                ticks = tokio::time::interval_at(tokio::time::Instant::from_std(now) + SECOND, SECOND);
                ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                show(Phase::Measuring, Some((now, wire)), flight.articles, progress);
            }
            _ = ticks.tick(), if window.is_some() => {
                let Some((w, at, wire)) = &mut window else { continue };
                let (now, used) = (Instant::now(), meter.used());
                if w.tick(now, used) == Tick::Done {
                    end = Some((now, used));
                    break;
                }
                let start = (*at, *wire);
                halt = flight
                    .drain_ready(diagnostic, &mut window)
                    .err()
                    .or_else(|| flight.fill(diagnostic).err());
                show(phase, Some(start), flight.articles, progress);
                shown = Instant::now();
            }
            Some(completion) = diagnostic.next() => {
                halt = flight
                    .complete(&completion, window.as_mut().map(|(w, _, _)| w))
                    .and_then(|()| flight.drain_ready(diagnostic, &mut window))
                    .err()
                    .or_else(|| flight.fill(diagnostic).err());
                if shown.elapsed() >= PROGRESS_EVERY {
                    show(phase, window.as_ref().map(|(_, at, wire)| (*at, *wire)), flight.articles, progress);
                    shown = Instant::now();
                }
            }
        }
    }
    // Silence measured up to the last tick; the drain after it is not measured.
    if let Some((w, _, _)) = &mut window {
        w.hear(diagnostic.silence());
    }
    let start = window.as_ref().map(|(_, at, wire)| (*at, *wire));
    // The sample ends with the measurement: the drain reads bytes outside the window,
    // and a window that did not run its full length has no speed.
    let (now, used) = end.unwrap_or_else(|| (Instant::now(), meter.used()));
    let mut frozen = sample(now, used, start, flight.articles);
    if end.is_none() {
        frozen.mb_per_s = None;
        if let Some((w, _, _)) = &mut window {
            // Preserve bytes and completions since the last whole second.
            w.tick(now, used);
        }
    }
    progress(Phase::CleaningUp, frozen.clone());
    // Every sent request completes once, also after the lease ended.
    while diagnostic.outstanding() > 0 {
        tokio::select! {
            biased;
            () = tokio::time::sleep_until(hard) => break,
            Some(completion) = diagnostic.next() => {
                if let Err(late) = flight.complete(&completion, window.as_mut().map(|(w, _, _)| w)) {
                    halt.get_or_insert(late);
                } else if completion.at <= now && completion.result.is_ok() {
                    // The final tick or cancellation can win over a queued reply.
                    frozen.articles += 1;
                }
            }
        }
    }
    // Only the job's received bytes count the drain.
    progress(Phase::CleaningUp, frozen);
    // The reserve must survive the last interval and the drain too.
    if !flight.tickets.is_empty() {
        halt.get_or_insert_with(|| Halt::Fail(Stop::Deadline.problem()));
    } else if halt.is_none() {
        halt = check_reserve(diagnostic).err();
    }
    Measurement {
        halt,
        report: window.map(|(w, _, _)| {
            let mut report = w.finish();
            if end.is_none() {
                // The stop snapshot closes the interval for accounting only. It
                // cannot verify a speed or supply a whole second to the chart.
                report
                    .rejection
                    .get_or_insert(super::window::Rejection::Incomplete);
                report.buckets.pop();
            }
            report
        }),
        permits_limited: flight.permits_limited,
    }
}

/// The speed and warnings of a measurement that ran its full window, or why it gives
/// no speed.
fn verdict(
    opening: &Opening,
    saved_depth: usize,
    measurement: &Measurement,
    cleanup: &Cleanup,
    repeats: u64,
) -> Result<(f64, Vec<Warning>), Problem> {
    use super::window::Rejection;
    let report = measurement
        .report
        .as_ref()
        .ok_or_else(|| Problem::new(Reason::Incomplete, "the warm-up did not end"))?;
    let mb_per_s = report.speed().map_err(|rejection| match rejection {
        Rejection::Incomplete => {
            Problem::new(Reason::Incomplete, "the measured window ended early")
        }
        Rejection::NoWireProgress => Problem::new(
            Reason::NoProgress,
            "no bytes arrived in the measured window",
        ),
        Rejection::IdleWorkers(n) => Problem::new(
            Reason::IdleConnections,
            format!("{n} tested connections completed no article in the measured window"),
        ),
        Rejection::Inconsistent(why) => Problem::new(Reason::Internal, why),
    })?;
    let mut warnings = Vec::new();
    if opening.peak_open < opening.configured {
        warnings.push(Warning::ReducedCapacity);
    }
    if opening.depth != saved_depth {
        warnings.push(Warning::SingleConnection);
    }
    if measurement.permits_limited {
        warnings.push(Warning::PermitsLimited);
    }
    if report.unstable() {
        warnings.push(Warning::Stalls);
    }
    if repeats > 0 {
        warnings.push(Warning::RepeatedArticles);
    }
    if !cleanup.is_clean() {
        warnings.push(Warning::CleanupUnverified);
    }
    Ok((mb_per_s, warnings))
}

/// Puts the window's evidence into the final sample.
fn finish_sample(sample: &mut Sample, report: Option<&Report>, repeats: u64) {
    sample.repeats = repeats;
    let Some(report) = report else { return };
    sample.window_bytes = report.wire_bytes;
    sample.window_articles = report.completions;
    sample.decoded_bytes = report.decoded_bytes;
    sample.longest_silence_ms =
        (report.elapsed >= SECOND || report.wire_bytes > 0 || report.completions > 0)
            .then(|| {
                report
                    .workers
                    .iter()
                    .map(|w| millis(w.longest_silence))
                    .max()
            })
            .flatten();
    sample.mb_per_s = report.speed().ok();
    sample.seconds_mb_per_s = report
        .buckets
        .iter()
        .map(|b| rate(b.wire_bytes, b.elapsed))
        .collect();
    sample.stalls = usize::try_from(report.stalls()).unwrap_or(usize::MAX);
    let ms = |p: super::window::Percentiles| Percentiles {
        p50: p.p50.as_secs_f64() * 1000.0,
        p90: p.p90.as_secs_f64() * 1000.0,
        p99: p.p99.as_secs_f64() * 1000.0,
    };
    sample.status_wait = report.status_wait.map(ms);
    sample.body = report.body.map(ms);
}

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

#[expect(
    clippy::cast_precision_loss,
    reason = "byte counts stay far below 2^52"
)]
fn rate(bytes: u64, elapsed: Duration) -> f64 {
    let secs = elapsed.as_secs_f64();
    if secs > 0.0 {
        bytes as f64 / MB / secs
    } else {
        0.0
    }
}

#[cfg(test)]
mod tests;
