#![allow(clippy::unwrap_used)] // Test helpers outside `#[test]` fns; panics are the assertions.
#![allow(clippy::significant_drop_tightening)] // Each lease lives to its test's end on purpose.

//! Provider diagnostics on production connections, against the loopback server.

use std::sync::Arc;
use std::time::{Duration, Instant};

use infinidysk_nntp::{
    Bandwidth, Busy, Client, Completion, Credentials, DiagnosticRequest, DiagnosticTarget,
    DialProblem, Downloads, Endpoint, LimitEvidence, OpenPlan, Pool, PoolConfig, Provider, Refused,
    Reserve, SETUP_ATTEMPT_MAX_BYTES, Sibling, TlsMode, Usage, Workload,
};
use infinidysk_testkit::{Corpus, Impairment, LoopbackServer, QuitReply, Refusal, post};
use tokio_util::sync::CancellationToken;

const ARTICLE_SIZE: usize = 64 * 1024;
/// `200 loopback ready\r\n`.
const GREETING_LEN: u64 = 20;
/// `281 authentication accepted\r\n`, the reply to `AUTHINFO USER`.
const LOGIN_LEN: u64 = 29;
/// `502 too many connections\r\n`.
const REFUSAL_LEN: u64 = 26;
/// `205 closing connection\r\n`.
const GOODBYE_LEN: u64 = 24;

struct Setup {
    endpoint: Endpoint,
    config: PoolConfig,
}

fn setup(server: &LoopbackServer, max_connections: usize, depth: usize) -> Setup {
    setup_at(server.addr().port(), max_connections, depth)
}

fn setup_at(port: u16, max_connections: usize, depth: usize) -> Setup {
    let endpoint = Endpoint::new(
        "127.0.0.1",
        port,
        TlsMode::Plain,
        None,
        Duration::from_secs(5),
    )
    .unwrap();
    let config = PoolConfig {
        max_connections,
        pipeline_depth: depth,
        idle_timeout: Duration::from_secs(30),
        min_connections: 0,
    };
    Setup { endpoint, config }
}

fn provider(key: &str, setup: Setup, downloads: &Arc<Downloads>) -> Provider {
    Provider {
        pool: Pool::new(setup.endpoint, setup.config, Arc::clone(downloads)).unwrap(),
        key: key.to_owned(),
        name: key.to_owned(),
        priority: 0,
        backbone: None,
    }
}

fn request(key: &str, depth: usize, meter: &Arc<Usage>) -> DiagnosticRequest {
    DiagnosticRequest {
        target: DiagnosticTarget::Enabled {
            key: key.to_owned(),
            reserve: Reserve::Primary,
        },
        siblings: Vec::new(),
        depth,
        meter: Arc::clone(meter),
        uncapped: false,
        wait: Duration::from_secs(2),
        cancel: CancellationToken::new(),
    }
}

const PLAN: OpenPlan = OpenPlan {
    connections: 16,
    parallel: 8,
    starts_per_second: 1000,
};

async fn next(diagnostic: &mut infinidysk_nntp::Diagnostic) -> Completion {
    tokio::time::timeout(Duration::from_secs(5), diagnostic.next())
        .await
        .expect("a completion arrives")
        .unwrap()
}

