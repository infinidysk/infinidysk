#![allow(clippy::unwrap_used)] // Test helpers outside `#[test]` fns; panics are the assertions.

//! Replies whose caller left, and the progress a reader's wait sees while a body arrives.

use std::sync::Arc;
use std::time::{Duration, Instant};

use infinidysk_core::trace::Probe;
use infinidysk_core::wait::{Stage, Wait};
use infinidysk_nntp::{
    Bandwidth, Client, Downloads, Endpoint, Pool, PoolConfig, Provider, TlsMode, Workload,
};
use infinidysk_testkit::{Corpus, Impairment, LoopbackServer};

/// Far above the drain limit, so a test that frees a connection sooner proves the limit.
const TIMEOUT: Duration = Duration::from_secs(10);
const PERMITS: usize = 4;

fn client(server: &LoopbackServer, bandwidth: Option<Arc<Bandwidth>>) -> Client {
    let mut endpoint = Endpoint::new(
        "127.0.0.1",
        server.addr().port(),
        TlsMode::Plain,
        None,
        TIMEOUT,
    )
    .unwrap();
    if let Some(bandwidth) = bandwidth {
        endpoint = endpoint.with_bandwidth(bandwidth);
    }
    let config = PoolConfig {
        max_connections: 1,
        pipeline_depth: 4,
        idle_timeout: Duration::from_secs(30),
        min_connections: 0,
    };
    let pool = Pool::new(endpoint, config, Downloads::new(PERMITS)).unwrap();
    Client::new([Provider {
        pool,
        key: "p0".into(),
        name: String::new(),
        priority: 0,
        backbone: None,
    }])
}

/// The provider's one open connection.
fn connection(client: &Client) -> u32 {
    let connections = &client.stats()[0].connections;
    assert_eq!(connections.len(), 1);
    connections[0].id
}

