use std::time::Instant;

use infinidysk_nntp::{
    Bandwidth, Client, Downloads, Endpoint, LimitEvidence as Evidence, Pool, PoolConfig, Provider,
    TlsMode, Usage, Workload as Traffic,
};
use infinidysk_testkit::{Corpus as Generated, Impairment, LoopbackServer};

use super::super::window::Window;
use super::super::workload::{Article, Corpus};
use super::*;

const ARTICLE_SIZE: usize = 64 * 1024;
const GB: u64 = 1_000_000_000;

/// A loopback provider `p` with `connections` sockets at `depth`, its quota counter and
/// the job's articles, walked from seed 1025.
struct Setup {
    server: LoopbackServer,
    client: Arc<Client>,
    downloads: Arc<Downloads>,
    quota: Arc<Usage>,
    corpus: Arc<Corpus>,
    ids: Vec<String>,
    workload: Arc<Workload>,
}

async fn setup(connections: usize, depth: usize, bandwidth: Option<u64>) -> Setup {
    let generated = Generated::generate(1025, 64, ARTICLE_SIZE);
    let server = LoopbackServer::start_impaired(
        generated.articles.clone(),
        Impairment {
            bandwidth,
            ..Impairment::default()
        },
    )
    .await
    .expect("the loopback server starts");
    let quota = Arc::new(Usage::default());
    let endpoint = Endpoint::new(
        "127.0.0.1",
        server.addr().port(),
        TlsMode::Plain,
        None,
        Duration::from_secs(5),
    )
    .expect("a plain loopback endpoint is valid")
    .with_usage(Arc::clone(&quota));
    let config = PoolConfig {
        max_connections: connections,
        pipeline_depth: depth,
        idle_timeout: Duration::from_secs(30),
        min_connections: 0,
    };
    let downloads = Downloads::new(64);
    let pool = Pool::new(endpoint, config, Arc::clone(&downloads)).expect("a valid pool");
    let client = Arc::new(Client::new([Provider {
        pool,
        key: "p".to_owned(),
        name: "p".to_owned(),
        priority: 0,
        backbone: None,
    }]));
    let corpus = Corpus::from_segments(generated.articles.iter().map(|a| Article {
        id: a.message_id.clone(),
        bytes: u32::try_from(a.wire.len()).expect("a test article is small"),
    }))
    .expect("the loopback articles are test articles");
    let corpus = Arc::new(corpus);
    Setup {
        server,
        client,
        downloads,
        quota,
        workload: Arc::new(Workload::new(Arc::clone(&corpus), 1025)),
        corpus,
        ids: generated
            .articles
            .iter()
            .map(|a| a.message_id.clone())
            .collect(),
    }
}

impl Setup {
    async fn lease(&self, ledger: &Ledger, depth: usize) -> (Diagnostic, Opening) {
        let mut diagnostic = self
            .client
            .diagnose(DiagnosticRequest {
                target: DiagnosticTarget::Enabled {
                    key: "p".to_owned(),
                    reserve: Reserve::Primary,
                },
                siblings: Vec::new(),
                depth,
                meter: Arc::clone(ledger.meter()),
                uncapped: false,
                wait: Duration::from_secs(2),
                cancel: CancellationToken::new(),
            })
            .await
            .expect("the idle provider is leased");
        let opening = diagnostic
            .open(OpenPlan {
                connections: 16,
                parallel: 8,
                starts_per_second: 1000,
            })
            .await;
        (diagnostic, opening)
    }

    /// The first article the job's cursor hands out.
    fn first_article(&self) -> String {
        let again = Arc::new(Workload::new(Arc::clone(&self.corpus), 1025));
        again.cursor().next_body().article.id.clone()
    }
}

fn account(quota: &Arc<Usage>) -> super::super::policy::Account {
    let provider = crate::config::Provider::default();
    let id = provider.id;
    super::super::policy::Account::of(&[provider], id, |_| Arc::clone(quota))
        .expect("a saved provider")
}

fn ledger(quota: &Arc<Usage>) -> Arc<Ledger> {
    Ledger::new(
        account(quota),
        NonZeroU64::new(1_000 * GB).expect("positive"),
    )
    .expect("no quota")
}

fn far() -> tokio::time::Instant {
    tokio::time::Instant::now() + HARD_LIMIT
}