async fn eventually(what: &str, check: impl Fn() -> bool) {
    for _ in 0..500 {
        if check() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("never: {what}");
}

/// Stops endless tasks and fails on any that ended other than by this stop, such as a
/// panic. `JoinSet::shutdown` would discard it.
async fn stop_all(mut tasks: tokio::task::JoinSet<()>) {
    tasks.abort_all();
    while let Some(ended) = tasks.join_next().await {
        if let Err(error) = ended
            && !error.is_cancelled()
        {
            std::panic::resume_unwind(error.into_panic());
        }
    }
}

#[tokio::test]
async fn a_diagnostic_measures_on_production_workers_and_keeps_the_playback_reserve() {
    let corpus = Corpus::generate(1025, 12, ARTICLE_SIZE);
    let server = LoopbackServer::start(corpus.articles.clone())
        .await
        .unwrap();
    let quota = Arc::new(Usage::default());
    let mut s = setup(&server, 4, 2);
    s.endpoint = s.endpoint.with_usage(Arc::clone(&quota));
    // A shared budget of 5: the reserve's two slots leave three for the diagnostic.
    let downloads = Downloads::new(5);
    let client = Client::new([provider("p", s, &downloads)]);
    client.prewarm(2).await;
    assert_eq!(server.open_connections(), 2);

    let meter = Arc::new(Usage::within(Arc::clone(&quota)));
    let mut diagnostic = client.diagnose(request("p", 2, &meter)).await.unwrap();
    let opening = diagnostic.open(PLAN).await;
    assert_eq!(opening.configured, 4);
    assert_eq!(opening.reused, 2, "idle production sockets are taken over");
    assert_eq!(opening.dialed, 2);
    assert_eq!(opening.peak_open, 4);
    assert_eq!(
        opening.reserved, 1,
        "2–7 usable sockets keep one for playback"
    );
    assert_eq!(opening.tested, 3);
    assert_eq!(opening.depth, 2);
    assert_eq!(
        opening.permit_limit, 3,
        "the shared budget keeps the reserve's slots"
    );
    assert_eq!(opening.limit, LimitEvidence::None);
    assert_eq!(
        opening.setup_bytes,
        2 * GREETING_LEN,
        "only the diagnostic's own connects"
    );
    assert!(diagnostic.reserve_intact());
    assert_eq!(server.logins(), 0, "no credentials, no AUTHINFO");
    assert_eq!(server.open_connections(), 4);

    let ids: Vec<_> = corpus
        .articles
        .iter()
        .map(|a| a.message_id.clone())
        .collect();
    let size = Some(u32::try_from(ARTICLE_SIZE).unwrap());
    let mut sent = Vec::new();
    for (worker, id) in [0, 1, 2].into_iter().zip(&ids) {
        sent.push(diagnostic.send(worker, id, size).unwrap());
    }
    assert_eq!(
        diagnostic.send(0, &ids[3], size),
        Err(Refused::Permits),
        "never into the playback reserve"
    );
    assert_eq!(diagnostic.send(9, &ids[3], size), Err(Refused::NoWorker));
    let mut wire = 0;
    let mut workers = Vec::new();
    for _ in 0..3 {
        let completion = next(&mut diagnostic).await;
        assert!(completion.sent && !completion.after_handover);
        assert_eq!(completion.result.as_ref().ok(), Some(&ARTICLE_SIZE));
        assert!(completion.wire_bytes > ARTICLE_SIZE as u64);
        assert!(completion.status_wait.is_some() && completion.body_time.is_some());
        workers.push(completion.worker);
        wire += completion.wire_bytes;
    }
    workers.sort_unstable();
    assert_eq!(workers, [0, 1, 2], "each request stays on its worker");
    assert_eq!(
        meter.used(),
        opening.setup_bytes + wire,
        "the meter counts exactly its connects and replies"
    );
    assert!(quota.used() >= wire, "and the quota counts them too");
    let counts = server.body_counts();
    assert!(ids[..3].iter().all(|id| counts.get(id) == Some(&1)));

    let cleanup = diagnostic.finish().await;
    assert!(cleanup.is_clean(), "{cleanup:?}");
    assert_eq!(
        cleanup.returned, 1,
        "the kept reserve and one more make the two production had"
    );
    assert_eq!((cleanup.closed, cleanup.verified), (2, 2));
    eventually("the extra sockets said QUIT", || {
        server.quit_commands() == 2
    })
    .await;
    assert_eq!(downloads.available_permits(), 5, "no permit leaked");

    // Production works as before, on the sockets it had.
    client.body(&ids[5], Workload::Stream, None).await.unwrap();
    assert_eq!(server.open_connections(), 2);
}

#[tokio::test]
async fn repeated_tests_restore_a_warm_pool_and_quit_every_extra_socket() {
    let corpus = Corpus::generate(1025, 32, ARTICLE_SIZE);
    let server = LoopbackServer::start(corpus.articles.clone())
        .await
        .unwrap();
    let mut s = setup(&server, 10, 2);
    s.config.min_connections = 2;
    let downloads = Downloads::new(64);
    let client = Arc::new(Client::new([provider("p", s, &downloads)]));
    client.prewarm(2).await;
    assert_eq!(server.open_connections(), 2);

    let mut runs = corpus.articles.chunks(8);
    for run in 1..=3 {
        let articles = runs.next().unwrap();
        let meter = Arc::new(Usage::default());
        let mut diagnostic = client.diagnose(request("p", 2, &meter)).await.unwrap();
        let opening = diagnostic.open(PLAN).await;
        assert_eq!(
            (
                opening.reused,
                opening.dialed,
                opening.reserved,
                opening.tested
            ),
            (2, 8, 2, 8),
            "run {run}"
        );
        for (worker, article) in articles.iter().enumerate() {
            diagnostic.send(worker, &article.message_id, None).unwrap();
        }
        for _ in articles {
            assert!(next(&mut diagnostic).await.result.is_ok());
        }
        let cleanup = diagnostic.finish().await;
        assert!(cleanup.is_clean() && !cleanup.preempted, "{cleanup:?}");
        assert_eq!(
            (cleanup.returned, cleanup.closed, cleanup.verified),
            (0, 8, 8),
            "run {run}: the reserve already restores the warm pair"
        );
        assert_eq!(client.stats()[0].connections.len(), 2, "run {run}");
        eventually("extra sockets closed", || server.open_connections() == 2).await;
        assert_eq!(server.quit_commands(), 8 * run);
    }

    // The job cancels: workers go back at once, and that is not playback.
    let articles = runs.next().unwrap();
    let meter = Arc::new(Usage::default());
    let cancel = CancellationToken::new();
    let mut diagnostic = client
        .diagnose(DiagnosticRequest {
            cancel: cancel.clone(),
            ..request("p", 2, &meter)
        })
        .await
        .unwrap();
    diagnostic.open(PLAN).await;
    let (arrived, release) = server.hold_article(&articles[0].message_id);
    diagnostic.send(0, &articles[0].message_id, None).unwrap();
    arrived.await.unwrap();
    cancel.cancel();
    let finish = tokio::spawn(diagnostic.finish());
    release.send(()).unwrap();
    let cleanup = tokio::time::timeout(Duration::from_secs(5), finish)
        .await
        .unwrap()
        .unwrap();
    assert!(cleanup.handed_over && !cleanup.preempted, "{cleanup:?}");
    assert!(!cleanup.is_clean(), "a handover is never a clean cleanup");
    assert_eq!(cleanup.owed_at_handover, 1);
    assert_eq!(cleanup.closed, 0);
}

#[tokio::test]
async fn playback_while_finish_waits_for_goodbyes_is_recorded_as_preemption() {
    let corpus = Corpus::generate(1025, 9, ARTICLE_SIZE);
    let server = LoopbackServer::start(corpus.articles.clone())
        .await
        .unwrap();
    let mut s = setup(&server, 10, 2);
    s.config.min_connections = 2;
    let downloads = Downloads::new(64);
    let client = Arc::new(Client::new([provider("p", s, &downloads)]));
    client.prewarm(2).await;

    let meter = Arc::new(Usage::default());
    let mut diagnostic = client.diagnose(request("p", 2, &meter)).await.unwrap();
    let opening = diagnostic.open(PLAN).await;
    assert_eq!(opening.tested, 8);
    let (test, play) = corpus.articles.split_at(8);
    for (worker, article) in test.iter().enumerate() {
        diagnostic.send(worker, &article.message_id, None).unwrap();
    }
    for _ in test {
        assert!(next(&mut diagnostic).await.result.is_ok());
    }
    // The extra sockets wait for their 205 while playback starts.
    server.answer_quit(QuitReply::Hang);
    let finish = tokio::spawn(diagnostic.finish());
    eventually("the goodbyes", || server.quit_commands() == 8).await;
    let body = tokio::time::timeout(
        Duration::from_secs(5),
        client.body(&play[0].message_id, Workload::Stream, None),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(body.data.len(), ARTICLE_SIZE);
    let cleanup = tokio::time::timeout(Duration::from_secs(10), finish)
        .await
        .unwrap()
        .unwrap();
    assert!(
        cleanup.preempted && !cleanup.handed_over,
        "playback during the goodbyes: {cleanup:?}"
    );
}

#[tokio::test]
async fn playback_preempts_at_once_and_owed_test_replies_drain_in_production() {
    let corpus = Corpus::generate(1025, 4, ARTICLE_SIZE);
    let server = LoopbackServer::start(corpus.articles.clone())
        .await
        .unwrap();
    let downloads = Downloads::new(32);
    let client = Arc::new(Client::new([provider(
        "p",
        setup(&server, 3, 2),
        &downloads,
    )]));
    let meter = Arc::new(Usage::default());
    let mut diagnostic = client.diagnose(request("p", 2, &meter)).await.unwrap();
    let opening = diagnostic.open(PLAN).await;
    assert_eq!((opening.reserved, opening.tested), (1, 2));
    assert_eq!(opening.setup_bytes, 3 * GREETING_LEN);

    let held = &corpus.articles[0].message_id;
    let (arrived, release) = server.hold_article(held);
    diagnostic.send(0, held, None).unwrap();
    arrived.await.unwrap();

    let started = Instant::now();
    client
        .body(&corpus.articles[1].message_id, Workload::Stream, None)
        .await
        .unwrap();
    assert!(
        started.elapsed() < Duration::from_millis(500),
        "the reserve serves playback at once"
    );
    assert!(diagnostic.preempted());
    assert!(diagnostic.token().is_cancelled());
    assert_eq!(
        diagnostic.send(1, &corpus.articles[2].message_id, None),
        Err(Refused::Ended)
    );

    release.send(()).unwrap();
    let completion = next(&mut diagnostic).await;
    assert!(completion.after_handover);
    assert_eq!(completion.result.as_ref().ok(), Some(&ARTICLE_SIZE));
    assert_eq!(
        meter.used(),
        opening.setup_bytes + completion.wire_bytes,
        "drained bytes stay the test's; playback's never were"
    );
    let cleanup = diagnostic.finish().await;
    assert!(cleanup.preempted && cleanup.handed_over);
    assert!(!cleanup.is_clean());
    eventually("permits are back", || downloads.available_permits() == 32).await;
    // All three workers serve production again.
    let stats = &client.stats()[0];
    assert_eq!(stats.connections.len(), 3);
}

#[tokio::test]
async fn one_socket_tests_at_depth_one_and_playback_waits_only_for_its_owed_reply() {
    let corpus = Corpus::generate(1025, 3, ARTICLE_SIZE);
    let server = LoopbackServer::start(corpus.articles.clone())
        .await
        .unwrap();
    let downloads = Downloads::new(32);
    let client = Arc::new(Client::new([provider(
        "p",
        setup(&server, 1, 4),
        &downloads,
    )]));
    let meter = Arc::new(Usage::default());
    // Prewarm between admission and opening must not lose the only worker.
    let mut cancelled = client.diagnose(request("p", 4, &meter)).await.unwrap();
    client.prewarm(1).await;
    assert!(cancelled.open(PLAN).await.ended);
    drop(cancelled);
    let mut diagnostic = client.diagnose(request("p", 4, &meter)).await.unwrap();
    let opening = diagnostic.open(PLAN).await;
    assert_eq!(opening.reused, 1);
    assert_eq!((opening.reserved, opening.tested, opening.depth), (0, 1, 1));

    let test = &corpus.articles[0].message_id;
    let (arrived, release) = server.hold_article(test);
    diagnostic.send(0, test, None).unwrap();
    assert_eq!(
        diagnostic.send(0, &corpus.articles[2].message_id, None),
        Err(Refused::Full),
        "one outstanding BODY on a single socket"
    );
    arrived.await.unwrap();

    let play = corpus.articles[1].message_id.clone();
    let (play_arrived, play_release) = server.hold_article(&play);
    let playback = tokio::spawn({
        let client = Arc::clone(&client);
        async move { client.body(&play, Workload::Stream, None).await }
    });
    let mut play_arrived = Box::pin(play_arrived);
    assert!(
        tokio::time::timeout(Duration::from_millis(300), &mut play_arrived)
            .await
            .is_err(),
        "no playback command is flushed while the test reply is owed"
    );
    assert!(diagnostic.preempted());
    release.send(()).unwrap();
    play_arrived.await.unwrap();
    play_release.send(()).unwrap();
    playback.await.unwrap().unwrap();
    let completion = next(&mut diagnostic).await;
    assert!(completion.after_handover && completion.result.is_ok());
    assert_eq!(server.open_connections(), 1, "the same socket served both");
}

#[tokio::test]
async fn an_explicit_limit_stops_the_ramp_and_is_reported_with_its_stage() {
    let corpus = Corpus::generate(1025, 2, ARTICLE_SIZE);
    let server = LoopbackServer::start_limited(corpus.articles.clone(), 3)
        .await
        .unwrap();
    let downloads = Downloads::new(64);
    let client = Client::new([provider("p", setup(&server, 8, 2), &downloads)]);
    let meter = Arc::new(Usage::default());
    let mut diagnostic = client.diagnose(request("p", 2, &meter)).await.unwrap();
    let opening = diagnostic
        .open(OpenPlan {
            connections: 8,
            parallel: 4,
            starts_per_second: 20,
        })
        .await;
    assert_eq!(opening.dialed, 3);
    assert_eq!(
        opening.attempts, 4,
        "no start after the first explicit limit"
    );
    assert_eq!(opening.peak_open, 3);
    assert_eq!((opening.reserved, opening.tested), (1, 2));
    match &opening.limit {
        LimitEvidence::Explicit(failure) => {
            assert_eq!(failure.stage, "greeting");
            assert_eq!(failure.problem, DialProblem::Limit);
        }
        other => panic!("{other:?}"),
    }
    let cleanup = diagnostic.finish().await;
    assert_eq!((cleanup.closed, cleanup.verified), (2, 2), "{cleanup:?}");
    // The reserve stays with production; the refusal limited the pool to what opened.
    assert_eq!(client.stats()[0].connections.len(), 1);
}

#[tokio::test]
async fn cancellation_stops_a_silent_handshake_even_after_another_dial_was_refused() {
    use tokio::io::AsyncWriteExt as _;
    use tokio::net::TcpListener;

    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let setup = setup_at(server.local_addr().unwrap().port(), 3, 2);
    let client = Client::new([provider("p", setup, &Downloads::new(8))]);
    let req = request("p", 2, &Arc::default());
    let cancel = req.cancel.clone();
    let mut diagnostic = client.diagnose(req).await.unwrap();
    let replies = async {
        let (mut first, _) = server.accept().await.unwrap();
        first.write_all(b"200 ready\r\n").await.unwrap();
        let (silent, _) = server.accept().await.unwrap();
        let (mut refused, _) = server.accept().await.unwrap();
        refused
            .write_all(b"502 too many connections\r\n")
            .await
            .unwrap();
        eventually("refusal", || client.stats()[0].connect_failures == 1).await;
        cancel.cancel();
        (first, silent)
    };
    let (opening, _sockets) = tokio::time::timeout(Duration::from_secs(2), async {
        tokio::join!(biased; diagnostic.open(PLAN), replies)
    })
    .await
    .expect("cancel stops the pending greeting before its endpoint timeout");
    assert!(opening.ended && matches!(opening.limit, LimitEvidence::Explicit(_)));
    assert_eq!(client.stats()[0].connecting, 0);
}

#[tokio::test]
async fn a_detached_target_never_serves_other_requests_and_closes_with_quit() {
    let corpus = Corpus::generate(1025, 4, ARTICLE_SIZE);
    let enabled = LoopbackServer::start(corpus.articles.clone())
        .await
        .unwrap();
    let disabled = LoopbackServer::start_limited(corpus.articles.clone(), 4)
        .await
        .unwrap();
    let downloads = Downloads::new(32);
    let client = Client::new([provider("p", setup(&enabled, 2, 2), &downloads)]);
    let meter = Arc::new(Usage::default());
    let detached = || DiagnosticRequest {
        target: DiagnosticTarget::Detached {
            key: "off".to_owned(),
            endpoint: setup(&disabled, 5, 2).endpoint,
            max_connections: 5,
            weight_large: false,
        },
        ..request("p", 2, &meter)
    };
    let mut diagnostic = client.diagnose(detached()).await.unwrap();
    let opening = diagnostic.open(PLAN).await;
    assert_eq!((opening.reserved, opening.tested, opening.depth), (0, 4, 2));
    assert!(matches!(opening.limit, LimitEvidence::Explicit(_)));
    assert_eq!(opening.permit_limit, 8, "no playback reserve after refusal");
    assert_eq!(client.stats().len(), 1, "never published to the client");
    for (worker, article) in corpus.articles.iter().enumerate() {
        diagnostic.send(worker, &article.message_id, None).unwrap();
    }
    for _ in 0..4 {
        assert!(next(&mut diagnostic).await.result.is_ok());
    }
    let cleanup = diagnostic.finish().await;
    assert_eq!(
        (cleanup.returned, cleanup.closed, cleanup.verified),
        (0, 4, 4)
    );
    eventually("all sockets closed", || disabled.open_connections() == 0).await;
    assert_eq!(disabled.quit_commands(), 4);
    assert_eq!(enabled.open_connections(), 0);

    // Dropping a detached lease with a held reply closes it at once instead of draining.
    let mut cancelled = client.diagnose(detached()).await.unwrap();
    cancelled.open(PLAN).await;
    let id = &corpus.articles[0].message_id;
    let (asked, release) = disabled.hold_article(id);
    cancelled.send(0, id, None).unwrap();
    tokio::time::timeout(Duration::from_secs(2), asked)
        .await
        .unwrap()
        .unwrap();
    drop(cancelled);
    // The client releases the detached slot immediately without waiting for `release`.
    let mut reopened = client
        .diagnose(DiagnosticRequest {
            wait: Duration::from_millis(200),
            ..detached()
        })
        .await
        .expect("dropped detached lease releases its slot without waiting for the reply");
    drop(release);
    eventually("cancelled detached sockets closed on server", || {
        disabled.open_connections() == 0
    })
    .await;

    // A detached socket still closing on QUIT must not be hidden from the next lease.
    disabled.answer_quit(QuitReply::Hang);
    reopened.open(PLAN).await;
    drop(reopened);
    let retry = DiagnosticRequest {
        wait: Duration::from_millis(50),
        ..detached()
    };
    assert!(matches!(
        client.diagnose(retry).await,
        Err(Busy::Deadline(_))
    ));
    eventually("hanging QUIT sockets closed", || {
        disabled.open_connections() == 0
    })
    .await;
}

#[tokio::test]
async fn a_detached_target_applies_large_article_weighting_without_enabled_providers() {
    let corpus = Corpus::generate(1025, 2, ARTICLE_SIZE);
    let disabled = LoopbackServer::start(corpus.articles.clone())
        .await
        .unwrap();
    // Above the 2,097,152-byte `weight-large` threshold: three permits by size, the
    // whole depth of four under the experiment.
    let large = Some(3_000_000);
    for weight_large in [false, true] {
        let client = Client::new([]);
        let meter = Arc::new(Usage::default());
        let mut diagnostic = client
            .diagnose(DiagnosticRequest {
                target: DiagnosticTarget::Detached {
                    key: "off".to_owned(),
                    endpoint: setup(&disabled, 1, 4).endpoint,
                    max_connections: 1,
                    weight_large,
                },
                ..request("p", 4, &meter)
            })
            .await
            .unwrap();
        let opening = diagnostic.open(PLAN).await;
        assert_eq!((opening.tested, opening.depth), (1, 4));
        let ids: Vec<_> = corpus.articles.iter().map(|a| &a.message_id).collect();
        diagnostic.send(0, ids[0], large).unwrap();
        let small = diagnostic.send(0, ids[1], Some(1_000));
        if weight_large {
            assert_eq!(small, Err(Refused::Permits), "the large one took the depth");
        } else {
            small.unwrap();
        }
        while let Some(completion) = diagnostic.next().await {
            assert!(completion.result.is_ok());
        }
        assert_eq!(diagnostic.finish().await.closed, 1);
    }
}

#[tokio::test]
async fn playback_arriving_while_a_lease_waits_for_the_gate_wins() {
    let corpus = Corpus::generate(1025, 1, ARTICLE_SIZE);
    let server = LoopbackServer::start(corpus.articles.clone())
        .await
        .unwrap();
    let downloads = Downloads::new(32);
    let client = Arc::new(Client::new([provider(
        "p",
        setup(&server, 2, 2),
        &downloads,
    )]));

    // A manual check holds the gate open while the diagnostic waits for it.
    let check = client.admit_check().unwrap();
    let diagnose = tokio::spawn({
        let client = Arc::clone(&client);
        async move {
            let meter = Arc::new(Usage::default());
            client.diagnose(request("p", 2, &meter)).await.err()
        }
    });
    eventually("the diagnostic registers", || client.lease_registered()).await;
    assert!(!diagnose.is_finished(), "waits for the check");
    client
        .body(&corpus.articles[0].message_id, Workload::Stream, None)
        .await
        .unwrap();
    drop(check);
    assert_eq!(diagnose.await.unwrap(), Some(Busy::Playback));
}

#[tokio::test]
async fn checks_and_leases_exclude_each_other() {
    let server = LoopbackServer::start([]).await.unwrap();
    let downloads = Downloads::new(32);
    let client = Client::new([provider("p", setup(&server, 2, 2), &downloads)]);
    let meter = Arc::new(Usage::default());
    let check = client.admit_check().unwrap();
    let busy = client
        .diagnose(DiagnosticRequest {
            wait: Duration::from_millis(50),
            ..request("p", 2, &meter)
        })
        .await
        .err();
    assert_eq!(busy, Some(Busy::Deadline("background work")));
    drop(check);
    let diagnostic = client.diagnose(request("p", 2, &meter)).await.unwrap();
    assert!(client.admit_check().is_none(), "a new check is busy");
    assert_eq!(
        client.diagnose(request("p", 2, &meter)).await.err(),
        Some(Busy::Active)
    );
    assert_eq!(
        client.retry("p").await.map(|r| r.is_err()),
        Some(true),
        "a manual retry is refused too"
    );
    drop(diagnostic);
    assert!(client.admit_check().is_some());
}

#[tokio::test]
async fn idle_sibling_sockets_beyond_their_reserve_close_and_redials_wait() {
    let corpus = Corpus::generate(1025, 2, ARTICLE_SIZE);
    let server = LoopbackServer::start(corpus.articles.clone())
        .await
        .unwrap();
    let downloads = Downloads::new(64);
    let client = Client::new([
        provider("target", setup(&server, 4, 2), &downloads),
        provider("sibling", setup(&server, 4, 2), &downloads),
    ]);
    let open = |key: &str| {
        client
            .stats()
            .into_iter()
            .find(|s| s.key == key)
            .map(|s| s.connections.len())
            .unwrap()
    };
    client.prewarm(6).await;
    assert_eq!((open("target"), open("sibling")), (3, 3));

    let meter = Arc::new(Usage::default());
    let mut diagnostic = client
        .diagnose(DiagnosticRequest {
            siblings: vec![Sibling {
                key: "sibling".to_owned(),
                reserve: Reserve::Primary,
            }],
            ..request("target", 2, &meter)
        })
        .await
        .unwrap();
    let opening = diagnostic
        .open(OpenPlan {
            connections: 3,
            ..PLAN
        })
        .await;
    assert_eq!((opening.sibling_open, opening.sibling_closed), (1, 2));
    assert_eq!(server.quit_commands(), 2, "closed with a confirmed QUIT");
    assert_eq!((opening.reused, opening.dialed), (3, 0));
    // The warm floor does not redial the sibling while the lease holds the account.
    client.warm().await;
    assert_eq!(open("sibling"), 1);
    drop(diagnostic);
    assert_eq!(open("target"), 3, "the target's workers are back");
}

#[tokio::test]
async fn uncapped_test_replies_skip_the_limit_and_are_never_billed_to_playback() {
    let big = post("big", "a.bin", &vec![7u8; 200_000], 200_000);
    let small = post("small", "b.bin", &[3u8; 4_000], 4_000);
    let server = LoopbackServer::start(big.iter().chain(&small).cloned())
        .await
        .unwrap();
    let limit = Arc::new(Bandwidth::new(Some(40_000)));
    let mut s = setup(&server, 1, 2);
    s.endpoint = s.endpoint.with_bandwidth(Arc::clone(&limit));
    let downloads = Downloads::new(8);
    let client = Client::new([provider("p", s, &downloads)]);
    client.prewarm(1).await;

    let meter = Arc::new(Usage::default());
    let mut diagnostic = client
        .diagnose(DiagnosticRequest {
            uncapped: true,
            ..request("p", 2, &meter)
        })
        .await
        .unwrap();
    let opening = diagnostic.open(PLAN).await;
    assert_eq!((opening.reused, opening.tested), (1, 1));
    let started = Instant::now();
    diagnostic.send(0, &big[0].message_id, None).unwrap();
    assert_eq!(next(&mut diagnostic).await.result.ok(), Some(200_000));
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "200 kB at 40 kB/s would take about five seconds"
    );
    assert!(meter.used() > 200_000);
    let cleanup = diagnostic.finish().await;
    assert_eq!(cleanup.returned, 1);

    // The same socket serves playback without paying for the test's bytes.
    let started = Instant::now();
    client
        .body(&small[0].message_id, Workload::Stream, None)
        .await
        .unwrap();
    assert!(started.elapsed() < Duration::from_secs(1));
    assert_eq!(server.open_connections(), 1);
}

/// A target that logs in, so a [`Refusal::Login`] limit applies.
fn login_setup(server: &LoopbackServer, max_connections: usize, depth: usize) -> Setup {
    let mut s = setup(server, max_connections, depth);
    s.endpoint = Endpoint::new(
        "127.0.0.1",
        server.addr().port(),
        TlsMode::Plain,
        Some(Credentials {
            username: "user".to_owned(),
            password: "pass".to_owned(),
        }),
        Duration::from_secs(5),
    )
    .unwrap();
    s
}

#[tokio::test]
async fn setup_and_teardown_count_for_the_meter_once_and_playback_never_does() {
    let corpus = Corpus::generate(1025, 8, ARTICLE_SIZE);
    let server = LoopbackServer::start_limited(corpus.articles.clone(), 3)
        .await
        .unwrap();
    let quota = Arc::new(Usage::default());
    let mut s = login_setup(&server, 4, 2);
    s.endpoint = s.endpoint.with_usage(Arc::clone(&quota));
    let downloads = Downloads::new(32);
    let client = Client::new([provider("p", s, &downloads)]);
    client.prewarm(1).await;
    let production = quota.used();
    assert_eq!(production, GREETING_LEN + LOGIN_LEN);

    let meter = Arc::new(Usage::within(Arc::clone(&quota)));
    let mut diagnostic = client.diagnose(request("p", 2, &meter)).await.unwrap();
    let plan = OpenPlan {
        connections: 4,
        parallel: 4,
        starts_per_second: 20,
    };
    let opening = diagnostic.open(plan).await;
    assert_eq!(
        (opening.reused, opening.dialed, opening.attempts),
        (1, 2, 3)
    );
    assert!(opening.attempts <= plan.max_attempts());
    assert!(matches!(opening.limit, LimitEvidence::Explicit(_)));
    // Two logins and the refused greeting, which counts too.
    let setup_bytes = 2 * (GREETING_LEN + LOGIN_LEN) + REFUSAL_LEN;
    assert_eq!(opening.setup_bytes, setup_bytes);
    assert!(setup_bytes <= opening.attempts as u64 * SETUP_ATTEMPT_MAX_BYTES);
    assert_eq!(meter.used(), setup_bytes);
    assert_eq!(quota.used(), production + setup_bytes, "each byte once");
    // The reserve is one of the diagnostic's new sockets, never tested.
    assert_eq!((opening.reserved, opening.tested), (1, 2));

    let mut wire = 0;
    for (worker, article) in corpus.articles.iter().take(2).enumerate() {
        diagnostic.send(worker, &article.message_id, None).unwrap();
    }
    while let Some(completion) = diagnostic.next().await {
        assert!(completion.result.is_ok());
        wire += completion.wire_bytes;
    }
    assert_eq!(diagnostic.outstanding(), 0);
    assert_eq!(meter.used(), setup_bytes + wire);

    let cleanup = diagnostic.finish().await;
    assert!(cleanup.is_clean(), "{cleanup:?}");
    assert_eq!(
        (cleanup.returned, cleanup.closed, cleanup.verified),
        (0, 2, 2),
        "the kept reserve is the one socket production had"
    );
    let total = setup_bytes + wire + 2 * GOODBYE_LEN;
    assert_eq!(
        meter.used(),
        total,
        "the QUITs of sockets it closed are its own"
    );
    assert_eq!(quota.used(), production + total);

    // Later playback on every remaining socket, the untested reserve included, is
    // production's alone.
    let before = quota.used();
    let body = |i: usize| client.body(&corpus.articles[i].message_id, Workload::Stream, None);
    let reads = tokio::join!(body(2), body(3), body(4), body(5));
    for read in [reads.0, reads.1, reads.2, reads.3] {
        read.unwrap();
    }
    // Production may also redial the slot the closed socket freed; its login is
    // production's too.
    assert!(client.stats()[0].connections.len() >= 2);
    assert!(quota.used() > before + 4 * ARTICLE_SIZE as u64);
    assert_eq!(meter.used(), total, "nothing after the end is billed to it");
}

#[tokio::test]
async fn finish_waits_for_replies_owed_at_handover_while_playback_runs() {
    let corpus = Corpus::generate(1025, 8, ARTICLE_SIZE);
    let server = LoopbackServer::start(corpus.articles.clone())
        .await
        .unwrap();
    let quota = Arc::new(Usage::default());
    let mut s = setup(&server, 3, 2);
    s.endpoint = s.endpoint.with_usage(Arc::clone(&quota));
    let downloads = Downloads::new(32);
    let client = Arc::new(Client::new([provider("p", s, &downloads)]));
    let meter = Arc::new(Usage::within(Arc::clone(&quota)));
    let mut diagnostic = client.diagnose(request("p", 2, &meter)).await.unwrap();
    let opening = diagnostic.open(PLAN).await;
    assert_eq!((opening.reserved, opening.tested), (1, 2));
    assert_eq!(opening.setup_bytes, 3 * GREETING_LEN);

    let ids: Vec<_> = corpus.articles.iter().map(|a| &a.message_id).collect();
    let (a_arrived, a_release) = server.hold_article(ids[0]);
    let (b_arrived, b_release) = server.hold_article(ids[1]);
    diagnostic.send(0, ids[0], None).unwrap();
    // Queued behind the held reply on the same socket.
    diagnostic.send(0, ids[2], None).unwrap();
    diagnostic.send(1, ids[1], None).unwrap();
    a_arrived.await.unwrap();
    b_arrived.await.unwrap();

    let before = quota.used();
    let started = Instant::now();
    client.body(ids[3], Workload::Stream, None).await.unwrap();
    assert!(
        started.elapsed() < Duration::from_millis(500),
        "the reserve serves playback at once"
    );
    let playback = quota.used() - before;
    assert!(playback > ARTICLE_SIZE as u64);
    assert!(diagnostic.preempted() && diagnostic.token().is_cancelled());
    assert_eq!(
        meter.used(),
        opening.setup_bytes,
        "playback is not the test's"
    );

    // The token is already set; finish still owns the three owed replies.
    let mut finish = tokio::spawn(diagnostic.finish());
    assert!(
        tokio::time::timeout(Duration::from_millis(200), &mut finish)
            .await
            .is_err(),
        "finish waits for the replies owed at handover"
    );
    a_release.send(()).unwrap();
    b_release.send(()).unwrap();
    let cleanup = tokio::time::timeout(Duration::from_secs(5), finish)
        .await
        .unwrap()
        .unwrap();
    assert!(cleanup.preempted);
    assert_eq!(cleanup.owed_at_handover, 3);
    assert_eq!(cleanup.completions.len(), 3);
    let mut sequences: Vec<_> = cleanup.completions.iter().map(|c| c.sequence).collect();
    sequences.sort_unstable();
    assert_eq!(sequences, [1, 2, 3], "each exactly once");
    assert!(
        cleanup
            .completions
            .iter()
            .all(|c| c.after_handover && c.sent && c.result.is_ok())
    );
    let wire: u64 = cleanup.completions.iter().map(|c| c.wire_bytes).sum();
    let total = opening.setup_bytes + wire;
    assert_eq!(meter.used(), total);
    assert_eq!(quota.used(), total + playback);
    assert_eq!(downloads.available_permits(), 32, "no permit leaked");

    // The workers drained the test's replies and serve playback for production.
    let body = |i: usize| client.body(ids[i], Workload::Stream, None);
    let reads = tokio::join!(body(4), body(5), body(6));
    for read in [reads.0, reads.1, reads.2] {
        read.unwrap();
    }
    assert_eq!(server.open_connections(), 3);
    assert_eq!(meter.used(), total, "nothing after the end is billed to it");
}

#[tokio::test]
async fn a_pinned_stat_preflight_completes_on_its_worker_with_its_end_time() {
    let corpus = Corpus::generate(1025, 2, ARTICLE_SIZE);
    let server = LoopbackServer::start(corpus.articles.clone())
        .await
        .unwrap();
    let downloads = Downloads::new(32);
    let client = Client::new([provider("p", setup(&server, 2, 2), &downloads)]);
    let meter = Arc::new(Usage::default());
    let mut diagnostic = client.diagnose(request("p", 2, &meter)).await.unwrap();
    let opening = diagnostic.open(PLAN).await;
    assert_eq!((opening.reserved, opening.tested), (1, 1));
    assert!(diagnostic.next().await.is_none(), "nothing outstanding");
    assert_eq!(diagnostic.stat(0, "not a<id"), Err(Refused::Invalid));
    assert_eq!(diagnostic.stat(4, "x@test"), Err(Refused::NoWorker));

    let sent = Instant::now();
    let present = diagnostic.stat(0, &corpus.articles[0].message_id).unwrap();
    let missing = diagnostic.stat(0, "missing@test").unwrap();
    assert_eq!(
        diagnostic.stat(0, &corpus.articles[1].message_id),
        Err(Refused::Full),
        "STAT counts against the worker's depth"
    );
    let first = next(&mut diagnostic).await;
    let second = next(&mut diagnostic).await;
    let received = Instant::now();
    assert_eq!(
        (first.sequence, second.sequence),
        (present, missing),
        "in order on its one worker"
    );
    assert_eq!(first.result.as_ref().ok(), Some(&0));
    assert!(matches!(
        second.result,
        Err(infinidysk_nntp::Error::NotFound)
    ));
    for completion in [&first, &second] {
        assert!(completion.sent && !completion.after_handover);
        assert_eq!(completion.worker, 0);
        assert!(completion.status_wait.is_none() && completion.body_time.is_none());
        assert!(completion.wire_bytes > 0);
        assert!(sent <= completion.at && completion.at <= received);
    }
    assert!(first.at <= second.at);
    assert_eq!(
        meter.used(),
        opening.setup_bytes + first.wire_bytes + second.wire_bytes
    );
    assert_eq!((server.stat_commands(), server.body_commands()), (2, 0));
    // No missing-article memory, breaker or health statistics for test requests.
    let stats = &client.stats()[0];
    assert_eq!(stats.trips, 0);
    assert!(
        stats
            .workloads
            .iter()
            .all(|w| w.attempts.iter().all(|&n| n == 0) && w.failed == 0)
    );
    let cleanup = diagnostic.finish().await;
    assert!(cleanup.is_clean(), "{cleanup:?}");
    client
        .stat(&corpus.articles[0].message_id, Workload::Stream, None)
        .await
        .unwrap();
}

#[tokio::test]
async fn finish_joins_a_login_when_the_caller_stops_waiting_for_open() {
    let server = LoopbackServer::start([]).await.unwrap();
    let (arrived, _release) = server.hold_login();
    let target = login_setup(&server, 1, 1);
    let client = Client::new([provider("p", target, &Downloads::new(2))]);
    let mut diagnostic = client
        .diagnose(request("p", 1, &Arc::default()))
        .await
        .unwrap();
    tokio::select! {
        result = arrived => result.unwrap(),
        _ = diagnostic.open(PLAN) => panic!("login still held"),
    }
    assert_eq!(client.stats()[0].connecting, 1);
    diagnostic.finish().await;
    assert_eq!(client.stats()[0].connecting, 0);
}

const LOGIN_LIMIT: &str = "481 too many connections for this account";

#[tokio::test]
async fn a_login_limit_below_the_configured_count_measures_only_the_productive_cohort() {
    const CONFIGURED: usize = 50;
    const ACCEPTED: usize = 30;
    const DEPTH: usize = 2;
    let corpus = Corpus::generate(1025, 56, ARTICLE_SIZE);
    let server = LoopbackServer::start(corpus.articles.clone())
        .await
        .unwrap();
    server.limit_slots(ACCEPTED, Refusal::Login(LOGIN_LIMIT.to_owned()));
    let downloads = Downloads::new(256);
    let client = Client::new([provider(
        "p",
        login_setup(&server, CONFIGURED, DEPTH),
        &downloads,
    )]);
    let meter = Arc::new(Usage::default());
    let mut diagnostic = client.diagnose(request("p", DEPTH, &meter)).await.unwrap();
    let plan = OpenPlan {
        connections: CONFIGURED,
        ..PLAN
    };
    let opening = tokio::time::timeout(Duration::from_secs(10), diagnostic.open(plan))
        .await
        .expect("the ramp stops at the refusal");
    assert_eq!(opening.configured, CONFIGURED);
    assert_eq!((opening.reused, opening.dialed), (0, ACCEPTED));
    assert_eq!(opening.peak_open, ACCEPTED, "never the configured 50");
    assert_eq!(server.peak_authenticated(), ACCEPTED);
    assert_eq!(
        (opening.reserved, opening.tested),
        (2, 28),
        "8 or more usable sockets keep two for playback"
    );
    assert!(diagnostic.reserve_intact());
    match &opening.limit {
        LimitEvidence::Explicit(failure) => {
            assert_eq!(failure.stage, "auth");
            assert_eq!(failure.problem, DialProblem::Limit);
        }
        other => panic!("{other:?}"),
    }
    // Every refused connect is reported; none was retried, and only connects already
    // under way when the first refusal came settled after it.
    assert_eq!(opening.attempts, ACCEPTED + opening.failures.len());
    assert!((1..=PLAN.parallel).contains(&opening.failures.len()));
    assert_eq!(server.logins(), opening.attempts);
    assert_eq!(server.limit_refusals(), opening.failures.len());
    assert!(
        opening
            .failures
            .iter()
            .all(|f| f.problem == DialProblem::Limit)
    );
    assert_eq!(opening.depth, DEPTH);
    assert_eq!(opening.permit_limit, opening.tested * DEPTH);

    let size = Some(u32::try_from(ARTICLE_SIZE).unwrap());
    let ids: Vec<_> = corpus
        .articles
        .iter()
        .map(|a| a.message_id.as_str())
        .collect();
    for (n, id) in ids.iter().enumerate() {
        diagnostic.send(n % opening.tested, id, size).unwrap();
    }
    assert_eq!(
        diagnostic.send(0, ids[0], size),
        Err(Refused::Full),
        "no request beyond the trial depth"
    );
    let mut per_worker = vec![0; opening.tested];
    let mut connections = std::collections::HashSet::new();
    let mut wire = 0;
    for _ in 0..ids.len() {
        let completion = next(&mut diagnostic).await;
        assert!(completion.sent && !completion.after_handover);
        assert_eq!(completion.result.as_ref().ok(), Some(&ARTICLE_SIZE));
        per_worker[completion.worker] += 1;
        connections.insert(completion.connection);
        wire += completion.wire_bytes;
    }
    assert!(per_worker.iter().all(|&n| n == DEPTH), "{per_worker:?}");
    assert_eq!(connections.len(), 28, "28 distinct productive sockets");
    assert_eq!(meter.used(), opening.setup_bytes + wire);
    assert!(
        server.body_counts().values().all(|&n| n == 1),
        "no BODY was sent twice"
    );
    assert_eq!(server.body_commands(), ids.len());
    assert_eq!(
        server.logins(),
        opening.attempts,
        "no new dial while measuring"
    );
    assert_eq!(server.authenticated_connections(), ACCEPTED);

    let cleanup = diagnostic.finish().await;
    assert!(cleanup.is_clean(), "{cleanup:?}");
    assert_eq!(
        (cleanup.returned, cleanup.closed, cleanup.verified),
        (0, 28, 28)
    );
    assert!(cleanup.completions.is_empty());
    eventually("the cohort said QUIT", || server.quit_commands() == 28).await;
    assert_eq!(downloads.available_permits(), 256, "no permit leaked");
    assert_eq!(client.stats()[0].connections.len(), 2, "the reserve stays");
}

#[tokio::test]
async fn playback_falls_back_while_a_closed_slot_lingers_and_recovers_when_it_returns() {
    let corpus = Corpus::generate(1025, 3, ARTICLE_SIZE);
    let primary = LoopbackServer::start(corpus.articles.clone())
        .await
        .unwrap();
    let fallback = LoopbackServer::start(corpus.articles.clone())
        .await
        .unwrap();
    primary.limit_slots(1, Refusal::Login(LOGIN_LIMIT.to_owned()));
    let downloads = Downloads::new(32);
    let client = Client::new([
        provider("p", login_setup(&primary, 1, 2), &downloads),
        Provider {
            priority: 1,
            ..provider("f", setup(&fallback, 2, 2), &downloads)
        },
    ]);
    let stats = |key: &str| client.stats().into_iter().find(|s| s.key == key).unwrap();

    // A one-socket account: the diagnostic owns its only slot and closes it.
    let meter = Arc::new(Usage::default());
    let mut diagnostic = client.diagnose(request("p", 2, &meter)).await.unwrap();
    let opening = diagnostic.open(PLAN).await;
    assert_eq!((opening.reserved, opening.tested, opening.depth), (0, 1, 1));
    diagnostic
        .send(0, &corpus.articles[0].message_id, None)
        .unwrap();
    assert!(next(&mut diagnostic).await.result.is_ok());
    // The provider keeps counting the closed socket until told otherwise.
    primary.delay_slot_release(Duration::from_secs(60));
    let cleanup = diagnostic.finish().await;
    assert_eq!((cleanup.closed, cleanup.verified), (1, 1), "{cleanup:?}");
    eventually("the socket closed", || primary.open_connections() == 0).await;
    assert_eq!(primary.held_slots(), 1, "its slot still counts");
    assert_eq!(stats("p").live, 0);

    // Playback right after the close: the replacement login is refused, and the
    // fallback serves at once instead of a zero-live limit pause.
    let logins = primary.logins();
    let started = Instant::now();
    client
        .body(&corpus.articles[1].message_id, Workload::Stream, None)
        .await
        .unwrap();
    assert!(
        started.elapsed() < Duration::from_millis(500),
        "fallback without waiting: {:?}",
        started.elapsed()
    );
    assert_eq!(primary.logins(), logins + 1, "one refused replacement");
    assert_eq!(primary.limit_refusals(), 1);
    assert_eq!(fallback.body_commands(), 1);
    assert!(stats("p").paused.is_none(), "no limit pause");

    // The provider frees the slot: the next paced connect replaces it.
    primary.release_slots();
    eventually("the slot is free", || primary.held_slots() == 0).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let id = &corpus.articles[2].message_id;
    client.body(id, Workload::Stream, None).await.unwrap();
    assert_eq!(primary.body_counts().get(id), Some(&1), "served by p again");
    assert_eq!(fallback.body_commands(), 1);
    assert_eq!(primary.authenticated_connections(), 1);
    assert!(stats("p").paused.is_none());
    assert_eq!(downloads.available_permits(), 32);
}

/// Loopback pace for the slow test body: 64 kB chunks about a third of a second apart,
/// so the reply is slow but never quiet for the 2 s silence guard.
const PACED: u64 = 200_000;
/// About 3.5 s at [`PACED`]: it is still arriving well past 1.5 s after any handover.
const SLOW_BODY: usize = 700_000;
const SMALL: usize = 4_000;
/// The silence guard for a reply nobody waits for any more (`DRAIN_STALL`).
const SILENCE: Duration = Duration::from_secs(2);

/// One enabled provider with a single socket, so playback must share the test's, and
/// an endpoint timeout far beyond the silence guard.
fn single_socket(server: &LoopbackServer, downloads: &Arc<Downloads>) -> Client {
    let mut s = setup(server, 1, 4);
    s.endpoint = Endpoint::new(
        "127.0.0.1",
        server.addr().port(),
        TlsMode::Plain,
        None,
        Duration::from_secs(30),
    )
    .unwrap();
    Client::new([provider("p", s, downloads)])
}

/// The provider's one open connection.
fn only_connection(client: &Client) -> u32 {
    let connections = &client.stats()[0].connections;
    assert_eq!(connections.len(), 1);
    connections[0].id
}

#[tokio::test]
async fn a_test_body_still_arriving_at_handover_finishes_on_its_socket_before_playback() {
    let slow = Corpus::generate(1025, 1, SLOW_BODY).data;
    let small = Corpus::generate(1025, 2, SMALL).data;
    let test = post("slow", "a.bin", &slow, SLOW_BODY);
    let play = post("play", "b.bin", &small, SMALL);
    let server = LoopbackServer::start_impaired(
        test.iter().chain(&play).cloned(),
        Impairment {
            bandwidth: Some(PACED),
            ..Impairment::default()
        },
    )
    .await
    .unwrap();
    let downloads = Downloads::new(32);
    let client = Arc::new(single_socket(&server, &downloads));
    client.prewarm(1).await;
    let socket = only_connection(&client);
    // Control: the same playback workload on the idle warm socket.
    let started = Instant::now();
    let body = client
        .body(&play[0].message_id, Workload::Stream, None)
        .await
        .unwrap();
    let control = started.elapsed();
    assert_eq!(&body.data[..], &small[..SMALL]);

    let meter = Arc::new(Usage::default());
    let mut diagnostic = client.diagnose(request("p", 4, &meter)).await.unwrap();
    let opening = diagnostic.open(PLAN).await;
    assert_eq!(
        (
            opening.reused,
            opening.reserved,
            opening.tested,
            opening.depth
        ),
        (1, 0, 1, 1)
    );
    // Opening may meter setup traffic; only the delta from here is the BODY's.
    let opened = meter.used();
    diagnostic.send(0, &test[0].message_id, None).unwrap();
    eventually("the test body is under way", || {
        meter.used() - opened > 2 * 64 * 1024
    })
    .await;

    let started = Instant::now();
    let playback = tokio::spawn({
        let (client, id) = (Arc::clone(&client), play[1].message_id.clone());
        async move {
            let body = client.body(&id, Workload::Stream, None).await;
            (body, started.elapsed())
        }
    });
    eventually("playback preempts", || diagnostic.preempted()).await;
    let completion = next(&mut diagnostic).await;
    let drained = started.elapsed();
    assert!(completion.sent && completion.after_handover);
    assert_eq!(
        completion.result.as_ref().ok(),
        Some(&SLOW_BODY),
        "the whole body, CRC-checked"
    );
    assert_eq!(completion.connection, socket);
    assert!(
        drained >= Duration::from_millis(1500),
        "the handed-back body kept arriving: {drained:?}"
    );

    let (body, first_usable) = playback.await.unwrap();
    let body = body.unwrap();
    assert_eq!(&body.data[..], &small[SMALL..], "no test bytes in playback");
    assert!(
        first_usable <= drained + control + Duration::from_millis(300),
        "playback waits only for the owed reply: {first_usable:?}, drained {drained:?}, \
         control {control:?}"
    );
    assert_eq!(
        meter.used() - opened,
        completion.wire_bytes,
        "the test owns its reply and nothing of playback's"
    );
    assert_eq!(server.peak_connections(), 1, "no redial");
    assert_eq!(
        only_connection(&client),
        socket,
        "the same socket served both"
    );
    assert_eq!(server.body_counts().get(&test[0].message_id), Some(&1));
    let cleanup = diagnostic.finish().await;
    assert!(cleanup.preempted);
    eventually("permits are back", || downloads.available_permits() == 32).await;
}

#[tokio::test]
async fn a_test_body_silent_mid_body_at_handover_is_cut_by_the_silence_guard() {
    let corpus = Corpus::generate(1025, 4, ARTICLE_SIZE);
    let article = |i: usize| &corpus.data[i * ARTICLE_SIZE..(i + 1) * ARTICLE_SIZE];
    let server = LoopbackServer::start(corpus.articles.clone())
        .await
        .unwrap();
    let downloads = Downloads::new(32);
    let client = Arc::new(single_socket(&server, &downloads));
    client.prewarm(1).await;
    let socket = only_connection(&client);
    let started = Instant::now();
    client
        .body(&corpus.articles[1].message_id, Workload::Stream, None)
        .await
        .unwrap();
    let control = started.elapsed();

    let meter = Arc::new(Usage::default());
    let mut diagnostic = client.diagnose(request("p", 4, &meter)).await.unwrap();
    let opening = diagnostic.open(PLAN).await;
    assert_eq!(
        (opening.reused, opening.reserved, opening.tested),
        (1, 0, 1)
    );
    let opened = meter.used();
    let test = &corpus.articles[0].message_id;
    // The release is kept, so the provider stays silent mid-body with the socket open.
    let (arrived, release) = server.drop_midway(test);
    diagnostic.send(0, test, None).unwrap();
    arrived.await.unwrap();
    eventually("half the body was read", || {
        meter.used() - opened > ARTICLE_SIZE as u64 / 3
    })
    .await;

    let started = Instant::now();
    let body = tokio::time::timeout(
        Duration::from_secs(10),
        client.body(&corpus.articles[2].message_id, Workload::Stream, None),
    )
    .await
    .expect("playback recovers before the endpoint timeout")
    .unwrap();
    let first_usable = started.elapsed();
    assert!(diagnostic.preempted());
    assert_eq!(&body.data[..], article(2), "no test bytes in playback");
    // The ordinary guards would wait 5 s (progress grace) or 10 s (reply timeout).
    assert!(
        first_usable <= SILENCE + control + Duration::from_millis(500),
        "recovery starts at the silence guard: {first_usable:?}, control {control:?}"
    );
    assert_ne!(
        only_connection(&client),
        socket,
        "the silent socket was replaced"
    );

    let completion = next(&mut diagnostic).await;
    assert!(completion.sent && completion.after_handover);
    assert!(completion.result.is_err(), "{:?}", completion.result);
    assert_eq!(completion.connection, socket);
    assert_eq!(meter.used() - opened, completion.wire_bytes);
    assert!(completion.wire_bytes < corpus.articles[0].wire.len() as u64);
    let cleanup = diagnostic.finish().await;
    assert!(cleanup.preempted);

    // The test's silence is no provider failure: playback is not paused or demoted.
    let stats = &client.stats()[0];
    assert_eq!((stats.trips, stats.connect_failures), (0, 0));
    assert!(stats.paused.is_none());
    let started = Instant::now();
    let body = client
        .body(&corpus.articles[3].message_id, Workload::Stream, None)
        .await
        .unwrap();
    assert_eq!(&body.data[..], article(3));
    assert!(started.elapsed() < Duration::from_secs(1));
    eventually("permits are back", || downloads.available_permits() == 32).await;
    drop(release);
}

/// Reads `ids` at once, as a stream's prefetch does after a seek; returns when the last
/// body arrived.
async fn read_after_seek(client: &Arc<Client>, ids: &[String]) -> Duration {
    let started = Instant::now();
    let mut reads = tokio::task::JoinSet::new();
    for id in ids {
        let (client, id) = (Arc::clone(client), id.clone());
        reads.spawn(async move { client.body(&id, Workload::Stream, None).await });
    }
    while let Some(read) = reads.join_next().await {
        read.unwrap().unwrap();
    }
    started.elapsed()
}

#[tokio::test]
async fn capped_playback_after_preemption_gets_the_whole_limit_while_test_replies_drain() {
    // A live-like shape: 10 sockets at depth 4 under a 10 MB/s download limit, an
    // 8 MB seek, and 32 test replies of about 730 kB owed at handover.
    const SIZE: usize = 700 * 1024;
    const SEEK: usize = 11;
    const TESTED: usize = 8;
    const DEPTH: usize = 4;
    let corpus = Corpus::generate(1025, SEEK + TESTED * DEPTH, SIZE);
    let server = LoopbackServer::start_impaired(
        corpus.articles.clone(),
        Impairment {
            response_delay: Duration::from_millis(20),
            ..Impairment::default()
        },
    )
    .await
    .unwrap();
    let ids: Vec<String> = corpus
        .articles
        .iter()
        .map(|a| a.message_id.clone())
        .collect();
    let (seek, test) = ids.split_at(SEEK);
    let limit = Arc::new(Bandwidth::new(Some(10_000_000)));
    let quota = Arc::new(Usage::default());
    let mut s = setup(&server, 10, DEPTH);
    s.endpoint = s
        .endpoint
        .with_bandwidth(Arc::clone(&limit))
        .with_usage(Arc::clone(&quota));
    let downloads = Downloads::new(64);
    let client = Arc::new(Client::new([provider("p", s, &downloads)]));
    client.prewarm(10).await;
    eventually("ten warm sockets", || server.open_connections() == 10).await;

    // Control: the same seek on the idle warm pool, then a full second for the limit's
    // burst to come back.
    let warm = quota.used();
    let control = read_after_seek(&client, seek).await;
    let seek_bytes = quota.used() - warm;
    tokio::time::sleep(Duration::from_secs(1)).await;

    let meter = Arc::new(Usage::within(Arc::clone(&quota)));
    let mut diagnostic = client.diagnose(request("p", DEPTH, &meter)).await.unwrap();
    let opening = diagnostic.open(PLAN).await;
    assert_eq!((opening.reserved, opening.tested), (2, TESTED));
    for (i, id) in test.iter().enumerate() {
        diagnostic.send(i % TESTED, id, None).unwrap();
    }
    // Mid-window: the replies are flowing at the limit.
    let early = next(&mut diagnostic).await;
    assert!(early.result.is_ok() && !early.after_handover);

    let seeked = read_after_seek(&client, seek).await;
    assert!(diagnostic.preempted());
    // The test's replies had used the limit's burst before handover, and that debt
    // stays paid; past it, the seek gets the whole limit, not a share of it.
    let at_limit = Duration::from_nanos(seek_bytes * 100); // 10 MB/s
    assert!(
        seeked <= at_limit + Duration::from_millis(300),
        "8 MB took {seeked:?}: {at_limit:?} at the limit, {control:?} on the idle pool"
    );

    // The owed replies still drain, each exactly once and billed to the test.
    let cleanup = tokio::time::timeout(Duration::from_secs(10), diagnostic.finish())
        .await
        .expect("the owed replies drain");
    assert!(cleanup.preempted);
    assert_eq!(cleanup.completions.len(), TESTED * DEPTH - 1);
    assert!(
        cleanup
            .completions
            .iter()
            .all(|c| c.sent && c.result.is_ok())
    );
    let wire: u64 = early.wire_bytes
        + cleanup
            .completions
            .iter()
            .map(|c| c.wire_bytes)
            .sum::<u64>();
    assert_eq!(meter.used(), opening.setup_bytes + wire);
    assert_eq!(
        quota.used(),
        warm + 2 * seek_bytes + meter.used(),
        "the quota counts both seeks and the test, each once"
    );
    assert_eq!(downloads.available_permits(), 64, "no permit leaked");
}

#[tokio::test]
async fn playback_and_hedges_skip_sockets_still_owing_test_replies() {
    let corpus = Corpus::generate(1025, 12, ARTICLE_SIZE);
    let server = LoopbackServer::start(corpus.articles.clone())
        .await
        .unwrap();
    let downloads = Downloads::new(32);
    let client = Arc::new(Client::new([provider(
        "p",
        setup(&server, 4, 2),
        &downloads,
    )]));
    let meter = Arc::new(Usage::default());
    let mut diagnostic = client.diagnose(request("p", 2, &meter)).await.unwrap();
    let opening = diagnostic.open(PLAN).await;
    assert_eq!((opening.reserved, opening.tested), (1, 3));

    // Each tested socket owes two replies, both held at the provider.
    let ids: Vec<_> = corpus.articles.iter().map(|a| &a.message_id).collect();
    let (mut firsts, mut seconds) = (Vec::new(), Vec::new());
    for worker in 0..3 {
        let (arrived, release) = server.hold_article(ids[worker]);
        seconds.push(server.hold_article(ids[worker + 3]).1);
        diagnostic.send(worker, ids[worker], None).unwrap();
        diagnostic.send(worker, ids[worker + 3], None).unwrap();
        arrived.await.unwrap();
        firsts.push(release);
    }

    // Playback preempts and fills the reserve, its first reply held; the pool's
    // permits keep the next read and a hedge waiting.
    let read = |id: &String| {
        let (client, id) = (Arc::clone(&client), id.clone());
        async move { client.body(&id, Workload::Stream, None).await }
    };
    let mut reads = tokio::task::JoinSet::new();
    let (head_arrived, head_release) = server.hold_article(ids[6]);
    reads.spawn(read(ids[6]));
    head_arrived.await.unwrap();
    assert!(diagnostic.preempted());
    reads.spawn(read(ids[7]));
    reads.spawn(read(ids[8]));
    let hedge = ids[9].clone();
    reads.spawn({
        let client = Arc::clone(&client);
        async move {
            client
                .provider_hedge_with(&hedge, None, None, None, None)
                .await
        }
    });
    // Two test sockets finish one reply each and are the least loaded, but each
    // still owes a held one: the waiting read and hedge pipeline on the reserve.
    for release in firsts.drain(..2) {
        release.send(()).unwrap();
    }
    tokio::time::sleep(Duration::from_millis(400)).await;
    head_release.send(()).unwrap();
    while let Some(read) = tokio::time::timeout(Duration::from_secs(1), reads.join_next())
        .await
        .expect("no read waits behind a held test reply")
    {
        read.unwrap().unwrap();
    }

    for release in firsts.into_iter().chain(seconds) {
        release.send(()).unwrap();
    }
    let cleanup = tokio::time::timeout(Duration::from_secs(5), diagnostic.finish())
        .await
        .unwrap();
    assert_eq!(cleanup.owed_at_handover, 6);
    assert_eq!(cleanup.completions.len(), 6);
    assert!(cleanup.completions.iter().all(|c| c.result.is_ok()));
    assert_eq!(server.open_connections(), 4, "no socket was given up");
    assert_eq!(downloads.available_permits(), 32, "no permit leaked");
}

#[tokio::test]
async fn wire_silence_counts_a_stalled_reply_once_and_not_a_slow_streaming_one() {
    // 192 KB articles at 200 KB/s per connection: each reply takes about 1 s, in
    // 64 KB pieces about 330 ms apart. The first one is held 1.5 s before its status.
    const SIZE: usize = 192 * 1024;
    let corpus = Corpus::generate(1025, 3, SIZE);
    let server = LoopbackServer::start_impaired(
        corpus.articles.clone(),
        Impairment {
            bandwidth: Some(200_000),
            ..Impairment::default()
        },
    )
    .await
    .unwrap();
    let ids: Vec<_> = corpus
        .articles
        .iter()
        .map(|a| a.message_id.clone())
        .collect();
    server.stall_article(&ids[0], 1, Duration::from_millis(1500));
    let downloads = Downloads::new(32);
    let client = Client::new([provider("p", setup(&server, 3, 1), &downloads)]);
    let meter = Arc::new(Usage::default());
    let mut diagnostic = client.diagnose(request("p", 1, &meter)).await.unwrap();
    let opening = diagnostic.open(PLAN).await;
    assert_eq!(opening.tested, 2);
    diagnostic.watch(Duration::from_secs(1));
    let size = Some(u32::try_from(SIZE).unwrap());
    let sent = Instant::now();
    diagnostic.send(0, &ids[0], size).unwrap();
    diagnostic.send(1, &ids[1], size).unwrap();

    tokio::time::sleep(Duration::from_millis(1200)).await;
    let silence = diagnostic.silence();
    assert_eq!(silence[0].stalls, 1, "a silence still going on counts");
    assert!(
        silence[0].longest >= Duration::from_millis(1100),
        "{silence:?}"
    );

    let mut completions = Vec::new();
    while completions.len() < 3 {
        let completion = next(&mut diagnostic).await;
        if completion.sequence == 2 {
            diagnostic.send(1, &ids[2], size).unwrap();
        }
        completions.push(completion);
    }
    let silence = diagnostic.silence();
    assert_eq!(
        silence[0].stalls, 1,
        "counted once after it ended: {silence:?}"
    );
    assert!(
        silence[0].longest >= Duration::from_millis(1400)
            && silence[0].longest < Duration::from_millis(2500),
        "{silence:?}"
    );
    assert_eq!(
        silence[1].stalls, 0,
        "two replies of about 1 s each still sent bytes every 330 ms: {silence:?}"
    );
    assert!(
        silence[1].longest < Duration::from_millis(800),
        "{silence:?}"
    );

    let stalled = completions.iter().find(|c| c.sequence == 1).unwrap();
    assert!(stalled.status_wait.unwrap() >= Duration::from_millis(1400));
    for slow in completions.iter().filter(|c| c.worker == 1) {
        let body = slow.body_time.unwrap();
        assert!(
            body >= Duration::from_millis(400) && body < Duration::from_millis(1500),
            "socket wait between the pieces: {body:?}"
        );
        assert!(slow.status_wait.unwrap() < Duration::from_millis(500));
    }
    assert!(sent.elapsed() >= Duration::from_millis(2000));
    assert!(diagnostic.finish().await.is_clean());
}

#[tokio::test]
async fn wire_silence_leaves_out_the_download_limit() {
    // The provider sends at once; a 64 KB/s limit then holds each 128 KB read buffer
    // for up to 2 s. The socket is quiet only because nobody reads it.
    const SIZE: usize = 128 * 1024;
    let corpus = Corpus::generate(1025, 1, SIZE);
    let server = LoopbackServer::start(corpus.articles.clone())
        .await
        .unwrap();
    let mut s = setup(&server, 2, 1);
    s.endpoint = s
        .endpoint
        .with_bandwidth(Arc::new(Bandwidth::new(Some(64_000))));
    let downloads = Downloads::new(32);
    let client = Client::new([provider("p", s, &downloads)]);
    let meter = Arc::new(Usage::default());
    let mut diagnostic = client.diagnose(request("p", 1, &meter)).await.unwrap();
    let opening = diagnostic.open(PLAN).await;
    assert_eq!(opening.tested, 1);
    diagnostic.watch(Duration::from_secs(1));
    let started = Instant::now();
    diagnostic
        .send(0, &corpus.articles[0].message_id, u32::try_from(SIZE).ok())
        .unwrap();
    let completion = next(&mut diagnostic).await;
    assert!(completion.result.is_ok());
    assert!(
        started.elapsed() >= Duration::from_millis(1500),
        "the limit paced the reply"
    );
    let silence = diagnostic.silence();
    assert_eq!(silence[0].stalls, 0, "{silence:?}");
    assert!(
        silence[0].longest < Duration::from_millis(500),
        "{silence:?}"
    );
    assert!(
        completion.body_time.unwrap() < Duration::from_millis(500),
        "pacing is not body time: {:?}",
        completion.body_time
    );
    assert!(diagnostic.finish().await.is_clean());
}

#[tokio::test]
async fn sustained_capped_playback_bounds_cleanup_and_releases_permits_and_gate() {
    // Same shape as the sustained capped playback repro: 10 sockets at depth 4 under a
    // 10 MB/s cap, 2 reserved + 8 tested (32 replies of ~730 kB owed at handover), and
    // 11 continuous playback readers that outlast the handover drain deadline.
    const SIZE: usize = 700 * 1024;
    const SEEK: usize = 11;
    const TESTED: usize = 8;
    const DEPTH: usize = 4;
    let corpus = Corpus::generate(1025, SEEK + TESTED * DEPTH, SIZE);
    let server = LoopbackServer::start_impaired(
        corpus.articles.clone(),
        Impairment {
            response_delay: Duration::from_millis(20),
            ..Impairment::default()
        },
    )
    .await
    .unwrap();
    let ids: Vec<String> = corpus
        .articles
        .iter()
        .map(|a| a.message_id.clone())
        .collect();
    let (seek, test) = ids.split_at(SEEK);
    let limit = Arc::new(Bandwidth::new(Some(10_000_000)));
    let quota = Arc::new(Usage::default());
    let mut s = setup(&server, 10, DEPTH);
    s.endpoint = s
        .endpoint
        .with_bandwidth(Arc::clone(&limit))
        .with_usage(Arc::clone(&quota));
    let downloads = Downloads::new(64);
    let client = Arc::new(Client::new([provider("p", s, &downloads)]));
    client.prewarm(10).await;
    eventually("ten warm sockets", || server.open_connections() == 10).await;
    let warm = quota.used();

    let meter = Arc::new(Usage::within(Arc::clone(&quota)));
    let mut diagnostic = client.diagnose(request("p", DEPTH, &meter)).await.unwrap();
    let opening = diagnostic.open(PLAN).await;
    assert_eq!((opening.reserved, opening.tested), (2, TESTED));
    for (i, id) in test.iter().enumerate() {
        diagnostic.send(i % TESTED, id, None).unwrap();
    }
    let early = next(&mut diagnostic).await;
    assert!(early.result.is_ok() && !early.after_handover);

    // Start continuous playback that runs past HANDOVER_DRAIN (5 s).
    let start = Instant::now();
    let until = diagnostic.token().clone();
    let playback_bytes = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let mut playback = tokio::task::JoinSet::new();
    for id in seek {
        let (client, id, counter) = (Arc::clone(&client), id.clone(), Arc::clone(&playback_bytes));
        playback.spawn(async move {
            loop {
                let body = client.body(&id, Workload::Stream, None).await.unwrap();
                assert_eq!(body.data.len(), SIZE);
                counter.fetch_add(body.data.len() as u64, std::sync::atomic::Ordering::Relaxed);
            }
        });
    }
    tokio::time::timeout(Duration::from_secs(1), until.cancelled())
        .await
        .expect("playback preempts immediately");
    assert!(diagnostic.preempted());

    // Cleanup completes shortly after HANDOVER_DRAIN while playback keeps saturating
    // the 10 MB/s cap, instead of starving to the 90 s application deadline.
    let cleanup = tokio::time::timeout(Duration::from_secs(9), diagnostic.finish())
        .await
        .expect("cleanup bounded under sustained capped playback");
    let cleanup_time = start.elapsed();
    assert!(cleanup.preempted && cleanup.handed_over);
    assert_eq!(
        cleanup.completions.len(),
        TESTED * DEPTH - 1,
        "every owed request completed exactly once"
    );
    assert!(
        cleanup_time < Duration::from_secs(8),
        "cleanup took {cleanup_time:?}"
    );
    // Manual checks and background work are admitted immediately while playback still runs.
    let check = client
        .admit_check()
        .expect("background gate opens once bounded cleanup finishes");
    drop(check);
    // Playback kept moving near the cap with zero failures (>= 6 MB/s).
    let delivered = playback_bytes.load(std::sync::atomic::Ordering::Relaxed);
    let elapsed_ms = cleanup_time.as_millis().max(1);
    let bytes_per_s = u128::from(delivered) * 1_000 / elapsed_ms;
    assert!(
        bytes_per_s >= 6_000_000,
        "playback stayed productive near the 10 MB/s cap: {bytes_per_s} B/s over {cleanup_time:?}"
    );
    assert!(
        client.stats()[0].paused.is_none(),
        "no pause or breaker trip during bounded handover close"
    );

    stop_all(playback).await;
    eventually("all global permits return", || {
        downloads.available_permits() == 64
    })
    .await;
    assert!(quota.used() >= warm + meter.used());
}

#[tokio::test]
async fn detached_target_closes_immediately_on_sustained_capped_playback() {
    const SIZE: usize = 700 * 1024;
    const SEEK: usize = 6;
    const DETACHED: usize = 6;
    const DEPTH: usize = 4;
    let corpus = Corpus::generate(1025, SEEK + DETACHED * DEPTH, SIZE);
    let enabled = LoopbackServer::start_impaired(
        corpus.articles.clone(),
        Impairment {
            response_delay: Duration::from_millis(20),
            ..Impairment::default()
        },
    )
    .await
    .unwrap();
    let disabled = LoopbackServer::start_impaired(
        corpus.articles.clone(),
        Impairment {
            response_delay: Duration::from_millis(20),
            ..Impairment::default()
        },
    )
    .await
    .unwrap();
    let ids: Vec<String> = corpus
        .articles
        .iter()
        .map(|a| a.message_id.clone())
        .collect();
    let (seek, test) = ids.split_at(SEEK);
    let limit = Arc::new(Bandwidth::new(Some(10_000_000)));
    let enabled_quota = Arc::new(Usage::default());
    let detached_quota = Arc::new(Usage::default());
    let mut enabled_setup = setup(&enabled, 4, 2);
    enabled_setup.endpoint = enabled_setup
        .endpoint
        .with_bandwidth(Arc::clone(&limit))
        .with_usage(Arc::clone(&enabled_quota));
    let mut detached_endpoint = setup(&disabled, DETACHED, DEPTH).endpoint;
    detached_endpoint = detached_endpoint
        .with_bandwidth(Arc::clone(&limit))
        .with_usage(Arc::clone(&detached_quota));
    let downloads = Downloads::new(64);
    let client = Arc::new(Client::new([provider("p", enabled_setup, &downloads)]));
    client.prewarm(4).await;
    eventually("four warm sockets", || enabled.open_connections() == 4).await;

    let meter = Arc::new(Usage::within(Arc::clone(&detached_quota)));
    let mut diagnostic = client
        .diagnose(DiagnosticRequest {
            target: DiagnosticTarget::Detached {
                key: "off".to_owned(),
                endpoint: detached_endpoint,
                max_connections: DETACHED,
                weight_large: false,
            },
            ..request("off", DEPTH, &meter)
        })
        .await
        .unwrap();
    let opening = diagnostic.open(PLAN).await;
    assert_eq!((opening.reserved, opening.tested), (0, DETACHED));
    for (i, id) in test.iter().enumerate() {
        diagnostic.send(i % DETACHED, id, None).unwrap();
    }
    let early = next(&mut diagnostic).await;
    assert!(early.result.is_ok() && !early.after_handover);

    // Continuous playback on the enabled provider preempts the detached test.
    let start = Instant::now();
    let until = diagnostic.token().clone();
    let mut playback = tokio::task::JoinSet::new();
    for id in seek {
        let (client, id) = (Arc::clone(&client), id.clone());
        playback.spawn(async move {
            loop {
                let body = client.body(&id, Workload::Stream, None).await.unwrap();
                assert_eq!(body.data.len(), SIZE);
            }
        });
    }
    tokio::time::timeout(Duration::from_secs(1), until.cancelled())
        .await
        .expect("playback preempts detached test");
    assert!(diagnostic.preempted());

    // Detached sockets cut immediately without draining through the shared limiter.
    let cleanup = tokio::time::timeout(Duration::from_secs(2), diagnostic.finish())
        .await
        .expect("detached cleanup finishes immediately");
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "detached cleanup took {:?}",
        start.elapsed()
    );
    assert!(cleanup.preempted && cleanup.handed_over);
    assert_eq!(cleanup.completions.len(), DETACHED * DEPTH - 1);
    assert!(
        client.admit_check().is_some(),
        "gate opens immediately while playback continues"
    );
    eventually("all detached sockets closed", || {
        disabled.open_connections() == 0
    })
    .await;
    assert_eq!(
        detached_quota.used(),
        meter.used(),
        "detached quota matches the diagnostic meter"
    );

    stop_all(playback).await;
    eventually("all global permits return", || {
        downloads.available_permits() == 64
    })
    .await;
}

