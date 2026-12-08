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
    for round in 0..3 {
        if round > 0 {
            // Stay safely past the breaker's 2 s failure-coalesce window.
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        let id = corpus.articles[round].message_id.clone();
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