#[tokio::test]
async fn the_window_measures_every_tested_worker_and_reconciles_every_request() {
    let s = setup(3, 2, Some(4_000_000)).await;
    let ledger = ledger(&s.quota);
    let (mut diagnostic, opening) = s.lease(&ledger, 2).await;
    assert_eq!((opening.reserved, opening.tested, opening.depth), (1, 2, 2));
    let cursor = s.workload.cursor();
    let mut phases = Vec::new();
    let mut last = None;
    let mut progress = |phase, sample| {
        if phases.last() != Some(&phase) {
            phases.push(phase);
        }
        last = Some(sample);
    };
    let started = Instant::now();
    let measurement = measure(
        &mut diagnostic,
        &opening,
        &ledger,
        &cursor,
        far(),
        &mut progress,
    )
    .await;
    assert!(started.elapsed() >= WARMUP + MEASURED);
    assert!(measurement.halt.is_none(), "{:?}", measurement.halt);
    assert!(!measurement.permits_limited);
    let report = measurement.report.as_ref().expect("the window ran");
    let speed = report.speed().expect("a valid window");
    assert!(speed > 0.0);
    assert_eq!(
        report.sustained, 2,
        "both tested workers completed articles"
    );
    assert_eq!(
        phases,
        [Phase::WarmingUp, Phase::Measuring, Phase::CleaningUp]
    );
    let shown = last.expect("progress was shown");
    assert!(!shown.warming);
    assert!(
        shown.bytes > report.wire_bytes,
        "the warm-up counts in bytes"
    );

    let spend = ledger.spend();
    assert_eq!((spend.owed, spend.open), (0, 0), "every ticket ended");
    assert_eq!(spend.reconciled.abandoned, 0);
    assert_eq!(spend.reconciled.overruns, 0);
    assert_eq!(
        usize::try_from(spend.reconciled.complete).expect("small"),
        s.server.body_commands(),
        "one completion per BODY the server saw"
    );
    assert_eq!(spend.received, ledger.meter().used());
    assert!(
        s.quota.used() >= spend.received,
        "the quota counts the test"
    );

    let cleanup = diagnostic.finish().await;
    assert!(cleanup.is_clean(), "{cleanup:?}");
    assert_eq!(s.downloads.available_permits(), 64, "no permit leaked");
    let (mb_per_s, warnings) =
        verdict(&opening, 2, &measurement, &cleanup, 0).expect("a full window gives a speed");
    assert!((mb_per_s - speed).abs() < f64::EPSILON);
    assert!(warnings.is_empty(), "{warnings:?}");
}

#[tokio::test]
async fn playback_ends_the_measurement_and_owed_replies_still_drain_to_the_job() {
    let s = setup(3, 2, None).await;
    let ledger = ledger(&s.quota);
    let (mut diagnostic, opening) = s.lease(&ledger, 2).await;
    let first = s.first_article();
    let (asked, release) = s.server.hold_article(&first);
    let cursor = s.workload.cursor();
    let client = Arc::clone(&s.client);
    let play = s
        .ids
        .iter()
        .find(|id| **id != first)
        .cloned()
        .expect("more than one article");
    let mut measured = Box::pin(async {
        measure(
            &mut diagnostic,
            &opening,
            &ledger,
            &cursor,
            far(),
            &mut |_, _| {},
        )
        .await
    });
    let playback = async {
        asked.await.expect("the held request reached the provider");
        let started = Instant::now();
        client
            .body(&play, Traffic::Stream, None)
            .await
            .expect("the reserve serves playback");
        started.elapsed()
    };
    let waited = tokio::select! {
        _ = &mut measured => panic!("the held reply is still owed"),
        waited = playback => waited,
    };
    assert!(waited < Duration::from_millis(500), "{waited:?}");
    assert!(
        tokio::time::timeout(Duration::from_millis(200), &mut measured)
            .await
            .is_err(),
        "the measurement waits for its owed reply"
    );
    release.send(()).expect("the server waits");
    let measurement = tokio::time::timeout(Duration::from_secs(5), measured)
        .await
        .expect("the drain ends once the reply arrives");
    assert!(matches!(measurement.halt, Some(Halt::Ended)));
    assert!(diagnostic.preempted());
    let spend = ledger.spend();
    assert_eq!((spend.owed, spend.open), (0, 0));
    assert_eq!(spend.reconciled.abandoned, 0);
    assert!(spend.reconciled.complete >= 1, "the held reply counts");
    assert_eq!(spend.received, ledger.meter().used());
    let cleanup = diagnostic.finish().await;
    assert!(cleanup.preempted);
    assert_eq!(s.client.stats()[0].connections.len(), 3, "workers are back");
}