#[tokio::test]
async fn closing_target_sockets_arms_recovery_on_enabled_siblings() {
    let corpus = Corpus::generate(1025, 6, ARTICLE_SIZE);
    let primary = LoopbackServer::start(corpus.articles.clone())
        .await
        .unwrap();
    let fallback = LoopbackServer::start(corpus.articles.clone())
        .await
        .unwrap();
    primary.limit_slots(1, Refusal::Login(LOGIN_LIMIT.to_owned()));
    let downloads = Downloads::new(32);
    let client = Arc::new(Client::new([
        provider("p", login_setup(&primary, 1, 2), &downloads),
        Provider {
            priority: 1,
            ..provider("f", setup(&fallback, 2, 2), &downloads)
        },
    ]));
    let stats = |key: &str| client.stats().into_iter().find(|s| s.key == key).unwrap();

    // 1. Normal detached finish: disabled target closes its 1 slot with verified QUIT,
    //    and the server keeps counting it briefly. Enabled sibling "p" must enter paced
    //    recovery instead of LIMIT_PAUSE.
    let meter = Arc::new(Usage::default());
    let mut diagnostic = client
        .diagnose(DiagnosticRequest {
            target: DiagnosticTarget::Detached {
                key: "off".to_owned(),
                endpoint: login_setup(&primary, 1, 2).endpoint,
                max_connections: 1,
                weight_large: false,
            },
            siblings: vec![Sibling {
                key: "p".to_owned(),
                reserve: Reserve::Primary,
            }],
            ..request("off", 2, &meter)
        })
        .await
        .unwrap();
    let opening = diagnostic.open(PLAN).await;
    assert_eq!((opening.reserved, opening.tested, opening.depth), (0, 1, 2));
    diagnostic
        .send(0, &corpus.articles[0].message_id, None)
        .unwrap();
    assert!(next(&mut diagnostic).await.result.is_ok());

    primary.delay_slot_release(Duration::from_secs(60));
    let cleanup = diagnostic.finish().await;
    assert_eq!((cleanup.closed, cleanup.verified), (1, 1), "{cleanup:?}");
    eventually("the socket closed", || primary.open_connections() == 0).await;
    assert_eq!(primary.held_slots(), 1);

    let logins = primary.logins();
    client
        .body(&corpus.articles[1].message_id, Workload::Stream, None)
        .await
        .unwrap();
    assert_eq!(primary.logins(), logins + 1);
    assert_eq!(fallback.body_commands(), 1);
    assert!(
        stats("p").paused.is_none(),
        "sibling enters recovery grace, not a 5 s limit pause"
    );

    primary.release_slots();
    eventually("slot released", || primary.held_slots() == 0).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    client
        .body(&corpus.articles[2].message_id, Workload::Stream, None)
        .await
        .unwrap();
    assert_eq!(
        fallback.body_commands(),
        1,
        "sibling recovered on primary without falling back"
    );

    // 2. Preempted detached target: playback starts on sibling "p" while "off" holds the
    //    account's 1 slot mid-body with delayed slot release. "off" cuts immediately and
    //    sibling "p" gets recovery grace synchronously before lifting dial_hold.
    // Close "p"'s socket first by retiring via a fresh client on the same servers.
    let client2 = Arc::new(Client::new([
        provider("p", login_setup(&primary, 1, 2), &downloads),
        Provider {
            priority: 1,
            ..provider("f", setup(&fallback, 2, 2), &downloads)
        },
    ]));
    drop(client);
    eventually("old client closed", || primary.open_connections() == 0).await;
    primary.release_slots();
    eventually("no held slots", || primary.held_slots() == 0).await;

    let meter2 = Arc::new(Usage::default());
    let mut diag2 = client2
        .diagnose(DiagnosticRequest {
            target: DiagnosticTarget::Detached {
                key: "off".to_owned(),
                endpoint: login_setup(&primary, 1, 2).endpoint,
                max_connections: 1,
                weight_large: false,
            },
            siblings: vec![Sibling {
                key: "p".to_owned(),
                reserve: Reserve::Primary,
            }],
            ..request("off", 2, &meter2)
        })
        .await
        .unwrap();
    assert_eq!(diag2.open(PLAN).await.tested, 1);
    let (arrived, release) = primary.hold_article(&corpus.articles[3].message_id);
    diag2.send(0, &corpus.articles[3].message_id, None).unwrap();
    arrived.await.unwrap();
    primary.delay_slot_release(Duration::from_secs(60));

    let fb_before = fallback.body_commands();
    client2
        .body(&corpus.articles[4].message_id, Workload::Stream, None)
        .await
        .unwrap();
    assert!(diag2.preempted());
    assert_eq!(fallback.body_commands(), fb_before + 1);
    assert!(
        client2
            .stats()
            .into_iter()
            .find(|s| s.key == "p")
            .unwrap()
            .paused
            .is_none(),
        "sibling entered recovery grace on preempted detached close"
    );
    let cleanup2 = tokio::time::timeout(Duration::from_secs(2), diag2.finish())
        .await
        .expect("preempted detached finish completes immediately");
    assert!(cleanup2.preempted);
    drop(release);
    eventually("detached socket closed on server", || {
        primary.open_connections() == 0
    })
    .await;
    primary.release_slots();
    eventually("slot released after preempted close", || {
        primary.held_slots() == 0
    })
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    client2
        .body(&corpus.articles[5].message_id, Workload::Stream, None)
        .await
        .unwrap();
    assert_eq!(
        fallback.body_commands(),
        fb_before + 1,
        "sibling recovered on primary after preempted detached close"
    );

    // 3. Normal enabled target finish: closing an enabled target's sockets also arms
    //    recovery grace on an enabled sibling sharing the account.
    let client3 = Arc::new(Client::new([
        provider("s", login_setup(&primary, 1, 2), &downloads),
        Provider {
            priority: 1,
            ..provider("t", login_setup(&primary, 1, 2), &downloads)
        },
        Provider {
            priority: 2,
            ..provider("f", setup(&fallback, 2, 2), &downloads)
        },
    ]));
    drop(client2);
    eventually("client2 closed", || primary.open_connections() == 0).await;
    primary.release_slots();
    eventually("no held slots before enabled sibling check", || {
        primary.held_slots() == 0
    })
    .await;

    let meter3 = Arc::new(Usage::default());
    let mut diag3 = client3
        .diagnose(DiagnosticRequest {
            target: DiagnosticTarget::Enabled {
                key: "t".to_owned(),
                reserve: Reserve::Fallback,
            },
            siblings: vec![Sibling {
                key: "s".to_owned(),
                reserve: Reserve::Primary,
            }],
            ..request("t", 2, &meter3)
        })
        .await
        .unwrap();
    assert_eq!(diag3.open(PLAN).await.tested, 1);
    diag3.send(0, &corpus.articles[0].message_id, None).unwrap();
    assert!(next(&mut diag3).await.result.is_ok());
    primary.delay_slot_release(Duration::from_secs(60));
    let cleanup3 = diag3.finish().await;
    assert_eq!((cleanup3.closed, cleanup3.verified), (1, 1), "{cleanup3:?}");
    eventually("enabled target socket closed", || {
        primary.open_connections() == 0
    })
    .await;

    let fb_before = fallback.body_commands();
    client3
        .body(&corpus.articles[1].message_id, Workload::Stream, None)
        .await
        .unwrap();
    assert_eq!(fallback.body_commands(), fb_before + 1);
    assert!(
        client3
            .stats()
            .into_iter()
            .find(|s| s.key == "s")
            .unwrap()
            .paused
            .is_none(),
        "enabled sibling entered recovery grace after enabled target closed its socket"
    );
    primary.release_slots();
    eventually("slot released after enabled close", || {
        primary.held_slots() == 0
    })
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    client3
        .body(&corpus.articles[2].message_id, Workload::Stream, None)
        .await
        .unwrap();
    assert_eq!(
        fallback.body_commands(),
        fb_before + 1,
        "enabled sibling recovered on primary after enabled target closed"
    );
}

