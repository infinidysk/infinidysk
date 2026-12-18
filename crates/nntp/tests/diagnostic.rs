#![allow(clippy::unwrap_used)] // Test helpers outside `#[test]` fns; panics are the assertions.
#![allow(clippy::significant_drop_tightening)] // Each lease lives to its test's end on purpose.

//! Provider diagnostics on production connections, against the loopback server.

use std::sync::Arc;
use std::time::{Duration, Instant};

use infinidysk_nntp::{
    Bandwidth, Busy, Client, Completion, DiagnosticRequest, DiagnosticTarget, DialProblem,
    Downloads, Endpoint, LimitEvidence, OpenPlan, Pool, PoolConfig, Provider, Refused, Reserve,
    Sibling, TlsMode, Usage, Workload,
};
use infinidysk_testkit::{Corpus, LoopbackServer, post};
use tokio_util::sync::CancellationToken;

const ARTICLE_SIZE: usize = 64 * 1024;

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
    assert_eq!(meter.used(), wire, "the meter counts exactly the replies");
    assert!(quota.used() >= wire, "and the quota counts them too");
    let counts = server.body_counts();
    assert!(ids[..3].iter().all(|id| counts.get(id) == Some(&1)));

    let cleanup = diagnostic.finish().await;
    assert!(cleanup.is_clean(), "{cleanup:?}");
    assert_eq!(cleanup.returned, 2, "what production had goes back");
    assert_eq!((cleanup.closed, cleanup.verified), (1, 1));
    eventually("the extra socket said QUIT", || server.quit_commands() == 1).await;
    assert_eq!(downloads.available_permits(), 5, "no permit leaked");

    // Production works as before, on the sockets it had.
    client.body(&ids[5], Workload::Stream, None).await.unwrap();
    assert_eq!(server.open_connections(), 3);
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
        completion.wire_bytes,
        "drained bytes stay the test's"
    );
    let cleanup = diagnostic.finish().await;
    assert!(cleanup.preempted);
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
    let disabled = LoopbackServer::start(corpus.articles.clone())
        .await
        .unwrap();
    let downloads = Downloads::new(32);
    let client = Client::new([provider("p", setup(&enabled, 2, 2), &downloads)]);
    let meter = Arc::new(Usage::default());
    let detached = || DiagnosticRequest {
        target: DiagnosticTarget::Detached {
            key: "off".to_owned(),
            endpoint: setup(&disabled, 2, 2).endpoint,
            max_connections: 2,
        },
        ..request("p", 2, &meter)
    };
    let mut diagnostic = client.diagnose(detached()).await.unwrap();
    let opening = diagnostic.open(PLAN).await;
    assert_eq!((opening.reserved, opening.tested, opening.depth), (0, 2, 2));
    assert_eq!(client.stats().len(), 1, "never published to the client");
    for (worker, article) in corpus.articles.iter().take(2).enumerate() {
        diagnostic.send(worker, &article.message_id, None).unwrap();
    }
    for _ in 0..2 {
        assert!(next(&mut diagnostic).await.result.is_ok());
    }
    let cleanup = diagnostic.finish().await;
    assert_eq!(
        (cleanup.returned, cleanup.closed, cleanup.verified),
        (0, 2, 2)
    );
    eventually("both sockets closed", || disabled.open_connections() == 0).await;
    assert_eq!(disabled.quit_commands(), 2);
    assert_eq!(enabled.open_connections(), 0);

    // Dropping the lease must not hide a detached socket with an outstanding reply.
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
    let retry = DiagnosticRequest {
        wait: Duration::from_millis(50),
        ..detached()
    };
    assert!(matches!(
        client.diagnose(retry).await,
        Err(Busy::Deadline(_))
    ));
    release.send(()).unwrap();
    eventually("cancelled sockets closed", || {
        disabled.open_connections() == 0
    })
    .await;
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

    // A manual check holds the gate open; the old lease waited for it without a bound.
    let check = client.admit_check().unwrap();
    let started = Instant::now();
    assert!(
        client
            .exclusive("p", Duration::from_millis(100))
            .await
            .is_none()
    );
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "the deadline covers the gate"
    );

    let lease = tokio::spawn({
        let client = Arc::clone(&client);
        async move {
            client
                .exclusive("p", Duration::from_secs(5))
                .await
                .is_some()
        }
    });
    eventually("the lease registers", || client.lease_registered()).await;
    client
        .body(&corpus.articles[0].message_id, Workload::Stream, None)
        .await
        .unwrap();
    drop(check);
    assert!(
        !lease.await.unwrap(),
        "playback registered during the wait wins"
    );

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