#[tokio::test]
async fn a_used_up_budget_stops_sending_and_every_request_still_ends() {
    let s = setup(2, 2, None).await;
    // Enough for a few articles and nothing more.
    let ledger = Ledger::new(
        account(&s.quota),
        NonZeroU64::new(5 * ARTICLE_SIZE as u64).expect("positive"),
    )
    .expect("no quota");
    let (mut diagnostic, opening) = s.lease(&ledger, 2).await;
    let cursor = s.workload.cursor();
    let measurement = tokio::time::timeout(
        Duration::from_secs(5),
        measure(
            &mut diagnostic,
            &opening,
            &ledger,
            &cursor,
            far(),
            &mut |_, _| {},
        ),
    )
    .await
    .expect("the budget ends the test early");
    match measurement.halt {
        Some(Halt::Fail(problem)) => assert_eq!(problem.reason, Reason::Budget),
        other => panic!("{other:?}"),
    }
    assert!(measurement.report.is_none(), "no speed from the warm-up");
    let spend = ledger.spend();
    assert_eq!((spend.owed, spend.open), (0, 0));
    assert!(spend.received <= spend.budget, "{spend:?}");
    assert_eq!(spend.refused, Some(Refused::Budget));
    assert!(diagnostic.finish().await.is_clean());
}

#[tokio::test]
async fn a_budget_that_would_hold_back_a_measured_request_fails_the_window() {
    let s = setup(3, 2, None).await;
    let body = {
        let again = Arc::new(Workload::new(Arc::clone(&s.corpus), 1025));
        let cursor = again.cursor();
        Command::Body(cursor.next_body().article).reservation()
    };
    let quit = Command::Quit(1).reservation();
    // (measuring, a reply in flight that can still report): whether the budget waits.
    for (measuring, in_flight, waits) in [
        (false, true, true),
        (true, true, false),
        (false, false, false),
    ] {
        // Room for one more body once bytes read but not yet reported are reconciled.
        let ledger = Ledger::new(
            account(&s.quota),
            NonZeroU64::new(body + quit + quit / 2).expect("positive"),
        )
        .expect("no quota");
        let (mut diagnostic, opening) = s.lease(&ledger, 2).await;
        // Bytes a socket read for a reply in flight that has not reported them yet;
        // a run's open QUIT reservation stands in for that reply.
        let reply = ledger.admit(Command::Quit(1)).expect("fits");
        let meter = ledger.meter();
        meter.set_used(meter.used() + quit);
        s.quota.set_used(s.quota.used() + quit);
        let cursor = s.workload.cursor();
        let mut flight = Flight {
            ledger: &ledger,
            cursor: &cursor,
            tickets: HashMap::new(),
            owed: vec![0; opening.tested],
            held: None,
            depth: opening.depth,
            permits_limited: false,
            articles: 0,
            measuring,
        };
        let mut reply = Some(reply);
        if in_flight {
            flight
                .tickets
                .extend(reply.take().map(|t| (u64::MAX, (t, 0, false))));
        }
        let filled = flight.fill(&mut diagnostic);
        if waits {
            // The warm-up may wait: the reply reports its bytes when it ends.
            assert!(filled.is_ok(), "{filled:?}");
            assert!(flight.held.is_some());
            assert_eq!(ledger.spend().refused, None);
        } else {
            // In the window a wait would lower the measured depth, and without a reply
            // in flight it would never end.
            match filled {
                Err(Halt::Fail(problem)) => assert_eq!(problem.reason, Reason::Budget),
                other => panic!("{other:?}"),
            }
            assert_eq!(ledger.spend().refused, Some(Refused::Budget));
        }
        assert_eq!(s.server.body_commands(), 0, "nothing was sent");
        let reply = reply
            .or_else(|| flight.tickets.remove(&u64::MAX).map(|(t, _, _)| t))
            .expect("one reply");
        drop(flight);
        reply.finish(Outcome::Unsent).expect("nothing arrived");
        assert!(diagnostic.finish().await.is_clean());
    }
}