#[tokio::test]
async fn playback_spreads_to_lightly_loaded_draining_workers_once_reserved_sockets_fill() {
    let corpus = Corpus::generate(1025, 16, ARTICLE_SIZE);
    let server = LoopbackServer::start(corpus.articles.clone())
        .await
        .unwrap();
    let downloads = Downloads::new(32);
    let client = Arc::new(Client::new([provider(
        "p",
        setup(&server, 4, 4),
        &downloads,
    )]));
    let meter = Arc::new(Usage::default());
    let mut diagnostic = client.diagnose(request("p", 4, &meter)).await.unwrap();
    let opening = diagnostic.open(PLAN).await;
    assert_eq!((opening.reserved, opening.tested), (1, 3));

    // Each tested worker owes exactly 1 held diagnostic reply (`load == 1`, indebted).
    let ids: Vec<_> = corpus.articles.iter().map(|a| &a.message_id).collect();
    let mut diag_releases = Vec::new();
    for (worker, id) in ids.iter().take(3).enumerate() {
        let (arrived, release) = server.hold_article(id);
        diagnostic.send(worker, id, None).unwrap();
        arrived.await.unwrap();
        diag_releases.push(release);
    }

    // Hold the first playback read on the reserved socket, then send 2 more ordinary reads
    // (total 3 on reserve: load 0->1->2->3; at load 2 vs indebted load 1, reserve still wins
    // on tie-break).
    let read = |id: &String| {
        let (client, id) = (Arc::clone(&client), id.clone());
        async move { client.body(&id, Workload::Stream, None).await }
    };
    let (head_arrived, head_release) = server.hold_article(ids[3]);
    let mut reads = tokio::task::JoinSet::new();
    reads.spawn(read(ids[3]));
    head_arrived.await.unwrap();
    assert!(diagnostic.preempted());
    reads.spawn(read(ids[4]));
    reads.spawn(read(ids[5]));
    eventually("reserve holds first three ordinary reads", || {
        client.stats()[0]
            .connections
            .iter()
            .any(|c| c.requests == 3)
    })
    .await;

    // A 4th ordinary read sees reserve at load 3 vs draining sockets at load 1 (effective 2),
    // so it spreads to a draining worker instead of piling a 4th request onto the reserve.
    reads.spawn(read(ids[6]));
    eventually(
        "fourth ordinary read spreads onto a draining worker",
        || {
            let loads: Vec<usize> = client.stats()[0]
                .connections
                .iter()
                .map(|c| c.requests)
                .collect();
            loads.contains(&3) && loads.contains(&2)
        },
    )
    .await;

    // Meanwhile a fresh hedge still skips indebted workers and picks the reserved socket.
    let hedge = ids[7].clone();
    reads.spawn({
        let client = Arc::clone(&client);
        async move {
            client
                .provider_hedge_with(&hedge, None, None, None, None)
                .await
        }
    });
    eventually(
        "fresh hedge skips indebted workers and pipelines on reserve",
        || {
            client.stats()[0]
                .connections
                .iter()
                .any(|c| c.requests == 4)
        },
    )
    .await;

    head_release.send(()).unwrap();
    for release in diag_releases {
        release.send(()).unwrap();
    }
    while let Some(result) = tokio::time::timeout(Duration::from_secs(2), reads.join_next())
        .await
        .expect("all playback reads complete")
    {
        result.unwrap().unwrap();
    }
    let cleanup = diagnostic.finish().await;
    assert!(cleanup.preempted);
    assert_eq!(downloads.available_permits(), 32);
}