/// How long until the provider has no request and every permit is back.
async fn time_to_idle(client: &Client, within: Duration) -> Duration {
    let started = Instant::now();
    while client.stats()[0].busy != 0 || client.free_permits() != client.total_permits() {
        assert!(started.elapsed() < within, "still busy after {within:?}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    started.elapsed()
}

#[tokio::test]
async fn a_silent_reply_whose_caller_left_frees_its_connection_soon() {
    let corpus = Corpus::generate(1025, 2, 64 * 1024);
    for midway in [false, true] {
        let server = LoopbackServer::start(corpus.articles.clone())
            .await
            .unwrap();
        let id = &corpus.articles[0].message_id;
        // The release is kept, so the provider stays silent with the socket open.
        let (arrived, _release) = if midway {
            server.drop_midway(id)
        } else {
            server.hold_article(id)
        };
        let client = Arc::new(client(&server, None));
        let fetch = tokio::spawn({
            let (client, id) = (Arc::clone(&client), id.clone());
            async move { client.body(&id, Workload::Stream, None).await }
        });
        arrived.await.unwrap();
        let silent = connection(&client);
        fetch.abort();

        let idle = time_to_idle(&client, TIMEOUT / 2).await;
        assert!(idle >= Duration::from_secs(1), "midway={midway}: {idle:?}");

        // The silent connection is gone; the next request gets a new one.
        let body = client
            .body(&corpus.articles[1].message_id, Workload::Stream, None)
            .await
            .unwrap();
        assert_eq!(body.data.len(), 64 * 1024);
        assert_ne!(connection(&client), silent, "midway={midway}");
    }
}

#[tokio::test]
async fn a_body_that_keeps_arriving_is_drained_on_the_same_connection() {
    const SIZE: usize = 1_000_000;
    let corpus = Corpus::generate(1025, 2, SIZE);
    let server = LoopbackServer::start_impaired(
        corpus.articles.clone(),
        Impairment {
            // About 3.3 s per body: slower than the drain limit, but never silent for it.
            bandwidth: Some(300_000),
            ..Impairment::default()
        },
    )
    .await
    .unwrap();
    let client = Arc::new(client(&server, None));
    let fetch = tokio::spawn({
        let (client, id) = (Arc::clone(&client), corpus.articles[0].message_id.clone());
        async move { client.body(&id, Workload::Stream, None).await }
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    let draining = connection(&client);
    fetch.abort();

    let idle = time_to_idle(&client, TIMEOUT / 2).await;
    assert!(
        idle >= Duration::from_secs(2),
        "drained to its end: {idle:?}"
    );
    let body = client
        .body(&corpus.articles[1].message_id, Workload::Stream, None)
        .await
        .unwrap();
    assert_eq!(body.data.len(), SIZE);
    assert_eq!(
        connection(&client),
        draining,
        "the drained connection was kept"
    );
}

#[tokio::test]
async fn a_body_held_by_the_download_limit_never_looks_quiet() {
    const SIZE: usize = 500_000;
    let corpus = Corpus::generate(1025, 1, SIZE);
    let server = LoopbackServer::start(corpus.articles.clone())
        .await
        .unwrap();
    // About 4 s for the body, about 1 s per buffer fill waiting on the local limit.
    let client = Arc::new(client(
        &server,
        Some(Arc::new(Bandwidth::new(Some(125_000)))),
    ));
    let wait = Arc::new(Wait::default());
    let probe = Probe {
        trace: None,
        wait: Some(Arc::clone(&wait)),
        watch: None,
        segment: 0,
        hedge: false,
        size: 0,
        held: None,
    };
    let fetch = tokio::spawn({
        let (client, id) = (Arc::clone(&client), corpus.articles[0].message_id.clone());
        async move { client.body(&id, Workload::Stream, Some(&probe)).await }
    });

    let (mut transfer, mut quietest) = (Duration::ZERO, Duration::ZERO);
    let mut last = Instant::now();
    while !fetch.is_finished() {
        tokio::time::sleep(Duration::from_millis(20)).await;
        let view = wait.view();
        if view.stage == Stage::Transfer {
            transfer += last.elapsed();
            quietest = quietest.max(view.quiet);
        }
        last = Instant::now();
    }
    assert_eq!(fetch.await.unwrap().unwrap().data.len(), SIZE);
    assert!(transfer >= Duration::from_secs(2), "paced: {transfer:?}");
    assert!(quietest < Duration::from_millis(500), "{quietest:?}");
}

#[tokio::test]
async fn repeated_silent_drains_trip_the_circuit_breaker() {
    let corpus = Corpus::generate(1025, 4, 64 * 1024);
    let silent = LoopbackServer::start(corpus.articles.clone())
        .await
        .unwrap();
    let healthy = LoopbackServer::start(corpus.articles.clone())
        .await
        .unwrap();
    let downloads = Downloads::new(PERMITS);
    let config = PoolConfig {
        max_connections: 1,
        pipeline_depth: 4,
        idle_timeout: Duration::from_secs(30),
        min_connections: 0,
    };
    let mut providers = Vec::new();
    for (index, server) in [&silent, &healthy].into_iter().enumerate() {
        let endpoint = Endpoint::new(
            "127.0.0.1",
            server.addr().port(),
            TlsMode::Plain,
            None,
            TIMEOUT,
        )
        .unwrap();
        providers.push(Provider {
            pool: Pool::new(endpoint, config, Arc::clone(&downloads)).unwrap(),
            key: format!("p{index}"),
            name: String::new(),
            priority: 0,
            backbone: None,
        });
    }
    let client = Arc::new(Client::new(providers));

    // Three spaced silent abandoned drains trip the breaker; earlier ones do not.
    let mut held = Vec::new();
    for (round, article) in corpus.articles.iter().take(3).enumerate() {
        if round > 0 {
            // Stay safely past the breaker's 2 s failure-coalesce window.
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        let id = article.message_id.clone();
        let (arrived, release) = silent.drop_midway(&id);
        held.push(release);
        let fetch = tokio::spawn({
            let client = Arc::clone(&client);
            async move { client.body(&id, Workload::Stream, None).await }
        });
        arrived.await.unwrap();
        fetch.abort();
        time_to_idle(&client, TIMEOUT / 2).await;

        let stats = &client.stats()[0];
        if round < 2 {
            assert!(stats.open_for.is_none(), "round {round} tripped early");
            assert_eq!(stats.trips, 0);
        } else {
            assert!(stats.open_for.is_some(), "breaker did not trip");
            assert_eq!(stats.trips, 1);
        }
    }

    // With the breaker open, the next request goes straight to the healthy provider.
    let before = silent.body_commands();
    let body = client
        .body(&corpus.articles[3].message_id, Workload::Stream, None)
        .await
        .unwrap();
    assert_eq!(body.data.len(), 64 * 1024);
    assert_eq!(silent.body_commands(), before);
    assert_eq!(healthy.body_commands(), 1);
    drop(held);
}

#[tokio::test]
async fn cancelling_slow_pre_reply_requests_does_not_trip_the_breaker() {
    let corpus = Corpus::generate(1025, 4, 64 * 1024);
    let server = LoopbackServer::start_impaired(
        corpus.articles.clone(),
        Impairment {
            // Healthy but slower than the 2 s abandoned-drain cleanup limit.
            response_delay: Duration::from_secs(3),
            ..Impairment::default()
        },
    )
    .await
    .unwrap();
    let client = Arc::new(client(&server, None));

    // Control: the provider reliably answers within the read timeout.
    let control = client
        .body(&corpus.articles[0].message_id, Workload::Stream, None)
        .await
        .unwrap();
    assert_eq!(control.data.len(), 64 * 1024);

    // Cancel three subsequent requests before `222` arrives: each frees its connection at
    // the 2 s local cleanup limit without tripping the breaker.
    for (round, article) in corpus.articles.iter().skip(1).take(3).enumerate() {
        if round > 0 {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        let id = article.message_id.clone();
        let before = server.body_commands();
        let fetch = tokio::spawn({
            let client = Arc::clone(&client);
            async move { client.body(&id, Workload::Stream, None).await }
        });
        while server.body_commands() == before {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        fetch.abort();
        let idle = time_to_idle(&client, Duration::from_secs(3)).await;
        assert!(idle >= Duration::from_secs(1), "round {round}: {idle:?}");
        assert!(
            client.stats()[0].open_for.is_none(),
            "round {round}: healthy slow provider tripped"
        );
        assert_eq!(client.stats()[0].trips, 0);
    }
}

#[tokio::test]
async fn a_tls_body_arriving_in_slow_ciphertext_chunks_survives_drain() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    const SIZE: usize = 10 * 1024;
    let corpus = Corpus::generate(1025, 2, SIZE);
    let server = LoopbackServer::start_tls(corpus.articles.clone())
        .await
        .unwrap();
    let target_addr = server.addr();

    // Forward TLS traffic through a TCP proxy that trickles the first BODY reply's
    // ciphertext in 22 chunks spaced 110 ms apart (~2.4 s > DRAIN_STALL = 2 s) so
    // rustls cannot assemble a full record before 2 s elapses.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = listener.local_addr().unwrap();
    let trickle = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let proxy_trickle = Arc::clone(&trickle);
    let proxy = tokio::spawn(async move {
        let Ok((client_tcp, _)) = listener.accept().await else {
            return;
        };
        let _ = client_tcp.set_nodelay(true);
        let Ok(server_tcp) = TcpStream::connect(target_addr).await else {
            return;
        };
        let _ = server_tcp.set_nodelay(true);
        let (mut cr, mut cw) = client_tcp.into_split();
        let (mut sr, mut sw) = server_tcp.into_split();
        let c2s = tokio::spawn(async move {
            let _ = tokio::io::copy(&mut cr, &mut sw).await;
        });
        let s2c = tokio::spawn(async move {
            let mut buf = vec![0u8; 64 * 1024];
            let mut trickled = false;
            while let Ok(n) = sr.read(&mut buf).await {
                if n == 0 {
                    break;
                }
                if !trickled && proxy_trickle.load(std::sync::atomic::Ordering::SeqCst) {
                    trickled = true;
                    let chunks = 22usize;
                    let step = (n / chunks).max(1);
                    let mut off = 0;
                    while off < n {
                        let end = (off + step).min(n);
                        if cw.write_all(&buf[off..end]).await.is_err() {
                            return;
                        }
                        let _ = cw.flush().await;
                        off = end;
                        if off < n {
                            tokio::time::sleep(Duration::from_millis(110)).await;
                        }
                    }
                } else {
                    if cw.write_all(&buf[..n]).await.is_err() {
                        break;
                    }
                    let _ = cw.flush().await;
                }
            }
        });
        let _ = tokio::join!(c2s, s2c);
    });

    let endpoint = Endpoint::new(
        "127.0.0.1",
        proxy_addr.port(),
        TlsMode::Unverified,
        None,
        TIMEOUT,
    )
    .unwrap();
    let config = PoolConfig {
        max_connections: 1,
        pipeline_depth: 4,
        idle_timeout: Duration::from_secs(30),
        min_connections: 0,
    };
    let pool = Pool::new(endpoint, config, Downloads::new(PERMITS)).unwrap();
    pool.prewarm(1).await;
    let client = Arc::new(Client::new([Provider {
        pool,
        key: "p0".into(),
        name: String::new(),
        priority: 0,
        backbone: None,
    }]));

    // TLS handshake + greeting are done; now trickle the BODY ciphertext.
    trickle.store(true, std::sync::atomic::Ordering::SeqCst);
    let draining = connection(&client);
    let fetch = tokio::spawn({
        let (client, id) = (Arc::clone(&client), corpus.articles[0].message_id.clone());
        async move { client.body(&id, Workload::Stream, None).await }
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    fetch.abort();

    let idle = time_to_idle(&client, TIMEOUT).await;
    assert!(
        idle >= Duration::from_secs(2),
        "expected full slow TLS record drain, finished in {idle:?}"
    );
    let body = client
        .body(&corpus.articles[1].message_id, Workload::Stream, None)
        .await
        .unwrap();
    assert_eq!(body.data.len(), SIZE);
    assert_eq!(
        connection(&client),
        draining,
        "live TLS connection must survive slow ciphertext drain"
    );
    assert_eq!(client.stats()[0].trips, 0);
    proxy.abort();
}

#[tokio::test]
async fn repeated_pre_reply_drain_cutoffs_demote_for_playback_without_tripping_breaker_or_losing_fallback()
 {
    let corpus = Corpus::generate(1025, 4, 64 * 1024);
    let stalled = LoopbackServer::start(corpus.articles.clone())
        .await
        .unwrap();
    // Hold articles 0..3 before `222` so cancelled requests hit the 2 s pre-reply drain
    // cutoff; article 3 answers immediately so post-demotion retention fallback succeeds.
    let mut holds = Vec::new();
    let mut arrived_rxs = Vec::new();
    for article in &corpus.articles[..3] {
        let (arrived, release) = stalled.hold_article(&article.message_id);
        arrived_rxs.push(arrived);
        holds.push(release);
    }
    // Same-priority peer has articles 0..3 but lacks article 3 (430 retention gap).
    let peer = LoopbackServer::start(corpus.articles[..3].to_vec())
        .await
        .unwrap();
    // Lower-priority backup has everything; must never receive traffic while prio 0 can serve.
    let backup = LoopbackServer::start(corpus.articles.clone())
        .await
        .unwrap();

    let pool_cfg = PoolConfig {
        max_connections: 1,
        pipeline_depth: 1,
        idle_timeout: Duration::from_secs(30),
        min_connections: 0,
    };
    let make_pool = |srv: &LoopbackServer, dl: Arc<Downloads>| {
        let endpoint = Endpoint::new(
            "127.0.0.1",
            srv.addr().port(),
            TlsMode::Plain,
            None,
            TIMEOUT,
        )
        .unwrap();
        Pool::new(endpoint, pool_cfg.clone(), dl).unwrap()
    };
    let stalled_dl = Downloads::new(1);
    let peer_dl = Downloads::new(1);
    let backup_dl = Downloads::new(1);
    let client = Arc::new(Client::new([
        Provider {
            pool: make_pool(&stalled, Arc::clone(&stalled_dl)),
            key: "p0".into(),
            name: String::new(),
            priority: 0,
            backbone: None,
        },
        Provider {
            pool: make_pool(&peer, Arc::clone(&peer_dl)),
            key: "p1".into(),
            name: String::new(),
            priority: 0,
            backbone: None,
        },
        Provider {
            pool: make_pool(&backup, Arc::clone(&backup_dl)),
            key: "p2".into(),
            name: String::new(),
            priority: 1,
            backbone: None,
        },
    ]));

    // Both priority-0 providers start idle, so stable sort routes to p0 first until it demotes.
    for (round, (article, arrived)) in corpus.articles[..3].iter().zip(arrived_rxs).enumerate() {
        if round > 0 {
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
        let id = article.message_id.clone();
        let fetch = tokio::spawn({
            let client = Arc::clone(&client);
            async move { client.body(&id, Workload::Stream, None).await }
        });
        tokio::time::timeout(Duration::from_secs(2), arrived)
            .await
            .expect("request arrived at stalled provider")
            .unwrap();
        fetch.abort();
        time_to_idle(&client, Duration::from_secs(4)).await;
        assert_eq!(client.stats()[0].trips, 0, "round {round} tripped breaker");
        assert!(client.stats()[0].open_for.is_none());
    }

    // After three pre-reply drain cutoffs, p0 is playback-demoted without tripping its
    // breaker: normal playback routes to same-priority p1 without touching p0.
    let p0_before = stalled.body_commands();
    let got0 = client
        .body(&corpus.articles[0].message_id, Workload::Stream, None)
        .await
        .unwrap();
    assert_eq!(got0.data.len(), 64 * 1024);
    assert_eq!(stalled.body_commands(), p0_before);
    assert_eq!(peer.body_commands(), 1);
    assert_eq!(backup.body_commands(), 0);

    // When p1 returns 430 (retention gap), playback still falls back to p0 within
    // priority 0 and never touches priority-1 backup.
    let got3 = client
        .body(&corpus.articles[3].message_id, Workload::Stream, None)
        .await
        .unwrap();
    assert_eq!(got3.data.len(), 64 * 1024);
    assert_eq!(stalled.body_commands(), p0_before + 1);
    assert_eq!(backup.body_commands(), 0);
    assert_eq!(client.stats()[0].trips, 0);
    assert!(client.stats()[0].open_for.is_none());
    drop(holds);
}