#[tokio::test]
async fn a_reply_queued_before_the_stop_counts_toward_the_total() {
    let s = setup(2, 1, None).await;
    let ledger = ledger(&s.quota);
    let (mut diagnostic, opening) = s.lease(&ledger, 1).await;
    let (asked, release) = s.server.hold_article(&s.first_article());
    let lease = diagnostic.token().clone();
    let cursor = s.workload.cursor();
    let mut last = None;
    {
        let mut progress = |_, sample| last = Some(sample);
        let run = measure(
            &mut diagnostic,
            &opening,
            &ledger,
            &cursor,
            far(),
            &mut progress,
        );
        tokio::pin!(run);
        tokio::select! {
            _ = &mut run => panic!("the first reply is held"),
            request = asked => request.unwrap(),
        }
        // Leave the sampler unpolled until the worker has completed the reply.
        release.send(()).unwrap();
        tokio::time::timeout(SECOND, async {
            while s.downloads.available_permits() != 64 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        lease.cancel();
        assert!(matches!(run.await.halt, Some(Halt::Ended)));
    }
    assert_eq!(last.unwrap().articles, 1);
    diagnostic.finish().await;
}

#[tokio::test]
async fn a_stopped_measurement_shows_no_speed_and_no_drained_bytes() {
    let s = setup(3, 2, Some(2_000_000)).await;
    let ledger = ledger(&s.quota);
    let (mut diagnostic, opening) = s.lease(&ledger, 2).await;
    let (asked, release) = s.server.hold_article(&s.first_article());
    let lease = diagnostic.token().clone();
    let cursor = s.workload.cursor();
    let base = ledger.meter().used();
    let mut last = None;
    let mut progress = |phase, sample| last = Some((phase, sample));
    let stop = async {
        asked.await.expect("the held request reached the provider");
        tokio::time::sleep(WARMUP + Duration::from_millis(500)).await;
        lease.cancel();
        // The held reply arrives only after the measurement stopped.
        tokio::time::sleep(Duration::from_millis(100)).await;
        release.send(()).expect("the server waits");
    };
    let (measurement, ()) = tokio::join!(
        measure(
            &mut diagnostic,
            &opening,
            &ledger,
            &cursor,
            far(),
            &mut progress
        ),
        stop
    );
    assert!(matches!(measurement.halt, Some(Halt::Ended)));
    let (phase, mut sample) = last.expect("progress was shown");
    assert_eq!(phase, Phase::CleaningUp);
    assert!(!sample.warming, "the window had started");
    assert_eq!(sample.mb_per_s, None, "a stopped window has no speed");
    let drained = ledger.meter().used() - base;
    assert!(
        sample.bytes + ARTICLE_SIZE as u64 <= drained,
        "the held reply drained after the sample ended: {} of {drained}",
        sample.bytes
    );
    assert!(sample.window_bytes <= sample.bytes);
    let report = measurement.report.as_ref().expect("the window started");
    assert_eq!(
        report.speed().err(),
        Some(super::super::window::Rejection::Incomplete)
    );
    let frozen_bytes = sample.window_bytes;
    assert!(frozen_bytes > 0, "the second worker transferred data");
    finish_sample(&mut sample, Some(report), 0);
    assert_eq!(sample.window_bytes, frozen_bytes, "keep the partial second");
    assert!(sample.window_articles > 0);
    assert!(sample.seconds_mb_per_s.is_empty(), "no full second elapsed");
    assert_eq!(sample.mb_per_s, None);
    assert_eq!(sample.window_bytes, report.wire_bytes);
    assert_eq!(ledger.spend().owed, 0);
    diagnostic.finish().await;
}

#[test]
fn the_queue_hold_keeps_trying_until_its_deadline() {
    let second = Duration::from_secs(1);
    let ms = Duration::from_millis;
    assert_eq!(hold_pause(second, Duration::from_secs(10)), second);
    assert_eq!(hold_pause(second, ms(500)), ms(250));
    assert_eq!(hold_pause(second, FIRST_HOLD_PAUSE), ms(50));
    assert_eq!(hold_pause(second, ms(1)), ms(1));
    assert_eq!(hold_pause(second, Duration::ZERO), Duration::ZERO);
}

fn opening(configured: usize, peak_open: usize, depth: usize, limit: Evidence) -> Opening {
    let reserved = Reserve::Primary.protected(peak_open);
    let tested = peak_open - reserved;
    Opening {
        configured,
        reused: 0,
        dialed: peak_open,
        attempts: peak_open,
        setup_bytes: 0,
        peak_open,
        reserved,
        tested,
        depth,
        permit_limit: tested * depth,
        limit,
        failures: Vec::new(),
        sibling_open: 0,
        sibling_closed: 0,
        sibling_release: Duration::ZERO,
        ended: false,
    }
}

/// A full window of `workers` in which the first `active` complete one article a
/// second.
fn steady_of(workers: usize, active: usize) -> Measurement {
    let t0 = Instant::now();
    let mut window = Window::start(t0, 0, workers);
    for s in 1..=10u32 {
        for worker in 0..active {
            window.complete(Reply {
                worker,
                at: t0 + SECOND * (s - 1) + Duration::from_millis(500),
                decoded_bytes: 700_000,
                status_wait: Duration::from_millis(20),
                body: Duration::from_millis(40),
            });
        }
        window.tick(t0 + SECOND * s, u64::from(s) * 2_000_000);
    }
    window.hear(vec![infinidysk_nntp::Silence::default(); workers]);
    Measurement {
        halt: None,
        report: Some(window.finish()),
        permits_limited: false,
    }
}

fn steady(workers: usize) -> Measurement {
    steady_of(workers, workers)
}

#[test]
fn a_reduced_cohort_after_an_explicit_refusal_still_gives_a_stored_speed() {
    let refusal = infinidysk_nntp::DialFailure {
        stage: "greeting",
        problem: infinidysk_nntp::DialProblem::Limit,
        reason: "too many connections".to_owned(),
    };
    let opening = opening(50, 30, 4, Evidence::Explicit(refusal));
    assert_eq!((opening.reserved, opening.tested), (2, 28));
    let (mb_per_s, warnings) = verdict(&opening, 4, &steady(28), &Cleanup::default(), 0)
        .expect("a stable reduced cohort gives a speed");
    assert!((mb_per_s - 2.0).abs() < 1e-9);
    assert_eq!(warnings, [Warning::ReducedCapacity]);
    let evidence = limit_evidence(&opening);
    assert_eq!(evidence.kind, LimitKind::Explicit);
    assert_eq!(evidence.stage.as_deref(), Some("greeting"));
}

#[test]
fn a_single_socket_observation_and_doubtful_runs_are_shown_but_not_stored() {
    // One usable socket of four: depth 1, not the saved 4.
    let single = opening(4, 1, 1, Evidence::None);
    let (_, warnings) =
        verdict(&single, 4, &steady(1), &Cleanup::default(), 0).expect("an observation");
    assert_eq!(
        warnings,
        [Warning::ReducedCapacity, Warning::SingleConnection]
    );
    // A saved depth of 1 on a one-connection account is the saved setting.
    let (_, warnings) = verdict(
        &opening(1, 1, 1, Evidence::None),
        1,
        &steady(1),
        &Cleanup::default(),
        0,
    )
    .expect("a speed");
    assert_eq!(warnings, []);

    let full = opening(4, 4, 2, Evidence::None);
    let limited = Measurement {
        permits_limited: true,
        ..steady(3)
    };
    let unverified = Cleanup {
        unverified: 1,
        ..Cleanup::default()
    };
    let (_, warnings) = verdict(&full, 2, &limited, &unverified, 3).expect("a speed");
    assert_eq!(
        warnings,
        [
            Warning::PermitsLimited,
            Warning::RepeatedArticles,
            Warning::CleanupUnverified
        ]
    );

    // A worker that never completed in the window voids the speed.
    let idle = verdict(&full, 2, &steady_of(3, 2), &Cleanup::default(), 0);
    assert_eq!(idle.err().map(|p| p.reason), Some(Reason::IdleConnections));
    let mut short = steady(3);
    short.report = None;
    assert_eq!(
        verdict(&full, 2, &short, &Cleanup::default(), 0)
            .err()
            .map(|p| p.reason),
        Some(Reason::Incomplete)
    );
}

#[tokio::test]
async fn the_guard_reports_each_stop() {
    let (changes_tx, changes) = watch::channel(3);
    let (reads_tx, playback) = watch::channel(());
    let shutdown = CancellationToken::new();
    let guard = Guard {
        job: shutdown.child_token(),
        shutdown: shutdown.clone(),
        changes,
        generation: 3,
        playback,
    };
    assert_eq!(guard.check(), None);
    let mut waiting = guard.clone();
    reads_tx.send_replace(());
    assert_eq!(guard.check(), Some(Stop::Playback));
    assert_eq!(waiting.wait().await, Stop::Playback);

    let (_, playback) = watch::channel(());
    let guard = Guard { playback, ..guard };
    // Off and on again: the same settings, but a newer generation.
    changes_tx.send_modify(|g| *g += 2);
    assert_eq!(guard.check(), Some(Stop::Changed));
    guard.job.cancel();
    assert_eq!(guard.check(), Some(Stop::Cancelled));
    shutdown.cancel();
    assert_eq!(guard.check(), Some(Stop::Shutdown));
}

#[tokio::test]
#[expect(
    clippy::significant_drop_tightening,
    reason = "false positive: `finish` consumes the lease inside the timeout block"
)]
async fn sustained_capped_playback_reconciles_ledger_and_ends_measure_promptly() {
    const SIZE: usize = 700 * 1024;
    let generated = Generated::generate(1025, 48, SIZE);
    let server = LoopbackServer::start_impaired(
        generated.articles.clone(),
        Impairment {
            response_delay: Duration::from_millis(20),
            ..Impairment::default()
        },
    )
    .await
    .expect("the loopback server starts");
    let quota = Arc::new(Usage::default());
    let limit = Arc::new(Bandwidth::new(Some(10_000_000)));
    let endpoint = Endpoint::new(
        "127.0.0.1",
        server.addr().port(),
        TlsMode::Plain,
        None,
        Duration::from_secs(10),
    )
    .expect("valid endpoint")
    .with_usage(Arc::clone(&quota))
    .with_bandwidth(limit);
    let downloads = Downloads::new(64);
    let pool = Pool::new(
        endpoint,
        PoolConfig {
            max_connections: 10,
            pipeline_depth: 4,
            idle_timeout: Duration::from_secs(60),
            min_connections: 0,
        },
        Arc::clone(&downloads),
    )
    .expect("valid pool");
    let client = Arc::new(Client::new([Provider {
        pool,
        key: "p".to_owned(),
        name: "p".to_owned(),
        priority: 0,
        backbone: None,
    }]));
    client.prewarm(10).await;
    while server.open_connections() < 10 {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let corpus = Arc::new(
        Corpus::from_segments(generated.articles.iter().map(|a| Article {
            id: a.message_id.clone(),
            bytes: u32::try_from(a.wire.len()).expect("fits u32"),
        }))
        .expect("corpus"),
    );
    let workload = Arc::new(Workload::new(corpus, 1025));
    let ledger = ledger(&quota);
    let playback_ids: Vec<String> = generated.articles[..8]
        .iter()
        .map(|a| a.message_id.clone())
        .collect();
    let mut playback = tokio::task::JoinSet::new();
    let play_client = Arc::clone(&client);
    let ready = Arc::new(tokio::sync::Notify::new());
    let notify_ready = Arc::clone(&ready);
    let launcher = tokio::spawn(async move {
        tokio::time::timeout(Duration::from_secs(5), notify_ready.notified())
            .await
            .expect("measure started sending diagnostic replies");
        for id in playback_ids {
            let c = Arc::clone(&play_client);
            playback.spawn(async move {
                loop {
                    let body = c.body(&id, Traffic::Stream, None).await.expect("playback");
                    assert_eq!(body.data.len(), SIZE);
                }
            });
        }
        playback
    });

    let cursor = workload.cursor();
    let mut last = None;
    let mut triggered = false;
    let mut progress = |phase, sample: Sample| {
        if !triggered && sample.articles >= 1 {
            triggered = true;
            ready.notify_one();
        }
        last = Some((phase, sample));
    };

    let started = Instant::now();
    let (measurement, cleanup) = {
        let mut diagnostic = client
            .diagnose(DiagnosticRequest {
                target: DiagnosticTarget::Enabled {
                    key: "p".to_owned(),
                    reserve: Reserve::Primary,
                },
                siblings: Vec::new(),
                depth: 4,
                meter: Arc::clone(ledger.meter()),
                uncapped: false,
                wait: Duration::from_secs(5),
                cancel: CancellationToken::new(),
            })
            .await
            .expect("lease granted");
        let opening = diagnostic
            .open(OpenPlan {
                connections: 10,
                parallel: 8,
                starts_per_second: 1000,
            })
            .await;
        assert_eq!((opening.reserved, opening.tested), (2, 8));
        tokio::time::timeout(Duration::from_secs(9), async {
            let measurement = measure(
                &mut diagnostic,
                &opening,
                &ledger,
                &cursor,
                far(),
                &mut progress,
            )
            .await;
            let cleanup = diagnostic.finish().await;
            (measurement, cleanup)
        })
        .await
        .expect("sustained capped playback cleanup finishes well before HARD_LIMIT")
    };
    assert!(
        started.elapsed() < Duration::from_secs(8),
        "cleanup took {:?}",
        started.elapsed()
    );
    assert!(cleanup.preempted && cleanup.handed_over);
    assert!(matches!(measurement.halt, Some(Halt::Ended)));
    let (phase, sample) = last.expect("progress shown");
    assert_eq!(phase, Phase::CleaningUp);
    assert_eq!(sample.mb_per_s, None);
    let spend = ledger.spend();
    assert_eq!((spend.owed, spend.open), (0, 0), "every ticket reconciled");
    assert_eq!(spend.reconciled.abandoned, 0);
    assert_eq!(spend.reconciled.overruns, 0);
    assert!(
        client.admit_check().is_some(),
        "background gate unblocks while sustained playback continues"
    );

    let mut playback = launcher.await.expect("launcher finished");
    playback.shutdown().await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while downloads.available_permits() < 64 {
        assert!(tokio::time::Instant::now() < deadline, "permits leaked");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn completion(
    sequence: u64,
    sent: bool,
    result: Result<usize, NntpError>,
    wire: u64,
) -> Completion {
    Completion {
        at: Instant::now(),
        worker: 0,
        sequence,
        connection: 0,
        sent,
        result,
        wire_bytes: wire,
        queued: Duration::ZERO,
        status_wait: None,
        body_time: None,
        after_handover: false,
    }
}

#[test]
fn an_oversized_missing_reply_is_an_invalid_reply() {
    let quota = Arc::new(Usage::default());
    let ledger = ledger(&quota);
    let article = Article {
        id: "a@provider".to_owned(),
        bytes: 1,
    };
    let reserved = Command::Stat(&article).reservation();
    // A normal 430 first: an overrun refuses later admissions.
    for (wire, reason) in [
        (reserved, Reason::ArticleMissing),
        (reserved + 1, Reason::InvalidReply),
    ] {
        let ticket = ledger.admit_now(Command::Stat(&article)).expect("fits");
        let missing = completion(1, true, Err(NntpError::NotFound), wire);
        let settled = settle_reply(ticket, &missing).map_or_else(
            |halt| match halt {
                Halt::Fail(problem) => Some(problem.reason),
                Halt::Ended => None,
            },
            |()| Some(Reason::ArticleMissing),
        );
        assert_eq!(settled, Some(reason), "{wire} of {reserved} bytes");
    }
    assert_eq!(ledger.spend().open, 0, "both tickets are reconciled");
}

#[tokio::test]
async fn only_a_repeat_the_provider_was_sent_counts() {
    let s = setup(1, 1, None).await;
    let ledger = ledger(&s.quota);
    let cursor = s.workload.cursor();
    let article = cursor.next_body().article;
    let mut flight = Flight {
        ledger: &ledger,
        cursor: &cursor,
        tickets: HashMap::new(),
        owed: vec![2],
        held: None,
        depth: 1,
        permits_limited: false,
        articles: 0,
        measuring: false,
    };
    for sequence in [1, 2] {
        let ticket = ledger.admit_now(Command::Body(article)).expect("fits");
        flight.tickets.insert(sequence, (ticket, 0, true));
    }
    let unsent = completion(1, false, Err(NntpError::Closed), 0);
    flight
        .complete(&unsent, None)
        .expect("an unsent request costs nothing");
    assert_eq!(
        cursor.exposure().repeats,
        0,
        "it never reached the provider"
    );
    let size = usize::try_from(article.bytes).expect("fits");
    flight
        .complete(&completion(2, true, Ok(size), 0), None)
        .expect("a valid reply");
    assert_eq!(cursor.exposure().repeats, 1);
}

#[tokio::test]
async fn measuring_reconciles_in_flight_progress_instead_of_double_counting() {
    let s = setup(2, 2, None).await;
    let first = s.first_article();
    let (held, release) = s.server.hold_trailer(&first);
    let body = {
        let again = Arc::new(Workload::new(Arc::clone(&s.corpus), 1025));
        let cursor = again.cursor();
        Command::Body(cursor.next_body().article).reservation()
    };
    // Exact room for two body reservations plus setup bytes, with no slack to double-count
    // the ~64 KB already read from the held reply.
    let ledger = Ledger::new(
        account(&s.quota),
        NonZeroU64::new(2 * body + 2_000).expect("positive"),
    )
    .expect("no quota");
    let (mut diagnostic, opening) = s.lease(&ledger, 2).await;
    assert_eq!(opening.tested, 1);
    let cursor = s.workload.cursor();
    let mut flight = Flight {
        ledger: &ledger,
        cursor: &cursor,
        tickets: HashMap::new(),
        owed: vec![0; opening.tested],
        held: None,
        depth: 1,
        permits_limited: false,
        articles: 0,
        measuring: false,
    };
    flight.fill(&mut diagnostic).expect("first body fits");
    held.await.expect("first body reached its trailer");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        let mut arrived = 0;
        diagnostic.progress(|_, bytes| arrived = bytes);
        if arrived >= ARTICLE_SIZE as u64 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "active reply never reported progress"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    // Without reconciling progress, `meter.used() + owed` counts the first reply's
    // body twice and `admit_now` would refuse the second request.
    flight.depth = 2;
    flight.measuring = true;
    flight
        .fill(&mut diagnostic)
        .expect("reconciled in-flight progress leaves room for the second body");
    assert_eq!(flight.tickets.len(), 2);

    release.send(()).expect("server waits");
    while diagnostic.outstanding() > 0 {
        let done = diagnostic.next().await.expect("completion");
        flight.complete(&done, None).expect("valid reply");
    }
    assert!(diagnostic.finish().await.is_clean());
}

#[test]
fn a_zero_progress_instant_window_omits_longest_silence() {
    let t0 = Instant::now();
    let mut short = Window::start(t0, 0, 1);
    short.tick(t0 + Duration::from_millis(1), 0);
    short.hear(vec![infinidysk_nntp::Silence {
        longest: Duration::from_millis(1),
        stalls: 0,
    }]);
    let mut sample = Sample::default();
    finish_sample(&mut sample, Some(&short.finish()), 0);
    assert_eq!(sample.longest_silence_ms, None);

    // A genuine 2-second stall with zero bytes still reports its silence.
    let mut stalled = Window::start(t0, 0, 1);
    stalled.tick(t0 + Duration::from_secs(2), 0);
    stalled.hear(vec![infinidysk_nntp::Silence {
        longest: Duration::from_secs(2),
        stalls: 1,
    }]);
    let mut sample = Sample::default();
    finish_sample(&mut sample, Some(&stalled.finish()), 0);
    assert_eq!(sample.longest_silence_ms, Some(2_000));
}

#[test]
fn fmt_bytes_moves_up_a_unit_instead_of_printing_1000() {
    for (bytes, shown) in [
        (999, "999 B"),
        (1_000, "1.0 KB"),
        (99_940, "99.9 KB"),
        (99_960, "100 KB"),
        (999_499, "999 KB"),
        (999_600, "1.0 MB"),
        (99_960_000, "100 MB"),
        (2_432_824_320, "2.4 GB"),
        (999_600_000_000_000, "1000 TB"),
    ] {
        assert_eq!(fmt_bytes(bytes), shown, "{bytes}");
    }
}