#[tokio::test]
async fn rebalance_keeps_prewarmed_sockets_as_the_playback_reserve() {
    let corpus = Corpus::generate(1025, 4, ARTICLE_SIZE);
    let server = LoopbackServer::start(corpus.articles.clone())
        .await
        .unwrap();
    let downloads = Downloads::new(64);
    let client = Arc::new(Client::new([provider(
        "p",
        setup(&server, 8, 2),
        &downloads,
    )]));
    client.prewarm(2).await;
    eventually("two prewarmed sockets", || server.open_connections() == 2).await;
    let warm_ids: Vec<u32> = client.stats()[0].connections.iter().map(|c| c.id).collect();
    assert_eq!(warm_ids.len(), 2);

    let meter = Arc::new(Usage::default());
    let mut diagnostic = client.diagnose(request("p", 2, &meter)).await.unwrap();
    let opening = diagnostic.open(PLAN).await;
    assert_eq!(
        (opening.reused, opening.reserved, opening.tested),
        (2, 2, 6)
    );
    let cohort_ids = diagnostic.connections();
    let reserve_ids: Vec<u32> = client.stats()[0].connections.iter().map(|c| c.id).collect();
    assert_eq!(reserve_ids.len(), 2);
    for id in &warm_ids {
        assert!(
            reserve_ids.contains(id),
            "prewarmed socket {id} should stay in playback reserve {reserve_ids:?}, not cohort {cohort_ids:?}"
        );
        assert!(!cohort_ids.contains(id));
    }
    assert!(diagnostic.finish().await.is_clean());
}

#[tokio::test]
async fn diagnostic_progress_reports_metered_bytes_before_reply_completes() {
    let corpus = Corpus::generate(1025, 2, ARTICLE_SIZE);
    let server = LoopbackServer::start(corpus.articles.clone())
        .await
        .unwrap();
    let (held, release) = server.hold_trailer(&corpus.articles[0].message_id);
    let downloads = Downloads::new(16);
    let client = Client::new([provider("p", setup(&server, 2, 2), &downloads)]);
    let meter = Arc::new(Usage::default());
    let mut diagnostic = client.diagnose(request("p", 2, &meter)).await.unwrap();
    let opening = diagnostic.open(PLAN).await;
    assert_eq!(opening.tested, 1);

    let size = Some(u32::try_from(ARTICLE_SIZE).unwrap());
    let first = diagnostic
        .send(0, &corpus.articles[0].message_id, size)
        .unwrap();
    let second = diagnostic
        .send(0, &corpus.articles[1].message_id, size)
        .unwrap();
    held.await.unwrap();

    eventually("in-flight progress reports consumed bytes", || {
        let mut any = false;
        diagnostic.progress(|_, bytes| any |= bytes > 0);
        any
    })
    .await;
    let mut seen = Vec::new();
    diagnostic.progress(|seq, bytes| seen.push((seq, bytes)));
    assert_eq!(seen.len(), 1, "only the active reply has consumed bytes");
    assert_eq!(seen[0].0, first);
    assert!(seen[0].1 > 0);
    assert!(
        seen[0].1 <= meter.used().saturating_sub(opening.setup_bytes),
        "reported bytes must already be metered"
    );
    assert!(diagnostic.try_next().is_none(), "reply is still in flight");

    release.send(()).unwrap();
    let done_first = next(&mut diagnostic).await;
    let done_second = next(&mut diagnostic).await;
    assert_eq!((done_first.sequence, done_second.sequence), (first, second));
    seen.clear();
    diagnostic.progress(|seq, bytes| seen.push((seq, bytes)));
    assert!(seen.is_empty(), "completed replies leave no progress entry");
    assert!(diagnostic.finish().await.is_clean());
}
