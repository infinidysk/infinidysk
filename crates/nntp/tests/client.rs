#![allow(clippy::unwrap_used)] // Test helpers outside `#[test]` fns; panics are the assertions.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use infinidysk_core::trace::{Probe, SlotTracker};
use infinidysk_nntp::{
    Client, Credentials, Diagnostic, DiagnosticRequest, DiagnosticTarget, Downloads, Endpoint,
    Error, Expect, HedgeHint, Phase, Pool, PoolConfig, Progress, Provider, ProviderRoute, Reserve,
    TlsMode, Usage, Workload,
};
use infinidysk_testkit::{Article, Corpus, Impairment, LoopbackServer, placed, post};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

const ARTICLE_SIZE: usize = 16 * 1024;

#[tokio::test]
async fn an_omitted_repair_must_match_its_exact_posted_range_and_file_length() {
    use infinidysk_core::{BlobId, ByteRange, repair::Omitted};
    use infinidysk_nntp::Body;
    let key = Omitted {
        nzb: BlobId::new(),
        generation: 0,
        set: [1; 16],
        file: [2; 16],
        range: ByteRange {
            start: 100,
            end: 103,
        },
        file_length: 200,
    };
    for (offset, file_size, data) in [
        (101, 200, &b"abc"[..]),
        (100, 201, &b"abc"[..]),
        (100, 200, &b"ab"[..]),
    ] {
        let client = Client::new([]);
        client.set_repairs(Box::new(move |_| {
            Some(Box::pin(async move {
                Ok(Some(Body {
                    announced: data.len() as u64,
                    data: bytes::Bytes::from_static(data),
                    offset,
                    file_size,
                    part: Some(2),
                    total: Some(3),
                }))
            }))
        }));
        assert!(matches!(
            client.repaired_omitted(&key).await,
            Err(Error::Repair(_))
        ));
        assert!(client.repaired("", None).await.unwrap().is_none());
    }
}

#[tokio::test]
async fn damaged_local_bytes_do_not_mask_a_definitive_miss_outside_playback() {
    let server = LoopbackServer::start([]).await.unwrap();
    let client = Client::new([provider(server.addr().port(), 0, None, &Downloads::new(1))]);
    client.set_repairs(Box::new(|_| {
        Some(Box::pin(async { Err(Error::DamagedRepair(0)) }))
    }));
    for workload in [Workload::Health, Workload::Queue] {
        // Distinct IDs keep a cached miss from answering a later check.
        assert!(matches!(
            client
                .body(&format!("body-{workload:?}@test"), workload, None)
                .await,
            Err(Error::NotFound)
        ));
        assert!(matches!(
            client
                .stat(&format!("stat-{workload:?}@test"), workload, None)
                .await,
            Err(Error::NotFound)
        ));
    }
    assert!(matches!(
        client
            .body("missing-stream@test", Workload::Stream, None)
            .await,
        Err(Error::DamagedRepair(0))
    ));
}

#[tokio::test]
async fn a_repair_storage_outage_falls_back_to_providers_and_is_never_a_miss() {
    let corpus = Corpus::generate(1025, 1, ARTICLE_SIZE);
    let server = LoopbackServer::start(corpus.articles.clone())
        .await
        .unwrap();
    let client = Client::new([provider(server.addr().port(), 0, None, &Downloads::new(1))]);
    client.set_repairs(Box::new(|_| {
        Some(Box::pin(async { Err(Error::RepairUnavailable) }))
    }));
    let present = &corpus.articles[0].message_id;
    for workload in [Workload::Health, Workload::Stream, Workload::Queue] {
        // A provider's copy still serves a named article.
        let body = client.body(present, workload, None).await.unwrap();
        assert_eq!(body.data.as_ref(), &corpus.data[..]);
        client.stat(present, workload, None).await.unwrap();
        // A provider miss never stands in for the repair: Health stays inconclusive.
        assert!(matches!(
            client
                .body(
                    &format!("missing-body-{}@test", workload.label()),
                    workload,
                    None
                )
                .await,
            Err(Error::RepairUnavailable)
        ));
        assert!(matches!(
            client
                .stat(
                    &format!("missing-stat-{}@test", workload.label()),
                    workload,
                    None
                )
                .await,
            Err(Error::RepairUnavailable)
        ));
    }
    assert!(matches!(
        client.hedge("missing-hedge@test", None, None).await,
        Err(Error::RepairUnavailable)
    ));
    // The outage never reaches the provider's breaker or failure counters.
    let stats = &client.stats()[0];
    assert_eq!((stats.trips, stats.connect_failures), (0, 0));
    assert!(stats.workloads.iter().all(|w| w.failed == 0));
}

#[tokio::test]
async fn repaired_bodies_and_effective_stat_use_no_provider_or_download_permit() {
    let server = LoopbackServer::start([]).await.unwrap();
    let downloads = Downloads::new(1);
    let client = Client::new([provider(server.addr().port(), 0, None, &downloads)]);
    client.set_repairs(Box::new(|id| {
        matches!(id, infinidysk_nntp::RepairKey::Article("repair@loopback")).then(|| {
            Box::pin(async {
                Ok(Some(infinidysk_nntp::Body {
                    announced: 8,
                    data: bytes::Bytes::from_static(b"repaired"),
                    offset: 100,
                    file_size: 200,
                    part: Some(2),
                    total: Some(3),
                }))
            }) as infinidysk_nntp::ArticleFuture<'_, Option<infinidysk_nntp::Body>>
        })
    }));
    let available = downloads.available_permits();
    assert_eq!(
        client
            .body_with(
                "repair@loopback",
                Workload::Stream,
                None,
                None,
                Some(Expect::at(100))
            )
            .await
            .unwrap()
            .data
            .as_ref(),
        b"repaired"
    );
    assert_eq!(
        client
            .hedge("repair@loopback", None, Some(Expect::at(100)))
            .await
            .unwrap()
            .data
            .as_ref(),
        b"repaired"
    );
    client
        .stat("repair@loopback", Workload::Health, None)
        .await
        .unwrap();
    assert_eq!(server.body_commands(), 0);
    assert_eq!(downloads.available_permits(), available);
    assert!(matches!(
        client
            .provider_stat("repair@loopback", Workload::Health, None)
            .await,
        Err(Error::NotFound)
    ));
    assert!(
        client
            .body_with(
                "repair@loopback",
                Workload::Stream,
                None,
                None,
                Some(Expect::at(101))
            )
            .await
            .is_err()
    );
}

#[tokio::test]
async fn a_cancelled_local_lookup_never_holds_up_provider_reads() {
    let corpus = Corpus::generate(1025, 1, ARTICLE_SIZE);
    let server = LoopbackServer::start(corpus.articles.clone())
        .await
        .unwrap();
    let downloads = Downloads::new(1);
    let client = Arc::new(Client::new([provider(
        server.addr().port(),
        0,
        None,
        &downloads,
    )]));
    let started = Arc::new(tokio::sync::Notify::new());
    let notify = Arc::clone(&started);
    client.set_repairs(Box::new(move |id| {
        if !matches!(id, infinidysk_nntp::RepairKey::Article("waiting@loopback")) {
            return None;
        }
        let notify = Arc::clone(&notify);
        Some(Box::pin(async move {
            notify.notify_one();
            std::future::pending().await
        }))
    }));
    let waiting = {
        let client = Arc::clone(&client);
        tokio::spawn(async move {
            client
                .body("waiting@loopback", Workload::Stream, None)
                .await
        })
    };
    started.notified().await;
    let body = tokio::time::timeout(
        Duration::from_secs(3),
        client.body(&corpus.articles[0].message_id, Workload::Stream, None),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(body.data.as_ref(), corpus.data);
    waiting.abort();
    assert!(waiting.await.unwrap_err().is_cancelled());
    assert_eq!(downloads.available_permits(), 1);
    assert_eq!(server.body_commands(), 1);
}

fn provider(
    port: u16,
    priority: u32,
    backbone: Option<&str>,
    downloads: &Arc<Downloads>,
) -> Provider {
    let endpoint = Endpoint::new(
        "127.0.0.1",
        port,
        TlsMode::Plain,
        None,
        Duration::from_secs(5),
    )
    .unwrap();
    let config = PoolConfig {
        max_connections: 2,
        pipeline_depth: 2,
        idle_timeout: Duration::from_secs(5),
        min_connections: 0,
    };
    Provider {
        pool: Pool::new(endpoint, config, Arc::clone(downloads)).unwrap(),
        key: port.to_string(),
        name: port.to_string(),
        priority,
        backbone: backbone.map(str::to_owned),
    }
}

async fn body(client: &Client, id: &str) -> Result<infinidysk_nntp::Body, Error> {
    client.body(id, Workload::Stream, None).await
}

#[tokio::test]
async fn shutdown_while_waiting_for_a_greeting_never_publishes_a_worker() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let client = Client::new([provider(port, 0, None, &Downloads::new(2))]);
    let warm = client.prewarm(1);
    tokio::pin!(warm);
    let (mut socket, _) = tokio::select! {
        () = &mut warm => panic!("prewarm finished without a greeting"),
        accepted = listener.accept() => accepted.unwrap(),
    };
    let close = client.close(Duration::from_millis(100));
    tokio::pin!(close);
    assert!(
        tokio::time::timeout(Duration::from_millis(20), &mut close)
            .await
            .is_err(),
        "the pending handshake still holds a socket"
    );
    tokio::time::timeout(Duration::from_secs(1), close)
        .await
        .expect("shutdown must respect its deadline");
    socket.write_all(b"200 ready\r\n").await.unwrap();
    let ((), ()) = tokio::join!(warm, async {
        let mut socket = BufReader::new(socket);
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(1), socket.read_line(&mut line))
            .await
            .expect("the late connection must be closed")
            .unwrap();
        assert_eq!(line, "QUIT\r\n");
        socket
            .get_mut()
            .write_all(b"205 closing\r\n")
            .await
            .unwrap();
    });
    assert_eq!(client.connections(), (0, 0));
    tokio::time::timeout(Duration::from_millis(250), client.prewarm(1))
        .await
        .expect("a closed pool must not dial again");
    assert!(
        tokio::time::timeout(
            Duration::from_millis(250),
            client.stat("a@test", Workload::Stream, None)
        )
        .await
        .expect("a closed pool must reject new work")
        .is_err()
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(50), listener.accept())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn an_unexpected_reply_keeps_its_text_without_control_characters() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (read, mut write) = stream.into_split();
        write.write_all(b"200 ready\r\n").await.unwrap();
        let mut lines = BufReader::new(read).lines();
        while lines.next_line().await.unwrap().is_some() {
            write
                .write_all(b"500 Too many \x1b[31mconnections\r\n")
                .await
                .unwrap();
        }
    });
    let client = Client::new([provider(port, 0, None, &Downloads::new(1))]);
    let Err(Error::Status { code, reply }) = body(&client, "a@test").await else {
        panic!("an unexpected reply fails with its status")
    };
    assert_eq!((code, &*reply), (500, "Too many [31mconnections"));
}

#[tokio::test]
async fn a_400_reply_is_retried_on_a_fresh_connection() {
    let corpus = Corpus::generate(1025, 1, ARTICLE_SIZE);
    let article = corpus.articles[0].clone();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let accepts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let accepted = Arc::clone(&accepts);
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            // The first session ends: 400 to the next command, then close.
            let first = accepted.fetch_add(1, Ordering::SeqCst) == 0;
            let wire = article.wire.clone();
            let id = article.message_id.clone();
            tokio::spawn(async move {
                let (read, mut write) = stream.into_split();
                write.write_all(b"200 ready\r\n").await.unwrap();
                let mut lines = BufReader::new(read).lines();
                while lines.next_line().await.unwrap().is_some() {
                    if first {
                        write.write_all(b"400 session ends\r\n").await.unwrap();
                        return;
                    }
                    let head = format!("222 0 <{id}> body follows\r\n");
                    write.write_all(head.as_bytes()).await.unwrap();
                    write.write_all(&wire).await.unwrap();
                }
            });
        }
    });
    let client = Client::new([provider(port, 0, None, &Downloads::new(4))]);

    let got = body(&client, &corpus.articles[0].message_id).await.unwrap();
    assert_eq!(got.data, corpus.data);
    assert_eq!(accepts.load(Ordering::SeqCst), 2);
    // [retrieved, not found, cancelled, timeout, auth, network, protocol, ...]
    let attempts = client.stats()[0].workloads[0].attempts;
    assert_eq!(attempts[..7], [1, 0, 0, 0, 0, 0, 1]);
}

#[tokio::test]
#[allow(clippy::significant_drop_tightening)] // False positive: each client is used until replaced.
async fn client_fails_over_and_reports_misses_conclusively() {
    let corpus = Corpus::generate(1025, 8, ARTICLE_SIZE);
    let full = LoopbackServer::start(corpus.articles.clone())
        .await
        .unwrap();
    let empty = LoopbackServer::start([]).await.unwrap();
    let dead = TcpListener::bind("127.0.0.1:0")
        .await
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let downloads = Downloads::new(16);

    let client = Client::new([
        provider(dead, 0, None, &downloads),
        provider(empty.addr().port(), 0, None, &downloads),
        provider(full.addr().port(), 1, None, &downloads),
    ]);
    for (index, article) in corpus.articles.iter().enumerate() {
        let body = body(&client, &article.message_id).await.unwrap();
        let start = index * ARTICLE_SIZE;
        assert_eq!(body.data, corpus.data[start..start + ARTICLE_SIZE]);
    }
    client
        .stat(&corpus.articles[0].message_id, Workload::Health, None)
        .await
        .unwrap();
    // The dead provider's circuit is open, so a miss everywhere else is inconclusive.
    assert!(matches!(
        body(&client, "missing@test").await,
        Err(Error::Unavailable)
    ));
    // Attempts by outcome: [retrieved, not found, cancelled, ...].
    let stats = client.stats();
    assert!(stats[0].connect_failures >= 1);
    assert!(!stats[0].connected);
    assert!(
        stats[0]
            .connect_error
            .as_deref()
            .is_some_and(|e| e.starts_with("Could not reach the server")),
        "{:?}",
        stats[0].connect_error
    );
    assert!(stats[1].connected && stats[1].connect_error.is_none());
    assert_eq!(stats[0].workloads[0].attempts.iter().sum::<u64>(), 0);
    assert_eq!(stats[1].workloads[0].attempts[..3], [0, 9, 0]);
    // The health check skipped the provider that just lacked the article.
    assert_eq!(stats[1].workloads[2].attempts[..3], [0, 0, 0]);
    assert_eq!(client.missing_hits(), 1);
    assert_eq!(stats[2].workloads[0].attempts[..3], [8, 1, 0]);
    assert_eq!(stats[2].workloads[0].bytes, corpus.data.len() as u64);
    assert_eq!(stats[2].workloads[2].attempts[..3], [1, 0, 0]);
    assert_eq!(stats[2].workloads[0].latency.iter().sum::<u64>(), 9);

    let client = Client::new([
        provider(empty.addr().port(), 0, None, &downloads),
        provider(full.addr().port(), 1, None, &downloads),
    ]);
    assert!(matches!(
        body(&client, "missing@test").await,
        Err(Error::NotFound)
    ));
    // A repeat miss is answered without asking anyone.
    let asked = || {
        client
            .stats()
            .iter()
            .map(|s| s.workloads[0].attempts.iter().sum::<u64>())
            .sum::<u64>()
    };
    let before = asked();
    assert!(matches!(
        body(&client, "missing@test").await,
        Err(Error::NotFound)
    ));
    assert_eq!(asked(), before);
    assert_eq!(client.missing_hits(), 2);
    // An article the NZB never listed is missing without asking anyone.
    assert!(matches!(body(&client, "").await, Err(Error::NotFound)));
    assert_eq!(asked(), before);

    // A miss on one backbone covers its other providers.
    let client = Client::new([
        provider(empty.addr().port(), 0, Some("shared"), &downloads),
        provider(full.addr().port(), 1, Some("shared"), &downloads),
    ]);
    assert!(matches!(
        body(&client, &corpus.articles[0].message_id).await,
        Err(Error::NotFound)
    ));

    // Without providers nothing is proven missing; a swap takes effect for new requests.
    client.replace([]);
    assert!(matches!(
        body(&client, &corpus.articles[0].message_id).await,
        Err(Error::Unavailable)
    ));
    client.replace([provider(full.addr().port(), 0, None, &downloads)]);
    body(&client, &corpus.articles[0].message_id).await.unwrap();
    // Counters follow the provider across the swap; a caller that leaves mid-request
    // still completes exactly once, as cancelled.
    // Polled once (sent), then dropped.
    tokio::select! {
        biased;
        _ = body(&client, &corpus.articles[1].message_id) => panic!("answered on first poll"),
        () = std::future::ready(()) => {}
    }
    let attempts = || client.stats()[0].workloads[0].attempts;
    for _ in 0..500 {
        if attempts()[2] > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(attempts()[..3], [1, 0, 1]);
    assert_eq!(client.provider_names().len(), 2);
    assert_eq!(downloads.available_permits(), 16);
}

#[tokio::test]
async fn only_failures_the_caller_sees_count_as_failed() {
    let corpus = Arc::new(Corpus::generate(1025, 8, ARTICLE_SIZE));
    let server = LoopbackServer::start_dropping(corpus.articles.clone(), 5)
        .await
        .unwrap();
    let downloads = Downloads::new(16);
    let endpoint = Endpoint::new(
        "127.0.0.1",
        server.addr().port(),
        TlsMode::Plain,
        None,
        Duration::from_secs(5),
    )
    .unwrap();
    let config = PoolConfig {
        max_connections: 1,
        pipeline_depth: 4,
        idle_timeout: Duration::from_secs(5),
        min_connections: 0,
    };
    let client = Arc::new(Client::new([Provider {
        pool: Pool::new(endpoint, config, Arc::clone(&downloads)).unwrap(),
        ..provider(server.addr().port(), 0, None, &downloads)
    }]));

    let mut tasks = tokio::task::JoinSet::new();
    for article in &corpus.articles {
        let (client, id) = (Arc::clone(&client), article.message_id.clone());
        tasks.spawn(async move { body(&client, &id).await.map(|_| ()) });
    }
    while let Some(task) = tasks.join_next().await {
        task.unwrap().unwrap();
    }
    // [retrieved, not found, cancelled, timeout, auth, network, ...]: the requests
    // pipelined behind the one that hit the drop were re-sent, not failed.
    let stats = &client.stats()[0].workloads[0];
    assert_eq!(stats.attempts[..6], [8, 0, 0, 0, 0, 1]);
    assert_eq!(stats.failed, 0, "the drop was retried; no caller saw it");

    // A provider that drops every request fails the caller once, after its retries.
    let broken = LoopbackServer::start_dropping(corpus.articles.clone(), 0)
        .await
        .unwrap();
    let client = Client::new([provider(broken.addr().port(), 0, None, &downloads)]);
    assert!(body(&client, &corpus.articles[0].message_id).await.is_err());
    let stats = &client.stats()[0].workloads[0];
    assert_eq!((stats.attempts[5], stats.failed), (3, 1));
}

/// The article with one digit of its `pcrc32` flipped, so it decodes with a CRC mismatch.
fn corrupted(article: &Article) -> Article {
    let mut article = article.clone();
    let at = article
        .wire
        .windows(7)
        .position(|w| w == b"pcrc32=")
        .unwrap()
        + 7;
    article.wire[at] = if article.wire[at] == b'0' { b'1' } else { b'0' };
    article
}

/// Repair and the one-time importers read an article by its posted file size: a copy without
/// one is corrupt to them, so the next provider is asked. Other readers take it.
#[tokio::test]
async fn readers_that_need_the_file_size_pass_over_a_copy_without_it() {
    let whole = infinidysk_testkit::post("s", "a.bin", &[7; 100], 100).remove(0);
    let id = whole.message_id.as_str();
    let header = |size: &str| {
        let mut article = whole.clone();
        let wire = &mut article.wire;
        let at = wire.windows(9).position(|w| w == b" size=100").unwrap();
        wire.splice(at..at + 9, size.bytes());
        article
    };
    let mut empty = whole.clone();
    empty.wire = b"=ybegin line=128 name=a.bin\r\n=yend size=0\r\n.\r\n".to_vec();
    let sized = LoopbackServer::start([whole.clone()]).await.unwrap();
    // `(first provider's copy, whether it posts a size)`.
    for (first, posts_size) in [
        (header(""), false),
        (empty, false),
        (header(" size=0"), true),
    ] {
        let first = LoopbackServer::start([first]).await.unwrap();
        let downloads = Downloads::new(4);
        let alone = Client::new([provider(first.addr().port(), 0, None, &downloads)]);
        let both = Client::new([
            provider(first.addr().port(), 0, None, &downloads),
            provider(sized.addr().port(), 1, None, &downloads),
        ]);
        assert_eq!(body(&both, id).await.unwrap().file_size, 0);
        for (client, rescued) in [(&alone, false), (&both, true)] {
            for result in [
                client.sized_body(id).await,
                client.migration_body(id).await,
                client.repair_body(id, None, None, None).await,
                client
                    .provider_body_placed_within(id, Workload::Health, None, None, None)
                    .await,
            ] {
                if posts_size {
                    assert_eq!(result.unwrap().file_size, 0);
                } else if rescued {
                    assert_eq!(result.unwrap().file_size, 100);
                } else {
                    std::assert_matches!(result, Err(Error::Yenc("missing =ybegin size")));
                }
            }
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum Kind {
    Dropping,
    Refusing,
    Corrupt,
    Missing,
    Full,
}

async fn start(kind: Kind, corpus: &Corpus) -> LoopbackServer {
    let articles = corpus.articles.clone();
    match kind {
        Kind::Dropping => LoopbackServer::start_dropping(articles, 0).await,
        Kind::Refusing => LoopbackServer::start_limited(articles, 0).await,
        Kind::Corrupt => LoopbackServer::start([corrupted(&articles[0])]).await,
        Kind::Missing => LoopbackServer::start([]).await,
        Kind::Full => LoopbackServer::start(articles).await,
    }
    .unwrap()
}

#[tokio::test]
async fn a_corrupt_copy_is_damage_only_when_no_provider_failed() {
    use Kind::{Corrupt, Dropping, Full, Missing, Refusing};
    type Check = fn(&Result<Vec<u8>, Error>, &[u8]) -> bool;
    let corpus = Corpus::generate(1025, 1, ARTICLE_SIZE);
    let id = &corpus.articles[0].message_id;
    let cases: [(&[Kind], Check); 7] = [
        (&[Corrupt], |r, _| {
            matches!(r, Err(Error::CrcMismatch { .. }))
        }),
        (&[Missing, Corrupt], |r, _| {
            matches!(r, Err(Error::CrcMismatch { .. }))
        }),
        (&[Dropping, Corrupt], |r, _| {
            matches!(r, Err(Error::Unavailable))
        }),
        (&[Refusing, Corrupt], |r, _| {
            matches!(r, Err(Error::Unavailable))
        }),
        (&[Corrupt, Dropping], |r, _| matches!(r, Err(Error::Closed))),
        // At its connection limit, the second provider may still hold an intact copy.
        (&[Corrupt, Refusing], |r, _| {
            matches!(r, Err(Error::Unavailable))
        }),
        (&[Dropping, Corrupt, Full], |r, data| {
            r.as_deref().ok() == Some(data)
        }),
    ];
    for (kinds, check) in cases {
        let downloads = Downloads::new(4);
        let mut servers = Vec::new();
        for &kind in kinds {
            servers.push(start(kind, &corpus).await);
        }
        let priorities = (0..).zip(&servers);
        let client = Client::new(
            priorities.map(|(priority, s)| provider(s.addr().port(), priority, None, &downloads)),
        );

        let result = body(&client, id).await.map(|b| b.data.to_vec());
        assert!(
            check(&result, &corpus.data),
            "{kinds:?}: {:?}",
            result.map(|d| d.len())
        );
        let corrupt = kinds.iter().position(|k| matches!(k, Corrupt)).unwrap();
        assert_eq!(servers[corrupt].body_commands(), 1, "{kinds:?}");
        let rescued = matches!(kinds.last(), Some(Full));
        assert_eq!(client.rescues().len(), usize::from(rescued), "{kinds:?}");
        assert_eq!(downloads.available_permits(), 4, "{kinds:?}");
    }
}

#[tokio::test]
#[allow(clippy::significant_drop_tightening)] // False positive: the client is used to the end.
async fn client_fails_over_from_a_wrong_part() {
    let corpus = Corpus::generate(1025, 2, ARTICLE_SIZE);
    // This provider answers the first article's id with the second part.
    let mut swapped = corpus.articles[1].clone();
    swapped
        .message_id
        .clone_from(&corpus.articles[0].message_id);
    let wrong = LoopbackServer::start([swapped]).await.unwrap();
    let full = LoopbackServer::start(corpus.articles.clone())
        .await
        .unwrap();
    let downloads = Downloads::new(16);
    let client = Client::new([
        provider(wrong.addr().port(), 0, None, &downloads),
        provider(full.addr().port(), 1, None, &downloads),
    ]);
    let id = &corpus.articles[0].message_id;

    let body = client
        .body_with(id, Workload::Stream, None, None, Some(Expect::at(0)))
        .await
        .unwrap();
    assert_eq!(body.data, corpus.data[..ARTICLE_SIZE]);
    // Without an expected offset the wrong part is taken as is.
    let body = client
        .body_with(id, Workload::Stream, None, None, None)
        .await
        .unwrap();
    assert_eq!(body.offset, ARTICLE_SIZE as u64);
}

#[tokio::test]
async fn conflicting_number_is_withheld_until_the_cascade_finishes() {
    let downloads = Downloads::new(4);
    for size in [100, 100_000] {
        let data = vec![0x41; size];
        let article = placed("n@test", 4, 5, size * 5, 2 * size, &data);
        let server = LoopbackServer::start([article]).await.unwrap();
        // A preferred copy with a different prefix must pass its CRC before
        // any of its bytes can displace the playable fallback.
        let bad = corrupted(&placed(
            "n@test",
            3,
            5,
            size * 5,
            2 * size,
            &vec![0x42; size],
        ));
        let backup = LoopbackServer::start([bad]).await.unwrap();
        let client = Client::new([
            provider(server.addr().port(), 0, None, &downloads),
            provider(backup.addr().port(), 1, None, &downloads),
        ]);
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let progress = Progress {
            tx,
            wanted: Arc::new(AtomicBool::new(true)),
        };
        let bounds = Expect::exact((size * 2) as u64, u32::try_from(size).unwrap());
        let expected = bounds.with_number(std::num::NonZeroU32::new(3));
        let body = client
            .body_with(
                "n@test",
                Workload::Stream,
                None,
                Some(&progress),
                Some(expected),
            )
            .await
            .unwrap();
        assert_eq!(body.part, Some(4));
        assert_eq!(body.data, data);
        assert!(
            rx.is_empty(),
            "even terminal progress must wait for selection"
        );
        assert_eq!(server.body_commands(), 1);
        assert_eq!(backup.body_commands(), 1);
        let again = client
            .body_with("n@test", Workload::Health, None, None, Some(bounds))
            .await
            .unwrap();
        assert_eq!(again.part, Some(4), "a conflict must not cache a miss");
    }
}

/// Answers every BODY with `chunks`, written 100 ms apart so each arrives as its own read.
async fn raw_body_server(chunks: Vec<Vec<u8>>) -> u16 {
    raw_body_server_paced(chunks, Duration::from_millis(100)).await
}

/// [`raw_body_server`] waiting `pause` between chunks.
async fn raw_body_server_paced(chunks: Vec<Vec<u8>>, pause: Duration) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let chunks = Arc::new(chunks);
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            stream.set_nodelay(true).unwrap();
            let chunks = Arc::clone(&chunks);
            tokio::spawn(async move {
                let (read, mut write) = stream.into_split();
                write.write_all(b"200 ready\r\n").await.unwrap();
                let mut lines = BufReader::new(read).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    if !line.starts_with("BODY ") {
                        write.write_all(b"500 unsupported\r\n").await.unwrap();
                        continue;
                    }
                    for (index, chunk) in chunks.iter().enumerate() {
                        if index > 0 {
                            tokio::time::sleep(pause).await;
                        }
                        write.write_all(chunk).await.unwrap();
                        write.flush().await.unwrap();
                    }
                }
            });
        }
    });
    port
}

/// `data` yEnc-encoded and the terminator, with no `=yend`.
fn trailerless(head: &[u8], data: &[u8]) -> Vec<u8> {
    [head, &simd_yenc::encode(data, 128), b"\r\n.\r\n"].concat()
}

const REPLY: &[u8] = b"222 0 <a@test> body follows\r\n";

#[tokio::test]
#[allow(clippy::significant_drop_tightening)] // False positive: the client is used to the end.
async fn short_trailerless_body_fails_over() {
    let data = b"abcdefgh";
    let head = [REPLY, b"=ybegin line=128 size=8 name=x\r\n"].concat();
    let short = raw_body_server(vec![trailerless(&head, &data[..4])]).await;
    let full = LoopbackServer::start(post("t", "x", data, data.len()))
        .await
        .unwrap();
    let downloads = Downloads::new(16);
    let client = Client::new([
        provider(short, 0, None, &downloads),
        provider(full.addr().port(), 1, None, &downloads),
    ]);
    let body = body(&client, "t-0@loopback").await.unwrap();
    assert_eq!(&*body.data, data);
    assert_eq!(downloads.available_permits(), 16);
}

#[tokio::test]
async fn a_slow_part_header_gets_its_own_reply_budget() {
    // The pause before `=ypart ` and the pause inside that line each fit the 300 ms
    // reply budget, but together they do not.
    let timeout = Duration::from_millis(300);
    let first = [REPLY, b"=ybegin part=1 line=128 size=4 name=x\r\n"].concat();
    let rest = trailerless(b"begin=1 end=4\r\n", b"abcd");
    let port = raw_body_server_paced(vec![first, b"=ypart ".to_vec(), rest], timeout * 2 / 3).await;
    let downloads = Downloads::new(16);
    let endpoint = Endpoint::new("127.0.0.1", port, TlsMode::Plain, None, timeout).unwrap();
    let config = PoolConfig {
        max_connections: 1,
        pipeline_depth: 1,
        idle_timeout: Duration::from_secs(5),
        min_connections: 0,
    };
    let client = Client::new([Provider {
        pool: Pool::new(endpoint, config, Arc::clone(&downloads)).unwrap(),
        ..provider(port, 0, None, &downloads)
    }]);
    let body = body(&client, "a@test").await.unwrap();
    assert_eq!(&*body.data, b"abcd");
}

#[tokio::test]
async fn a_body_ended_by_the_terminator_in_one_read_streams_its_last_bytes() {
    let data = b"abcdefgh";
    let head = [REPLY, b"=ybegin line=128 size=8 name=x\r\n"].concat();
    let port = raw_body_server(vec![trailerless(&head, data)]).await;
    let backup = LoopbackServer::start([]).await.unwrap();
    let downloads = Downloads::new(16);
    let client = Client::new([
        provider(port, 0, None, &downloads),
        provider(backup.addr().port(), 1, None, &downloads),
    ]);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let progress = Progress {
        tx,
        wanted: Arc::new(AtomicBool::new(true)),
    };
    let expect = Expect::exact(0, 8).with_number(std::num::NonZeroU32::new(3));
    let body = client
        .body_with(
            "a@test",
            Workload::Stream,
            None,
            Some(&progress),
            Some(expect),
        )
        .await
        .unwrap();
    assert_eq!(&*body.data, data);
    assert_eq!(body.part, None);
    assert_eq!(backup.body_commands(), 0);
    let mut last = None;
    while let Ok(streamed) = rx.try_recv() {
        last = Some(streamed);
    }
    let streamed = last.expect("the terminal bytes reach progress");
    assert_eq!(streamed.len(), data.len());
    streamed.with(|bytes| assert_eq!(bytes, data));
}

#[tokio::test]
async fn a_complete_trailerless_part_with_a_split_header_is_kept() {
    let first = [REPLY, b"=ybegin part=1 line=128 size=100 name=x\r\n=yp"].concat();
    let rest = trailerless(b"art begin=1 end=4\r\n", b"abcd");
    let port = raw_body_server(vec![first, rest]).await;
    let downloads = Downloads::new(16);
    let client = Client::new([provider(port, 0, None, &downloads)]);
    let body = body(&client, "a@test").await.unwrap();
    assert_eq!(&*body.data, b"abcd");
    assert_eq!(downloads.available_permits(), 16);
}

/// Asks with `wrong`, then `right`, on one connection: a misplaced article fails before
/// any byte reaches progress, and the connection still reads the next reply.
async fn check_identity(chunks: Vec<Vec<u8>>, data: &[u8], right: Expect, wrong: Expect) {
    let port = raw_body_server(chunks).await;
    let client = Client::new([provider(port, 0, None, &Downloads::new(16))]);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let progress = Progress {
        tx,
        wanted: Arc::new(AtomicBool::new(true)),
    };
    let fetch = |expect| {
        client.body_with(
            "a@test",
            Workload::Stream,
            None,
            Some(&progress),
            Some(expect),
        )
    };

    assert!(
        matches!(fetch(wrong).await, Err(Error::Placement(_))),
        "{wrong:?} is another article"
    );
    assert!(rx.try_recv().is_err(), "nothing of another part is sent");
    let ids = |client: &Client| -> Vec<u32> {
        client.stats()[0].connections.iter().map(|c| c.id).collect()
    };
    let before = ids(&client);
    assert_eq!(before.len(), 1);

    let body = fetch(right).await.unwrap();
    assert_eq!((&*body.data, Some(body.offset)), (data, right.offset));
    assert_eq!(
        ids(&client),
        before,
        "the same connection read the next reply"
    );
}

#[tokio::test]
async fn fragmented_part_headers_preserve_identity_checks() {
    let corpus = Corpus::generate(1025, 2, ARTICLE_SIZE);
    let data = &corpus.data[ARTICLE_SIZE..];
    let (begin, size) = (ARTICLE_SIZE as u64, corpus.data.len());
    let head = [
        REPLY,
        format!("=ybegin part=2 total=2 line=128 size={size} name=x\r\n").as_bytes(),
    ]
    .concat();
    let part = format!("=ypart begin={} end={size}\r\n", begin + 1);
    let tail = [
        &simd_yenc::encode(data, 128)[..],
        format!(
            "\r\n=yend size={} part=2 pcrc32={:08x}\r\n.\r\n",
            data.len(),
            simd_yenc::crc32(0, data)
        )
        .as_bytes(),
    ]
    .concat();

    let contiguous = vec![[&head[..], part.as_bytes(), &tail].concat()];
    check_identity(contiguous.clone(), data, Expect::at(begin), Expect::at(0)).await;
    // The right offset with another announced length is another article too.
    let len = u32::try_from(data.len()).unwrap();
    let exact = Expect::exact(begin, len);
    check_identity(contiguous, data, exact, Expect::exact(begin, len + 1)).await;
    // The `=ypart` line split after `=yp`, so the first read cannot see it.
    let split = vec![
        [&head[..], b"=yp"].concat(),
        [&part.as_bytes()[3..], &tail].concat(),
    ];
    check_identity(split.clone(), data, Expect::at(begin), Expect::at(0)).await;
    check_identity(split, data, exact, Expect::exact(begin, len - 1)).await;

    // Swapped `=ypart` (`begin > end`): withholds progress until end-of-body confirms
    // `decoded == begin - end + 1`, fails with Placement on wrong Expect without sending
    // progress, and keeps the connection reusable for the next reply.
    let swapped_part = format!("=ypart begin={size} end={}\r\n", begin + 1);
    let swapped_split = vec![
        [&head[..], swapped_part.as_bytes(), &tail[..32]].concat(),
        tail[32..].to_vec(),
    ];
    check_identity(swapped_split, data, exact, Expect::at(0)).await;

    // No `=ypart`: the offset is 0, checked at the first decoded byte.
    let data = b"abcdefgh";
    let crc = simd_yenc::crc32(0, data);
    let whole = vec![
        [
            REPLY,
            b"=ybegin line=128 size=8 name=x\r\n",
            &simd_yenc::encode(data, 128),
            b"\r\n=ye",
        ]
        .concat(),
        format!("nd size=8 crc32={crc:08x}\r\n.\r\n").into_bytes(),
    ];
    check_identity(whole.clone(), data, Expect::at(0), Expect::at(5)).await;
    check_identity(whole, data, Expect::exact(0, 8), Expect::exact(0, 9)).await;

    // An empty article never decodes a byte, but its offset is still checked.
    let empty = [
        REPLY,
        b"=ybegin line=128 size=0 name=x\r\n=yend size=0\r\n.\r\n",
    ]
    .concat();
    check_identity(vec![empty], b"", Expect::at(0), Expect::at(5)).await;
}

/// The first article of a two-part post, `768` bytes at offset 0.
const FIRST: usize = 768;

#[tokio::test]
#[allow(clippy::significant_drop_tightening)] // False positive: the client is used to the end.
async fn a_copy_posted_elsewhere_fails_over_to_the_one_that_fits() {
    let data: Vec<u8> = (0..FIRST * 2)
        .map(|i| u8::try_from(i % 251).unwrap())
        .collect();
    let right = placed("x@test", 1, 2, data.len(), 0, &data[..FIRST]);
    // Another post's article under the same id: another offset with the same length,
    // and the right offset and part with another length, count and file size.
    let others = [
        placed("x@test", 2, 2, data.len(), FIRST, &data[FIRST..]),
        placed("x@test", 1, 3, 2000, 0, &data[..700]),
    ];
    for other in others {
        let wrong = LoopbackServer::start([other]).await.unwrap();
        let full = LoopbackServer::start([right.clone()]).await.unwrap();
        let downloads = Downloads::new(16);
        let client = Client::new([
            provider(wrong.addr().port(), 0, None, &downloads),
            provider(full.addr().port(), 1, None, &downloads),
        ]);
        let expect = Some(Expect::exact(0, u32::try_from(FIRST).unwrap()));
        let body = client
            .body_with("x@test", Workload::Stream, None, None, expect)
            .await
            .unwrap();
        assert_eq!(&*body.data, &data[..FIRST]);
        let rescues = client.rescues();
        assert_eq!(rescues.len(), 1, "the second provider rescued it");
    }
}

#[tokio::test]
#[allow(clippy::significant_drop_tightening)] // False positive: the client is used to the end.
async fn no_fitting_copy_reports_where_providers_posted_it() {
    let data = vec![7u8; 700];
    let other = placed("x@test", 1, 3, 2000, 0, &data);
    let a = LoopbackServer::start([other.clone()]).await.unwrap();
    let b = LoopbackServer::start([other]).await.unwrap();
    let missing = LoopbackServer::start(Vec::<Article>::new()).await.unwrap();
    let downloads = Downloads::new(16);
    let client = Client::new([
        provider(a.addr().port(), 0, Some("one"), &downloads),
        provider(b.addr().port(), 1, Some("two"), &downloads),
        provider(missing.addr().port(), 2, Some("three"), &downloads),
    ]);
    let expect = Some(Expect::exact(0, 768));
    let error = client
        .body_with("x@test", Workload::Stream, None, None, expect)
        .await
        .unwrap_err();
    let Error::Placement(placement) = error else {
        panic!("a misplaced copy outranks a miss: {error:?}");
    };
    assert_eq!(
        (placement.offset, placement.len, placement.file_size),
        (0, 700, 2000)
    );
    assert_eq!((placement.part, placement.total), (Some(1), Some(3)));
    assert_eq!((placement.providers, placement.agree), (2, true));
    // Without an expectation the copy is taken as is.
    let body = client
        .body_with("x@test", Workload::Stream, None, None, Some(Expect::at(0)))
        .await
        .unwrap();
    assert_eq!(body.data.len(), 700);
}

#[tokio::test]
#[allow(clippy::significant_drop_tightening)] // False positive: the client is used to the end.
async fn a_misplaced_copy_is_reported_with_the_provider_that_sent_it() {
    let a = LoopbackServer::start([placed("x@test", 1, 3, 2000, 0, &[1; 700])])
        .await
        .unwrap();
    let b = LoopbackServer::start([placed("x@test", 2, 2, 1536, 768, &[2; 768])])
        .await
        .unwrap();
    let downloads = Downloads::new(16);
    let client = Client::new([
        provider(a.addr().port(), 0, Some("one"), &downloads),
        provider(b.addr().port(), 1, Some("two"), &downloads),
    ]);
    let first = client.stats()[0].id;
    let Err(Error::Placement(placement)) = client
        .body_with(
            "x@test",
            Workload::Stream,
            None,
            None,
            Some(Expect::exact(0, 768)),
        )
        .await
    else {
        panic!("no copy fits");
    };
    assert_eq!((placement.providers, placement.agree), (2, false));
    assert_eq!(
        (placement.provider, placement.offset, placement.len),
        (first, 0, 700),
        "the fields and the provider come from the same copy"
    );
    let failed: Vec<_> = client
        .stats()
        .iter()
        .map(|p| p.workloads[0].failed)
        .collect();
    assert_eq!(
        failed,
        [1, 0],
        "the failure counts against the sampled provider"
    );
}

#[tokio::test]
async fn a_decoded_length_is_checked_only_against_a_layout() {
    // Announces 8 bytes and decodes 9 with a valid CRC: SABnzbd keeps such an article.
    let data = b"abcdefghi";
    let crc = simd_yenc::crc32(0, data);
    let article = [
        REPLY,
        b"=ybegin part=1 total=2 line=128 size=16 name=x\r\n=ypart begin=1 end=8\r\n",
        &simd_yenc::encode(data, 128),
        format!("\r\n=yend size=9 part=1 pcrc32={crc:08x}\r\n.\r\n").as_bytes(),
    ]
    .concat();
    let port = raw_body_server(vec![article]).await;
    let client = Client::new([provider(port, 0, None, &Downloads::new(16))]);
    let fetch = |expect| client.body_with("a@test", Workload::Stream, None, None, expect);

    let body = fetch(None).await.unwrap();
    assert_eq!((&*body.data, body.announced), (&data[..], 8));
    assert_eq!(&*fetch(Some(Expect::at(0))).await.unwrap().data, data);
    assert_eq!(
        &*fetch(Some(Expect::at_least(0, 8))).await.unwrap().data,
        data
    );
    assert_eq!(&*fetch(Some(Expect::exact(0, 9))).await.unwrap().data, data);
    let Err(Error::Placement(placement)) = fetch(Some(Expect::exact(0, 8))).await else {
        panic!("9 decoded bytes are not the 8 the layout holds");
    };
    assert_eq!((placement.len, placement.decoded), (8, Some(9)));
}

#[tokio::test]
async fn a_complete_trailerless_article_is_kept() {
    let head = [REPLY, b"=ybegin line=128 size=8 name=x\r\n"].concat();
    let port = raw_body_server(vec![trailerless(&head, b"abcdefgh")]).await;
    let downloads = Downloads::new(16);
    let client = Client::new([provider(port, 0, None, &downloads)]);
    let body = body(&client, "a@test").await.unwrap();
    assert_eq!(&*body.data, b"abcdefgh");
    assert_eq!(downloads.available_permits(), 16);
}

#[tokio::test]
#[allow(clippy::significant_drop_tightening)] // Early drops would not change the test.
async fn progress_shares_nothing_until_wanted_then_the_whole_buffer() {
    const SIZE: usize = 256 * 1024;
    let corpus = Corpus::generate(1025, 1, SIZE);
    // A second per article, written a quarter second apart.
    let impairment = Impairment {
        bandwidth: Some(SIZE as u64),
        ..Impairment::default()
    };
    let server = LoopbackServer::start_impaired(corpus.articles.clone(), impairment)
        .await
        .unwrap();
    let downloads = Downloads::new(16);
    let client = Client::new([provider(server.addr().port(), 0, None, &downloads)]);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let progress = Progress {
        tx,
        wanted: Arc::new(AtomicBool::new(false)),
    };
    let id = &corpus.articles[0].message_id;

    let fetch = client.body_with(id, Workload::Stream, None, Some(&progress), None);
    let arm = async {
        // Part of the body is in by now.
        tokio::time::sleep(Duration::from_millis(300)).await;
        let quiet = rx.is_empty();
        progress.wanted.store(true, Ordering::Relaxed);
        quiet
    };
    let (body, quiet) = tokio::join!(fetch, arm);
    let body = body.unwrap();
    assert!(quiet, "nothing is sent before it is wanted");
    let first = rx.try_recv().expect("bytes were shared once wanted");
    let mut sends = 1;
    while let Ok(streamed) = rx.try_recv() {
        assert!(
            Arc::ptr_eq(&streamed, &first),
            "one response shares one buffer"
        );
        sends += 1;
    }
    assert!(sends > 1, "each publish is sent as it lands");
    assert_eq!(first.len(), SIZE);
    first.with(|data| {
        assert!(
            data == &body.data[..],
            "the shared buffer holds the whole body"
        );
        assert_eq!(data.as_ptr(), body.data.as_ptr(), "the body is not copied");
    });
}

/// A speed-test lease on provider `key` that opens no connections of its own.
async fn diagnostic(client: &Client, key: &str) -> Diagnostic {
    client
        .diagnose(DiagnosticRequest {
            target: DiagnosticTarget::Enabled {
                key: key.to_owned(),
                reserve: Reserve::Primary,
            },
            siblings: Vec::new(),
            depth: 1,
            meter: Arc::new(Usage::default()),
            uncapped: false,
            wait: Duration::from_secs(1),
            cancel: CancellationToken::new(),
        })
        .await
        .unwrap()
}

#[tokio::test]
async fn lease_holds_background_work_and_playback_preempts_it() {
    let corpus = Corpus::generate(1025, 1, ARTICLE_SIZE);
    let server = LoopbackServer::start(corpus.articles.clone())
        .await
        .unwrap();
    let port = server.addr().port();
    let downloads = Downloads::new(16);
    let client = Arc::new(Client::new([provider(port, 0, None, &downloads)]));
    let id = corpus.articles[0].message_id.clone();

    let lease = diagnostic(&client, &port.to_string()).await;
    let queued = tokio::spawn({
        let (client, id) = (Arc::clone(&client), id.clone());
        async move { client.stat(&id, Workload::Queue, None).await }
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!queued.is_finished());
    assert!(!lease.token().is_cancelled());

    body(&client, &id).await.unwrap();
    assert!(lease.token().is_cancelled());
    drop(lease);
    queued.await.unwrap().unwrap();
}

#[tokio::test]
async fn a_route_retired_on_its_own_still_falls_back_to_other_providers() {
    let corpus = Corpus::generate(1025, 1, ARTICLE_SIZE);
    let primary = LoopbackServer::start(corpus.articles.clone())
        .await
        .unwrap();
    let backup = LoopbackServer::start(corpus.articles.clone())
        .await
        .unwrap();
    let downloads = Downloads::new(16);
    let route = ProviderRoute::default();
    // The primary dials on its own route, so retiring it leaves the snapshot in place.
    let mut first = provider(primary.addr().port(), 0, None, &downloads);
    let endpoint = Endpoint::new(
        "127.0.0.1",
        primary.addr().port(),
        TlsMode::Plain,
        None,
        Duration::from_secs(5),
    )
    .unwrap()
    .with_route(route.clone());
    let config = PoolConfig {
        max_connections: 2,
        pipeline_depth: 2,
        idle_timeout: Duration::from_secs(5),
        min_connections: 0,
    };
    first.pool = Pool::new(endpoint, config, Arc::clone(&downloads)).unwrap();
    let client = Client::new([first, provider(backup.addr().port(), 1, None, &downloads)]);
    route.retire();

    let id = &corpus.articles[0].message_id;
    let body = body(&client, id).await.unwrap();
    assert_eq!(body.data, corpus.data[..ARTICLE_SIZE]);
    assert_eq!(primary.body_commands(), 0);
    assert_eq!(backup.body_commands(), 1);
}

#[tokio::test]
#[allow(clippy::significant_drop_tightening)] // The client must outlive the drained reply.
async fn bodies_drained_after_the_caller_left_reach_the_sink() {
    let corpus = Corpus::generate(1025, 1, ARTICLE_SIZE);
    let impairment = Impairment {
        response_delay: Duration::from_millis(100),
        ..Impairment::default()
    };
    let server = LoopbackServer::start_impaired(corpus.articles.clone(), impairment)
        .await
        .unwrap();
    let downloads = Downloads::new(16);
    let client = Client::new([provider(server.addr().port(), 0, None, &downloads)]);
    let seen = Arc::new(Mutex::new(Vec::new()));
    client.set_sink(Box::new({
        let seen = Arc::clone(&seen);
        move |id, _, body, drained| {
            seen.lock()
                .unwrap()
                .push((id.to_owned(), body.data.len(), drained));
        }
    }));
    let id = &corpus.articles[0].message_id;

    let left = tokio::time::timeout(Duration::from_millis(50), body(&client, id)).await;
    assert!(
        left.is_err(),
        "the caller leaves while the reply is pending"
    );
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(*seen.lock().unwrap(), [(id.clone(), ARTICLE_SIZE, true)]);
}

#[tokio::test]
#[allow(clippy::significant_drop_tightening)] // False positive: the client is used to the end.
async fn a_stalled_stream_read_fails_over_without_retrying() {
    let corpus = Corpus::generate(1025, 1, ARTICLE_SIZE);
    let stalled =
        LoopbackServer::start_stalling(corpus.articles.clone(), 0, Duration::from_secs(60))
            .await
            .unwrap();
    let backup = LoopbackServer::start(corpus.articles.clone())
        .await
        .unwrap();
    let downloads = Downloads::new(16);
    let timeout = Duration::from_millis(300);
    let port = stalled.addr().port();
    let endpoint = Endpoint::new("127.0.0.1", port, TlsMode::Plain, None, timeout).unwrap();
    let config = PoolConfig {
        max_connections: 2,
        pipeline_depth: 1,
        idle_timeout: Duration::from_secs(5),
        min_connections: 0,
    };
    let client = Client::new([
        Provider {
            pool: Pool::new(endpoint, config, Arc::clone(&downloads)).unwrap(),
            ..provider(port, 0, None, &downloads)
        },
        provider(backup.addr().port(), 1, None, &downloads),
    ]);

    let started = std::time::Instant::now();
    body(&client, &corpus.articles[0].message_id).await.unwrap();
    assert!(started.elapsed() < timeout * 2, "{:?}", started.elapsed());
    assert_eq!((stalled.body_commands(), backup.body_commands()), (1, 1));
}

#[tokio::test]
async fn total_permits_is_unknown_while_a_replaced_budget_still_holds_slots() {
    let corpus = Corpus::generate(1025, 1, ARTICLE_SIZE);
    let server = LoopbackServer::start(corpus.articles.clone())
        .await
        .unwrap();
    let id = corpus.articles[0].message_id.clone();
    let (arrived, release) = server.hold_article(&id);
    let port = server.addr().port();
    let client = Arc::new(Client::new([provider(port, 0, None, &Downloads::new(4))]));
    assert_eq!(client.total_permits(), Some(4));
    let fetch = tokio::spawn({
        let client = Arc::clone(&client);
        async move { body(&client, &id).await.map(drop) }
    });
    arrived.await.unwrap();

    client.replace([provider(port, 0, None, &Downloads::new(2))]);
    assert_eq!(
        client.total_permits(),
        None,
        "a slot of the old budget counts against neither total"
    );
    release.send(()).unwrap();
    fetch.await.unwrap().unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while client.total_permits() != Some(2) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the new budget counts once the old one drains");
}

/// A provider whose new handshakes hang once one connection is open, that connection
/// busy with a BODY held for 600 ms, and a healthy backup one level down.
async fn hung_connects(
    corpus: &Corpus,
) -> (
    LoopbackServer,
    LoopbackServer,
    Arc<Client>,
    tokio::task::JoinHandle<Result<(), Error>>,
) {
    let flaky =
        LoopbackServer::start_hanging(corpus.articles.clone(), 1, 1, Duration::from_millis(600))
            .await
            .unwrap();
    let backup = LoopbackServer::start(corpus.articles.clone())
        .await
        .unwrap();
    let downloads = Downloads::new(16);
    let port = flaky.addr().port();
    let timeout = Duration::from_secs(1);
    let endpoint = Endpoint::new("127.0.0.1", port, TlsMode::Plain, None, timeout).unwrap();
    let config = PoolConfig {
        max_connections: 2,
        pipeline_depth: 2,
        idle_timeout: Duration::from_secs(5),
        min_connections: 0,
    };
    let client = Arc::new(Client::new([
        Provider {
            pool: Pool::new(endpoint, config, Arc::clone(&downloads)).unwrap(),
            ..provider(port, 0, None, &downloads)
        },
        provider(backup.addr().port(), 1, None, &downloads),
    ]));
    body(&client, &corpus.articles[0].message_id).await.unwrap();
    let busy = tokio::spawn({
        let (client, id) = (Arc::clone(&client), corpus.articles[1].message_id.clone());
        async move { body(&client, &id).await.map(|_| ()) }
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    (flaky, backup, client, busy)
}

#[tokio::test]
async fn a_hung_new_connection_does_not_stall_playback() {
    let corpus = Corpus::generate(1025, 3, ARTICLE_SIZE);
    let (_flaky, backup, client, busy) = hung_connects(&corpus).await;

    let started = std::time::Instant::now();
    body(&client, &corpus.articles[2].message_id).await.unwrap();
    assert!(
        started.elapsed() < Duration::from_millis(900),
        "{:?}",
        started.elapsed()
    );
    busy.await.unwrap().unwrap();
    assert_eq!(
        backup.body_commands(),
        0,
        "pipelined on the live connection"
    );
}

#[tokio::test]
async fn a_request_waiting_on_a_hung_connect_fails_over() {
    let corpus = Corpus::generate(1025, 3, ARTICLE_SIZE);
    let (flaky, backup, client, busy) = hung_connects(&corpus).await;

    client
        .body(&corpus.articles[2].message_id, Workload::Queue, None)
        .await
        .unwrap();
    busy.await.unwrap().unwrap();
    assert_eq!((flaky.body_commands(), backup.body_commands()), (2, 1));
}

#[tokio::test]
async fn a_hedge_waits_for_an_idle_connection_instead_of_pipelining() {
    // At 2 MB/s per connection: a 2 MB article holds one connection ~1 s, 400 KB the
    // other ~0.2 s.
    let article = |size, id: &str| {
        let mut article = Corpus::generate(1025, 1, size).articles.remove(0);
        article.message_id = id.to_owned();
        article
    };
    let small = Corpus::generate(1025, 1, ARTICLE_SIZE);
    let impairment = Impairment {
        bandwidth: Some(2_000_000),
        ..Impairment::default()
    };
    let articles = [
        article(2_000_000, "slow@loopback"),
        article(400_000, "short@loopback"),
        small.articles[0].clone(),
    ];
    let server = LoopbackServer::start_impaired(articles, impairment)
        .await
        .unwrap();
    let downloads = Downloads::new(16);
    let client = Arc::new(Client::new([provider(
        server.addr().port(),
        0,
        None,
        &downloads,
    )]));
    let mut busy = tokio::task::JoinSet::new();
    for id in ["slow@loopback", "short@loopback"] {
        let client = Arc::clone(&client);
        busy.spawn(async move { body(&client, id).await.map(drop) });
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let started = std::time::Instant::now();
    client
        .hedge(&small.articles[0].message_id, None, None)
        .await
        .unwrap();
    assert!(
        started.elapsed() < Duration::from_millis(600),
        "queued behind the slow article: {:?}",
        started.elapsed()
    );
    while let Some(task) = busy.join_next().await {
        task.unwrap().unwrap();
    }
}

fn single_connection(port: u16, depth: usize, downloads: &Arc<Downloads>) -> Pool {
    let endpoint = Endpoint::new(
        "127.0.0.1",
        port,
        TlsMode::Plain,
        None,
        Duration::from_secs(5),
    )
    .unwrap();
    let config = PoolConfig {
        max_connections: 1,
        pipeline_depth: depth,
        idle_timeout: Duration::from_secs(5),
        min_connections: 0,
    };
    Pool::new(endpoint, config, Arc::clone(downloads)).unwrap()
}

#[tokio::test]
async fn a_large_article_takes_a_whole_depth_of_permits() {
    let large = Corpus::generate(1025, 1, 2_097_152);
    let impairment = Impairment {
        bandwidth: Some(2_000_000),
        ..Impairment::default()
    };
    let server = LoopbackServer::start_impaired(large.articles.clone(), impairment)
        .await
        .unwrap();
    let downloads = Downloads::new(16);
    let held = Arc::new(SlotTracker::default());
    let plain = provider(server.addr().port(), 0, None, &downloads);
    let client = Arc::new(Client::new([Provider {
        pool: single_connection(server.addr().port(), 8, &downloads).with_weight_large(true),
        ..plain
    }]));
    let probe = Probe {
        trace: None,
        wait: None,
        watch: None,
        segment: 0,
        hedge: false,
        size: 2_097_152,
        held: Some(Arc::clone(&held)),
    };
    let fetch = tokio::spawn({
        let (client, id) = (Arc::clone(&client), large.articles[0].message_id.clone());
        async move {
            client
                .body(&id, Workload::Stream, Some(&probe))
                .await
                .map(drop)
        }
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        downloads.available_permits(),
        8,
        "not ceil(size / 1 MB) = 3"
    );
    assert_eq!(held.total_held(), 8, "the probe counts the slots it holds");
    fetch.await.unwrap().unwrap();
    assert_eq!(downloads.available_permits(), 16);
    assert_eq!(held.total_held(), 0);
}

#[tokio::test]
async fn playback_finds_a_connection_imports_leave_free() {
    let large = Corpus::generate(1025, 1, 4_000_000);
    let small = Corpus::generate(1025, 1, ARTICLE_SIZE);
    for (max_connections, workload) in [(4, Workload::Queue), (10, Workload::Health)] {
        let ids: Vec<_> = (0..max_connections + 2)
            .map(|index| format!("background-{index}@loopback"))
            .collect();
        let mut articles = vec![small.articles[0].clone()];
        for id in &ids {
            let mut article = large.articles[0].clone();
            article.message_id.clone_from(id);
            articles.push(article);
        }
        let impairment = Impairment {
            bandwidth: Some(2_000_000),
            ..Impairment::default()
        };
        let server = LoopbackServer::start_impaired(articles, impairment)
            .await
            .unwrap();
        let port = server.addr().port();
        let downloads = Downloads::new(max_connections * 2);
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
            pipeline_depth: 2,
            idle_timeout: Duration::from_secs(5),
            min_connections: 0,
        };
        let client = Arc::new(Client::new([Provider {
            pool: Pool::new(endpoint, config, Arc::clone(&downloads)).unwrap(),
            ..provider(port, 0, None, &downloads)
        }]));
        let mut busy = tokio::task::JoinSet::new();
        for id in &ids {
            let (client, id) = (Arc::clone(&client), id.clone());
            busy.spawn(async move { client.body(&id, workload, None).await.map(drop) });
        }
        tokio::time::timeout(Duration::from_millis(600), async {
            while client.stats()[0].busy != ids.len() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            downloads.available_permits(),
            max_connections * 2 - ids.len()
        );
        let background_connections = client.stats()[0].connections.len();

        let started = std::time::Instant::now();
        let received = body(&client, &small.articles[0].message_id).await.unwrap();
        let elapsed = started.elapsed();
        eprintln!("{max_connections} connections: playback response took {elapsed:?}");
        assert!(
            elapsed < Duration::from_millis(600),
            "playback queued behind background BODYs: {elapsed:?}"
        );
        assert_eq!(received.data, small.data);
        assert_eq!(background_connections, max_connections - 1);
        tokio::time::timeout(Duration::from_secs(15), async {
            while let Some(task) = busy.join_next().await {
                task.unwrap().unwrap();
            }
        })
        .await
        .unwrap();
    }
}

/// Polls `future` once and requires it to wait.
async fn assert_waits<F: Future + Unpin>(future: &mut F, case: &str) {
    tokio::select! {
        biased;
        _ = future => panic!("{case}: finished without a free slot"),
        () = std::future::ready(()) => {}
    }
}

#[tokio::test]
async fn playback_progresses_while_background_work_fills_a_small_pool() {
    const PLAYBACK: usize = 4;
    let corpus = Corpus::generate(1025, PLAYBACK + 1, ARTICLE_SIZE);
    let payload = |index: usize| &corpus.data[index * ARTICLE_SIZE..][..ARTICLE_SIZE];
    let playback_id = &corpus.articles[PLAYBACK].message_id;
    let probes = [
        (Workload::Health, false),
        (Workload::Health, true),
        (Workload::Queue, true),
    ];
    for (connections, (workload, stat)) in
        (1..=4).flat_map(|connections| probes.map(|probe| (connections, probe)))
    {
        let command = if stat { "STAT" } else { "BODY" };
        let case = format!("{connections} connections, {} {command}", workload.label());
        // Four connections keep one back for playback; smaller pools have no reserve.
        let held = connections.min(3);
        let scenario = async {
            let server = LoopbackServer::start(corpus.articles.clone())
                .await
                .unwrap();
            let port = server.addr().port();
            let downloads = Downloads::new(connections);
            // Longer than a whole case, so no transport timeout can free a held slot.
            let timeout = Duration::from_secs(10);
            let endpoint = Endpoint::new("127.0.0.1", port, TlsMode::Plain, None, timeout).unwrap();
            let config = PoolConfig {
                max_connections: connections,
                pipeline_depth: 1,
                idle_timeout: timeout,
                min_connections: 0,
            };
            let client = Arc::new(Client::new([Provider {
                pool: Pool::new(endpoint, config, Arc::clone(&downloads)).unwrap(),
                ..provider(port, 0, None, &downloads)
            }]));
            let hold = |index: usize| {
                let id = &corpus.articles[index].message_id;
                if stat {
                    server.hold_stat(id)
                } else {
                    server.hold_article(id)
                }
            };
            // A BODY as PAR2 repair reads it, or an availability check.
            let background = |index: usize| {
                let client = Arc::clone(&client);
                let id = corpus.articles[index].message_id.clone();
                Box::pin(async move {
                    let result = if stat {
                        client.stat(&id, workload, None).await.map(|()| None)
                    } else {
                        client
                            .provider_body_placed_within(&id, workload, None, None, None)
                            .await
                            .map(|body| Some(body.data))
                    };
                    (index, result.unwrap())
                })
            };

            let mut tasks = tokio::task::JoinSet::new();
            let mut releases = Vec::new();
            for index in 0..held {
                let (arrived, release) = hold(index);
                tasks.spawn(background(index));
                arrived.await.unwrap();
                releases.push(release);
            }
            // One more queues ahead of playback. Its reply is held too, so playback
            // cannot finish if it takes the slot playback needs.
            let (_arrived, release) = hold(held);
            releases.push(release);
            let mut competitor = background(held);
            assert_waits(&mut competitor, &case).await;
            tasks.spawn(competitor);
            assert_eq!(client.background_free_permits(), Some(0), "{case}");
            assert_eq!(client.free_permits(), Some(connections - held), "{case}");

            let mut playback = Box::pin(body(&client, playback_id));
            if connections == held {
                assert_waits(&mut playback, &case).await;
                releases.remove(0).send(()).unwrap();
            }
            assert_eq!(playback.await.unwrap().data, payload(PLAYBACK), "{case}");

            // Each send succeeds only while the server still holds that reply.
            for release in releases {
                release.send(()).unwrap();
            }
            while let Some(task) = tasks.join_next().await {
                let (index, data) = task.unwrap();
                if let Some(data) = data {
                    assert_eq!(data, payload(index), "{case}");
                }
            }
            // The wait left no remembered miss: the same article is asked for again.
            let again = body(&client, playback_id).await.unwrap();
            assert_eq!(again.data, payload(PLAYBACK), "{case}");
            assert_eq!(server.body_counts()[playback_id], 2, "{case}");
            assert_eq!(client.missing_hits(), 0, "{case}");

            assert_eq!(client.free_permits(), Some(connections), "{case}");
            assert_eq!(client.background_free_permits(), Some(held), "{case}");
            assert_eq!(downloads.available_permits(), connections, "{case}");
            assert_eq!(client.stats()[0].busy, 0, "{case}");
        };
        tokio::time::timeout(Duration::from_secs(5), scenario)
            .await
            .unwrap_or_else(|_| panic!("{case}: stalled"));
    }
}

#[tokio::test]
async fn pipelined_requests_count_once_per_connection() {
    let corpus = Corpus::generate(1025, 4, 2_000_000);
    let impairment = Impairment {
        bandwidth: Some(2_000_000),
        ..Impairment::default()
    };
    let server = LoopbackServer::start_impaired(corpus.articles.clone(), impairment)
        .await
        .unwrap();
    let downloads = Downloads::new(16);
    let client = Arc::new(Client::new([provider(
        server.addr().port(),
        0,
        None,
        &downloads,
    )]));
    let mut busy = tokio::task::JoinSet::new();
    for article in &corpus.articles {
        let (client, id) = (Arc::clone(&client), article.message_id.clone());
        busy.spawn(async move { client.body(&id, Workload::Queue, None).await.map(drop) });
    }
    tokio::time::sleep(Duration::from_millis(300)).await;

    let stats = &client.stats()[0];
    assert_eq!((stats.busy, stats.active), (4, 2));
    for connection in &stats.connections {
        assert_eq!(
            (connection.phase, connection.requests),
            (Phase::Transfer, 2),
            "{connection:?}"
        );
        assert!(connection.since_byte.unwrap() < Duration::from_millis(200));
    }
    assert_eq!(stats.connections.len(), 2);
    while let Some(task) = busy.join_next().await {
        task.unwrap().unwrap();
    }
}

#[tokio::test]
#[allow(clippy::significant_drop_tightening)] // False positive: the client is used to the end.
async fn used_up_quota_falls_back_and_is_never_forced() {
    let corpus = Corpus::generate(1025, 2, ARTICLE_SIZE);
    let server = LoopbackServer::start(corpus.articles.clone())
        .await
        .unwrap();
    let port = server.addr().port();
    let downloads = Downloads::new(16);
    let usage = Arc::new(Usage::default());
    usage.set_cap(Some(1));
    let metered = || {
        let endpoint = Endpoint::new(
            "127.0.0.1",
            port,
            TlsMode::Plain,
            None,
            Duration::from_secs(5),
        )
        .unwrap()
        .with_usage(Arc::clone(&usage));
        let config = PoolConfig {
            max_connections: 1,
            pipeline_depth: 1,
            idle_timeout: Duration::from_secs(5),
            min_connections: 0,
        };
        Provider {
            pool: Pool::new(endpoint, config, Arc::clone(&downloads)).unwrap(),
            key: "metered".to_owned(),
            ..provider(port, 0, None, &downloads)
        }
    };
    let client = Client::new([metered(), provider(port, 1, None, &downloads)]);

    body(&client, &corpus.articles[0].message_id).await.unwrap();
    assert!(
        usage.used() > ARTICLE_SIZE as u64,
        "socket bytes are counted"
    );
    assert!(usage.exhausted());
    body(&client, &corpus.articles[1].message_id).await.unwrap();
    let stats = client.stats();
    assert_eq!(stats[0].workloads[0].attempts[0], 1);
    assert_eq!(
        stats[1].workloads[0].attempts[0], 1,
        "the fallback served it"
    );

    client.replace([metered()]);
    let hint = HedgeHint {
        provider: Some(0),
        connection: None,
    };
    assert!(!client.can_hedge_for(&corpus.articles[0].message_id, 1024, hint));
    assert!(matches!(
        body(&client, &corpus.articles[0].message_id).await,
        Err(Error::QuotaExhausted)
    ));
}

#[tokio::test]
#[allow(clippy::significant_drop_tightening)] // False positive: the client is used to the end.
async fn exhausted_provider_does_not_mask_not_found_or_corrupt_answers() {
    let corpus = Corpus::generate(1025, 2, ARTICLE_SIZE);
    let missing_id = &corpus.articles[0].message_id;
    let other_id = &corpus.articles[1].message_id;

    let mut corrupt_article = corpus.articles[0].clone();
    let at = corrupt_article
        .wire
        .windows(7)
        .position(|w| w == b"pcrc32=")
        .unwrap()
        + 7;
    corrupt_article.wire[at] = if corrupt_article.wire[at] == b'0' {
        b'1'
    } else {
        b'0'
    };

    let full = LoopbackServer::start(corpus.articles.clone())
        .await
        .unwrap();
    let empty = LoopbackServer::start([]).await.unwrap();
    let corrupt = LoopbackServer::start([corrupt_article]).await.unwrap();
    let refusing = LoopbackServer::start([]).await.unwrap();
    refusing.refuse_logins(Some("481 Authentication failed"));

    let downloads = Downloads::new(16);
    let exhausted_usage = Arc::new(Usage::default());
    exhausted_usage.set_cap(Some(1));
    exhausted_usage.set_used(1);

    let metered = |server: &LoopbackServer, key: &str, priority: u32, usage: &Arc<Usage>| {
        let port = server.addr().port();
        let endpoint = Endpoint::new(
            "127.0.0.1",
            port,
            TlsMode::Plain,
            None,
            Duration::from_secs(5),
        )
        .unwrap()
        .with_usage(Arc::clone(usage));
        let config = PoolConfig {
            max_connections: 2,
            pipeline_depth: 1,
            idle_timeout: Duration::from_secs(5),
            min_connections: 0,
        };
        Provider {
            pool: Pool::new(endpoint, config, Arc::clone(&downloads)).unwrap(),
            key: key.to_owned(),
            ..provider(port, priority, None, &downloads)
        }
    };

    // 1. Exhausted provider + healthy 430 gives NotFound for BODY, STAT, and remembered misses.
    let client = Client::new([
        metered(&full, "quota", 0, &exhausted_usage),
        provider(empty.addr().port(), 1, None, &downloads),
    ]);
    assert!(matches!(
        body(&client, missing_id).await,
        Err(Error::NotFound)
    ));
    assert_eq!(full.body_commands(), 0);
    assert_eq!(empty.body_commands(), 1);
    assert!(matches!(
        client.stat(missing_id, Workload::Health, None).await,
        Err(Error::NotFound)
    ));
    // Second BODY hits the remembered-miss cache without asking the healthy server again.
    assert!(matches!(
        body(&client, missing_id).await,
        Err(Error::NotFound)
    ));
    assert_eq!(empty.body_commands(), 1);

    // Migration cannot commit a permanent skip based on that cached miss.
    std::assert_matches!(
        client.body(missing_id, Workload::Queue, None).await,
        Err(Error::NotFound)
    );
    std::assert_matches!(
        client.migration_body(missing_id).await,
        Err(Error::QuotaExhausted)
    );
    // Neither can a repair, while other provider-only reads keep the plain answer.
    std::assert_matches!(
        client.repair_body(missing_id, None, None, None).await,
        Err(Error::PartialQuota(answer)) if matches!(*answer, Error::NotFound)
    );
    std::assert_matches!(
        client
            .provider_body_within(missing_id, Workload::Health, None, None)
            .await,
        Err(Error::NotFound)
    );
    assert_eq!(empty.body_commands(), 1);
    assert_eq!(full.body_commands(), 0);

    // A later sibling's 430 covers the exhausted provider's backbone too.
    let mut exhausted = metered(&full, "quota", 0, &exhausted_usage);
    exhausted.backbone = Some("shared".into());
    let client = Client::new([
        exhausted,
        provider(empty.addr().port(), 1, Some("shared"), &downloads),
    ]);
    std::assert_matches!(
        client.migration_body(missing_id).await,
        Err(Error::NotFound)
    );
    assert_eq!(empty.body_commands(), 2);
    assert_eq!(full.body_commands(), 0);

    // 2. Exhausted provider + healthy corrupt copy returns the corrupt error, not Unavailable.
    let client = Client::new([
        metered(&full, "quota", 0, &exhausted_usage),
        provider(corrupt.addr().port(), 1, None, &downloads),
    ]);
    assert!(matches!(
        body(&client, missing_id).await,
        Err(Error::CrcMismatch { .. })
    ));
    assert_eq!(full.body_commands(), 0);
    assert_eq!(corrupt.body_commands(), 1);
    std::assert_matches!(
        client.migration_body(missing_id).await,
        Err(Error::QuotaExhausted)
    );
    std::assert_matches!(
        client.repair_body(missing_id, None, None, None).await,
        Err(Error::PartialQuota(answer)) if matches!(*answer, Error::CrcMismatch { .. })
    );
    assert_eq!(corrupt.body_commands(), 3);
    assert_eq!(full.body_commands(), 0);

    // 3. Multiple exhausted providers with no healthy provider return QuotaExhausted.
    let client = Client::new([
        metered(&full, "quota-a", 0, &exhausted_usage),
        metered(&empty, "quota-b", 1, &exhausted_usage),
    ]);
    assert!(matches!(
        body(&client, missing_id).await,
        Err(Error::QuotaExhausted)
    ));

    // 4. Lone exhausted provider with a remembered miss still returns NotFound for that id,
    //    and QuotaExhausted for an unremembered id.
    let single_usage = Arc::new(Usage::default());
    single_usage.set_cap(Some(100));
    let client = Client::new([metered(&empty, "lone", 0, &single_usage)]);
    assert!(matches!(
        body(&client, missing_id).await,
        Err(Error::NotFound)
    ));
    single_usage.set_used(100);
    assert!(matches!(
        body(&client, missing_id).await,
        Err(Error::NotFound)
    ));
    assert!(matches!(
        body(&client, other_id).await,
        Err(Error::QuotaExhausted)
    ));

    // 5. Exhausted provider + healthy 430 + login-paused provider still returns Unavailable.
    let mut paused_provider = provider(refusing.addr().port(), 1, None, &downloads);
    let credentials = infinidysk_nntp::Credentials {
        username: "user".into(),
        password: "secret".into(),
    };
    let endpoint = Endpoint::new(
        "127.0.0.1",
        refusing.addr().port(),
        TlsMode::Plain,
        Some(credentials),
        Duration::from_secs(5),
    )
    .unwrap();
    let config = PoolConfig {
        max_connections: 2,
        pipeline_depth: 1,
        idle_timeout: Duration::from_secs(5),
        min_connections: 0,
    };
    paused_provider.pool = Pool::new(endpoint, config, Arc::clone(&downloads)).unwrap();
    paused_provider.key = "paused".to_owned();
    let client = Client::new([
        metered(&full, "quota", 0, &exhausted_usage),
        provider(empty.addr().port(), 1, None, &downloads),
        paused_provider,
    ]);
    assert!(matches!(
        body(&client, missing_id).await,
        Err(Error::Unavailable)
    ));
}

#[tokio::test]
async fn warm_keeps_the_floor_only_where_eligible_and_never_during_a_lease() {
    let servers = [
        LoopbackServer::start([]).await.unwrap(),
        LoopbackServer::start([]).await.unwrap(),
        LoopbackServer::start([]).await.unwrap(),
    ];
    let downloads = Downloads::new(16);
    let used_up = Arc::new(Usage::default());
    used_up.set_cap(Some(1));
    used_up.set_used(1);
    let floored = |server: &LoopbackServer, priority, floor, usage: Option<&Arc<Usage>>| {
        let port = server.addr().port();
        let mut endpoint = Endpoint::new(
            "127.0.0.1",
            port,
            TlsMode::Plain,
            None,
            Duration::from_secs(5),
        )
        .unwrap();
        if let Some(usage) = usage {
            endpoint = endpoint.with_usage(Arc::clone(usage));
        }
        let config = PoolConfig {
            max_connections: 4,
            pipeline_depth: 2,
            idle_timeout: Duration::from_secs(5),
            min_connections: floor,
        };
        Provider {
            pool: Pool::new(endpoint, config, Arc::clone(&downloads)).unwrap(),
            ..provider(port, priority, None, &downloads)
        }
    };
    let client = Client::new([
        floored(&servers[0], 0, 2, None),
        floored(&servers[1], 0, 2, Some(&used_up)),
        floored(&servers[2], 1, 0, None),
    ]);
    let open = || servers.each_ref().map(LoopbackServer::open_connections);
    let settle = |want: [usize; 3]| async move {
        for _ in 0..100 {
            if open() == want {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(open(), want);
    };

    let primary = servers[0].addr().port().to_string();
    let lease = diagnostic(&client, &primary).await;
    client.warm().await;
    settle([0, 0, 0]).await;

    drop(lease);
    client.warm().await;
    settle([2, 0, 0]).await;
}

#[tokio::test]
async fn background_connects_that_fail_are_counted_without_a_trip() {
    let dead = TcpListener::bind("127.0.0.1:0")
        .await
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let downloads = Downloads::new(16);
    let endpoint = Endpoint::new(
        "127.0.0.1",
        dead,
        TlsMode::Plain,
        None,
        Duration::from_secs(5),
    )
    .unwrap();
    let config = PoolConfig {
        max_connections: 2,
        pipeline_depth: 2,
        idle_timeout: Duration::from_secs(5),
        min_connections: 2,
    };
    let client = Client::new([Provider {
        pool: Pool::new(endpoint, config, Arc::clone(&downloads)).unwrap(),
        ..provider(dead, 0, None, &downloads)
    }]);

    client.warm().await;
    let stats = &client.stats()[0];
    assert_eq!((stats.connect_failures, stats.trips), (2, 0));
    assert!(stats.open_for.is_none());
}

#[tokio::test]
async fn requests_during_the_connect_backoff_count_one_connect_failure() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let accepts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = Arc::clone(&accepts);
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            counted.fetch_add(1, Ordering::SeqCst);
            let _ = stream.write_all(b"502 service unavailable\r\n").await;
        }
    });
    let client = Client::new([provider(port, 0, None, &Downloads::new(16))]);

    for _ in 0..21 {
        assert!(body(&client, "a@test").await.is_err());
    }
    let stats = &client.stats()[0];
    assert_eq!(accepts.load(Ordering::SeqCst), 1);
    assert_eq!(stats.connect_failures, 1);
    assert_eq!(
        stats.workloads[0].failed, 21,
        "every caller still saw its failure"
    );
}

#[tokio::test]
async fn provider_hedge_with_avoids_stalled_connection_and_cascades_to_backup() {
    use tokio::io::AsyncReadExt;

    let corpus = Corpus::generate(1025, 1, ARTICLE_SIZE);
    let id = corpus.articles[0].message_id.clone();

    // Primary accepts one connection, replies slowly enough that it stays busy during the hedge.
    let primary_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let primary_port = primary_listener.local_addr().unwrap().port();
    let primary_task = tokio::spawn(async move {
        let (mut stream, _) = primary_listener.accept().await.unwrap();
        stream.write_all(b"200 ready\r\n").await.unwrap();
        let mut buf = [0u8; 256];
        let _ = stream.read(&mut buf).await;
        tokio::time::sleep(Duration::from_secs(5)).await;
    });

    // Backup serves the corpus immediately.
    let backup = LoopbackServer::start(corpus.articles.clone())
        .await
        .unwrap();
    let downloads = Downloads::new(8);
    let primary_endpoint = Endpoint::new(
        "127.0.0.1",
        primary_port,
        TlsMode::Plain,
        None,
        Duration::from_secs(4),
    )
    .unwrap();
    let primary_pool = Pool::new(
        primary_endpoint,
        PoolConfig {
            max_connections: 1,
            pipeline_depth: 2,
            idle_timeout: Duration::from_secs(60),
            min_connections: 0,
        },
        Arc::clone(&downloads),
    )
    .unwrap();
    let client = Arc::new(Client::new([
        Provider {
            pool: primary_pool,
            ..provider(primary_port, 0, Some("primary"), &downloads)
        },
        provider(backup.addr().port(), 1, Some("backup"), &downloads),
    ]));

    // Start an attempt on primary's sole connection and wait until it is in flight.
    let slow = tokio::spawn({
        let client = Arc::clone(&client);
        let id = id.clone();
        async move { client.body(&id, Workload::Stream, None).await }
    });
    let stalled_conn = tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            if let Some(conn) = client.stats()[0].connections.first()
                && conn.requests > 0
            {
                return conn.id;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("primary request should be in flight");

    // Hedge avoiding primary's sole stalled socket cascades cleanly to backup and streams progress.
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let progress = Progress {
        tx,
        wanted: Arc::new(AtomicBool::new(true)),
    };
    let body = client
        .provider_hedge_with(&id, None, Some(&progress), None, Some(stalled_conn))
        .await
        .expect("hedge should rescue via backup provider");
    assert_eq!(body.data.as_ref(), corpus.data.as_slice());
    assert!(
        rx.try_recv().is_ok(),
        "hedge with progress should publish streamed bytes"
    );
    assert_eq!(
        client.stats()[0].trips,
        0,
        "avoiding primary's sole socket must not trip its circuit breaker"
    );

    slow.abort();
    primary_task.abort();
}

#[tokio::test]
async fn provider_hedge_without_connection_id_cascades_instead_of_pipelining_sole_busy_socket() {
    use tokio::io::AsyncReadExt;

    let corpus = Corpus::generate(1025, 1, ARTICLE_SIZE);
    let id = corpus.articles[0].message_id.clone();

    let primary_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let primary_port = primary_listener.local_addr().unwrap().port();
    let primary_task = tokio::spawn(async move {
        let (mut stream, _) = primary_listener.accept().await.unwrap();
        stream.write_all(b"200 ready\r\n").await.unwrap();
        let mut buf = [0u8; 256];
        let _ = stream.read(&mut buf).await;
        tokio::time::sleep(Duration::from_secs(5)).await;
    });

    let backup = LoopbackServer::start(corpus.articles.clone())
        .await
        .unwrap();
    let downloads = Downloads::new(8);
    let primary_endpoint = Endpoint::new(
        "127.0.0.1",
        primary_port,
        TlsMode::Plain,
        None,
        Duration::from_secs(4),
    )
    .unwrap();
    let primary_pool = Pool::new(
        primary_endpoint,
        PoolConfig {
            max_connections: 1,
            pipeline_depth: 2,
            idle_timeout: Duration::from_secs(60),
            min_connections: 0,
        },
        Arc::clone(&downloads),
    )
    .unwrap();
    let client = Arc::new(Client::new([
        Provider {
            pool: primary_pool,
            ..provider(primary_port, 0, Some("primary"), &downloads)
        },
        provider(backup.addr().port(), 1, Some("backup"), &downloads),
    ]));

    let slow = tokio::spawn({
        let client = Arc::clone(&client);
        let id = id.clone();
        async move { client.body(&id, Workload::Stream, None).await }
    });
    tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            if client.stats()[0]
                .connections
                .first()
                .is_some_and(|c| c.requests == 1)
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("primary request should be in flight");

    // Unidentified hedge (the path playback calls without a connection id) must not
    // pipeline behind the sole busy primary socket and should rescue via backup.
    let body = client
        .provider_hedge(&id, None, None)
        .await
        .expect("unidentified hedge should rescue via backup provider");
    assert_eq!(body.data.as_ref(), corpus.data.as_slice());
    assert_eq!(
        client.stats()[0].connections[0].requests,
        1,
        "primary's sole busy socket must not receive the hedge request"
    );
    assert_eq!(client.stats()[0].trips, 0);

    slow.abort();
    primary_task.abort();
}

#[tokio::test]
async fn provider_hedge_with_bounds_wait_on_hanging_peer_handshake_and_cascades_to_backup() {
    use tokio::io::AsyncReadExt;

    let corpus = Corpus::generate(1025, 1, ARTICLE_SIZE);
    let id = corpus.articles[0].message_id.clone();

    let primary_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let primary_port = primary_listener.local_addr().unwrap().port();
    let primary_task = tokio::spawn(async move {
        // First connection greets and holds its request; second hangs before greeting.
        let (mut first, _) = primary_listener.accept().await.unwrap();
        first.write_all(b"200 ready\r\n").await.unwrap();
        let mut buf = [0u8; 256];
        let _ = first.read(&mut buf).await;
        let (_second, _) = primary_listener.accept().await.unwrap();
        tokio::time::sleep(Duration::from_secs(5)).await;
    });

    let backup = LoopbackServer::start(corpus.articles.clone())
        .await
        .unwrap();
    let downloads = Downloads::new(8);
    let primary_endpoint = Endpoint::new(
        "127.0.0.1",
        primary_port,
        TlsMode::Plain,
        None,
        Duration::from_secs(4),
    )
    .unwrap();
    let primary_pool = Pool::new(
        primary_endpoint,
        PoolConfig {
            max_connections: 2,
            pipeline_depth: 2,
            idle_timeout: Duration::from_secs(60),
            min_connections: 0,
        },
        Arc::clone(&downloads),
    )
    .unwrap();
    let client = Arc::new(Client::new([
        Provider {
            pool: primary_pool,
            ..provider(primary_port, 0, Some("primary"), &downloads)
        },
        provider(backup.addr().port(), 1, Some("backup"), &downloads),
    ]));

    let slow1 = tokio::spawn({
        let client = Arc::clone(&client);
        let id = id.clone();
        async move { client.body(&id, Workload::Stream, None).await }
    });
    let stalled_conn = tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            if let Some(conn) = client.stats()[0].connections.first()
                && conn.requests == 1
            {
                return conn.id;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("first primary request should be in flight");

    // Start a peer task that opens the second connection and hangs waiting for greeting.
    let hanging_peer = tokio::spawn({
        let client = Arc::clone(&client);
        let id = id.clone();
        async move { client.body(&id, Workload::Queue, None).await }
    });
    tokio::time::timeout(Duration::from_secs(1), async {
        while client.stats()[0].connecting == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("second primary connect should be in flight");

    let started = std::time::Instant::now();
    let body = client
        .provider_hedge_with(&id, None, None, None, Some(stalled_conn))
        .await
        .expect("hedge should cascade to backup instead of waiting out hanging peer connect");
    let elapsed = started.elapsed();
    assert_eq!(body.data.as_ref(), corpus.data.as_slice());
    assert!(
        elapsed < Duration::from_millis(650),
        "hedge waited {elapsed:?} on hanging peer handshake, expected bounded cascade"
    );

    hanging_peer.abort();
    slow1.abort();
    primary_task.abort();
}

#[tokio::test]
async fn provider_hedge_with_bounds_its_own_hanging_handshake_and_cascades_to_backup() {
    use tokio::io::AsyncReadExt;

    let corpus = Corpus::generate(1025, 1, ARTICLE_SIZE);
    let id = corpus.articles[0].message_id.clone();

    let primary_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let primary_port = primary_listener.local_addr().unwrap().port();
    let primary_task = tokio::spawn(async move {
        // First connection greets and holds its request; the hedge's own dial then hangs
        // before greeting.
        let (mut first, _) = primary_listener.accept().await.unwrap();
        first.write_all(b"200 ready\r\n").await.unwrap();
        let mut buf = [0u8; 256];
        let _ = first.read(&mut buf).await;
        let (_second, _) = primary_listener.accept().await.unwrap();
        tokio::time::sleep(Duration::from_secs(5)).await;
    });

    let backup = LoopbackServer::start(corpus.articles.clone())
        .await
        .unwrap();
    let downloads = Downloads::new(8);
    // A 2 s timeout gives the hedge's own dial 1 s of patience and the dial itself 2 s.
    let primary_endpoint = Endpoint::new(
        "127.0.0.1",
        primary_port,
        TlsMode::Plain,
        None,
        Duration::from_secs(2),
    )
    .unwrap();
    let primary_pool = Pool::new(
        primary_endpoint,
        PoolConfig {
            max_connections: 2,
            pipeline_depth: 2,
            idle_timeout: Duration::from_secs(60),
            min_connections: 0,
        },
        Arc::clone(&downloads),
    )
    .unwrap();
    let client = Arc::new(Client::new([
        Provider {
            pool: primary_pool,
            ..provider(primary_port, 0, Some("primary"), &downloads)
        },
        provider(backup.addr().port(), 1, Some("backup"), &downloads),
    ]));

    let slow = tokio::spawn({
        let client = Arc::clone(&client);
        let id = id.clone();
        async move { client.body(&id, Workload::Stream, None).await }
    });
    let stalled_conn = tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            if let Some(conn) = client.stats()[0].connections.first()
                && conn.requests == 1
            {
                return conn.id;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("primary request should be in flight");

    // The only live socket is avoided, so the hedge dials the spare slot itself.
    let started = std::time::Instant::now();
    let body = client
        .provider_hedge_with(&id, None, None, None, Some(stalled_conn))
        .await
        .expect("hedge should cascade to backup instead of waiting out its own handshake");
    let elapsed = started.elapsed();
    assert_eq!(body.data.as_ref(), corpus.data.as_slice());
    assert!(
        elapsed < Duration::from_millis(1600),
        "hedge waited {elapsed:?} on its own hanging handshake, expected bounded cascade"
    );

    slow.abort();
    primary_task.abort();
}

#[tokio::test]
async fn provider_hedge_with_takes_socket_that_recovers_during_its_own_handshake() {
    use tokio::io::AsyncReadExt;

    let corpus = Corpus::generate(1025, 2, ARTICLE_SIZE);
    let id0 = corpus.articles[0].message_id.clone();
    let id1 = corpus.articles[1].message_id.clone();
    let articles = corpus.articles.clone();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        // The first socket holds its request. The second stalls 1 s on its first
        // request, then answers every request. The hedge's own dial hangs before greeting.
        let (mut first, _) = listener.accept().await.unwrap();
        first.write_all(b"200 ready\r\n").await.unwrap();
        let mut buf = [0u8; 256];
        let _ = first.read(&mut buf).await;
        let (second, _) = listener.accept().await.unwrap();
        let recovering = tokio::spawn(async move {
            let (read, mut write) = second.into_split();
            write.write_all(b"200 ready\r\n").await.unwrap();
            let mut lines = BufReader::new(read).lines();
            let mut stalled = false;
            while let Some(line) = lines.next_line().await.unwrap() {
                if !std::mem::replace(&mut stalled, true) {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
                let article = articles
                    .iter()
                    .find(|a| line.contains(&a.message_id))
                    .expect("request names a corpus article");
                let head = format!("222 0 <{}> body follows\r\n", article.message_id);
                write.write_all(head.as_bytes()).await.unwrap();
                write.write_all(&article.wire).await.unwrap();
            }
        });
        let (_third, _) = listener.accept().await.unwrap();
        tokio::time::sleep(Duration::from_secs(10)).await;
        drop((first, recovering));
    });

    let downloads = Downloads::new(8);
    // A 4 s timeout gives the hedge's own dial 2 s of patience.
    let endpoint = Endpoint::new(
        "127.0.0.1",
        port,
        TlsMode::Plain,
        None,
        Duration::from_secs(4),
    )
    .unwrap();
    let pool = Pool::new(
        endpoint,
        PoolConfig {
            max_connections: 3,
            pipeline_depth: 2,
            idle_timeout: Duration::from_secs(60),
            min_connections: 0,
        },
        Arc::clone(&downloads),
    )
    .unwrap();
    // No backup provider: failing over would fail the hedge.
    let client = Arc::new(Client::new([Provider {
        pool,
        ..provider(port, 0, Some("primary"), &downloads)
    }]));

    let held = tokio::spawn({
        let client = Arc::clone(&client);
        let id = id0.clone();
        async move { client.body(&id, Workload::Stream, None).await }
    });
    let first_id = tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            if let Some(conn) = client.stats()[0].connections.first()
                && conn.requests == 1
            {
                return conn.id;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("first request should be in flight");
    let recovering = tokio::spawn({
        let client = Arc::clone(&client);
        let id = id1.clone();
        async move { client.body(&id, Workload::Stream, None).await }
    });
    // Wait until both sockets are suspected stalled (STALL_SUSPECT_AGE is 500 ms).
    tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            let conns = &client.stats()[0].connections;
            if conns.len() == 2
                && conns.iter().all(|c| {
                    c.requests == 1
                        && c.phase == Phase::Reply
                        && c.elapsed >= Duration::from_millis(550)
                })
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("both connections should become suspected stalled");

    // The hedge dials the spare slot itself. The second socket recovers during that
    // wait, so the hedge takes it instead of failing over to a missing backup.
    let body = tokio::time::timeout(
        Duration::from_secs(3),
        client.provider_hedge_with(&id0, None, None, None, Some(first_id)),
    )
    .await
    .expect("hedge should finish once its own dial times out")
    .expect("hedge should take the recovered socket");
    assert_eq!(body.data.as_ref(), &corpus.data[..ARTICLE_SIZE]);
    let recovered = recovering.await.unwrap().unwrap();
    assert_eq!(recovered.data.as_ref(), &corpus.data[ARTICLE_SIZE..]);

    held.abort();
    server.abort();
}

#[tokio::test]
async fn provider_hedge_with_skips_stalled_alternative_and_cascades_to_backup() {
    use tokio::io::AsyncReadExt;

    let corpus = Corpus::generate(1025, 2, ARTICLE_SIZE);
    let id0 = corpus.articles[0].message_id.clone();
    let id1 = corpus.articles[1].message_id.clone();

    let primary_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let primary_port = primary_listener.local_addr().unwrap().port();
    let primary_task = tokio::spawn(async move {
        let mut tasks = Vec::new();
        for _ in 0..2 {
            let (mut stream, _) = primary_listener.accept().await.unwrap();
            tasks.push(tokio::spawn(async move {
                stream.write_all(b"200 ready\r\n").await.unwrap();
                let mut buf = [0u8; 256];
                let _ = stream.read(&mut buf).await;
                tokio::time::sleep(Duration::from_secs(5)).await;
            }));
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
        drop(tasks);
    });

    let backup = LoopbackServer::start(corpus.articles.clone())
        .await
        .unwrap();
    let downloads = Downloads::new(8);
    let primary_endpoint = Endpoint::new(
        "127.0.0.1",
        primary_port,
        TlsMode::Plain,
        None,
        Duration::from_secs(4),
    )
    .unwrap();
    let primary_pool = Pool::new(
        primary_endpoint,
        PoolConfig {
            max_connections: 2,
            pipeline_depth: 2,
            idle_timeout: Duration::from_secs(60),
            min_connections: 0,
        },
        Arc::clone(&downloads),
    )
    .unwrap();
    let client = Arc::new(Client::new([
        Provider {
            pool: primary_pool,
            ..provider(primary_port, 0, Some("primary"), &downloads)
        },
        provider(backup.addr().port(), 1, Some("backup"), &downloads),
    ]));

    let slow0 = tokio::spawn({
        let client = Arc::clone(&client);
        let id = id0.clone();
        async move { client.body(&id, Workload::Stream, None).await }
    });
    let slow1 = tokio::spawn({
        let client = Arc::clone(&client);
        let id = id1.clone();
        async move { client.body(&id, Workload::Stream, None).await }
    });

    // Wait until both live primary sockets are stuck in Reply past STALL_SUSPECT_AGE (500 ms).
    let first_id = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let conns = &client.stats()[0].connections;
            if conns.len() == 2
                && conns.iter().all(|c| {
                    c.requests == 1
                        && c.phase == Phase::Reply
                        && c.elapsed >= Duration::from_millis(550)
                })
            {
                return conns[0].id;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("both primary connections should become suspected stalled");

    // Excluding the first socket while the second is also suspected stalled must cascade
    // to backup instead of pipelining onto the second stalled socket. The bound is below
    // the primary's 4 s reply timeout, so a hedge that queued behind a stalled socket and
    // reached the backup only after the primary gave up fails here.
    let body = tokio::time::timeout(
        Duration::from_secs(2),
        client.provider_hedge_with(&id0, None, None, None, Some(first_id)),
    )
    .await
    .expect("hedge should fail over promptly, not after the stalled sockets time out")
    .expect("hedge should cascade to backup when every alternative is stalled");
    assert_eq!(body.data.as_ref(), &corpus.data[..ARTICLE_SIZE]);
    let conns = &client.stats()[0].connections;
    assert_eq!(conns.len(), 2, "both stalled primary sockets stay open");
    assert!(
        conns.iter().all(|c| c.requests == 1),
        "stalled alternative socket must not receive the hedge request"
    );
    assert_eq!(client.stats()[0].trips, 0);

    slow0.abort();
    slow1.abort();
    primary_task.abort();
}

#[tokio::test]
async fn backup_provider_does_not_inflate_primary_large_article_load() {
    let max_connections = 4;
    let pipeline_depth = 4;
    let article_size = 4_000_000;
    let large = Corpus::generate(1025, 1, article_size);
    let ids: Vec<_> = (0..12)
        .map(|index| format!("large-{index}@loopback"))
        .collect();
    let articles: Vec<_> = ids
        .iter()
        .map(|id| {
            let mut article = large.articles[0].clone();
            article.message_id.clone_from(id);
            article
        })
        .collect();
    let impairment = Impairment {
        bandwidth: Some(4_000_000),
        ..Impairment::default()
    };
    let primary = LoopbackServer::start_impaired(articles.clone(), impairment)
        .await
        .unwrap();
    let backup = LoopbackServer::start_impaired(articles, impairment)
        .await
        .unwrap();

    // Even with a summed shared Downloads, P0 must stay capped at its own weighted
    // capacity (4 * 4 = 16 -> 4 articles of weight 4 = max_connections).
    let downloads = Downloads::new(2 * max_connections * pipeline_depth);
    let make = |port, priority, key: &str| {
        let endpoint = Endpoint::new(
            "127.0.0.1",
            port,
            TlsMode::Plain,
            None,
            Duration::from_secs(10),
        )
        .unwrap();
        let config = PoolConfig {
            max_connections,
            pipeline_depth,
            idle_timeout: Duration::from_secs(5),
            min_connections: 0,
        };
        Provider {
            pool: Pool::new(endpoint, config, Arc::clone(&downloads)).unwrap(),
            key: key.to_owned(),
            name: key.to_owned(),
            priority,
            backbone: None,
        }
    };
    let client = Arc::new(Client::new([
        make(primary.addr().port(), 0, "p0"),
        make(backup.addr().port(), 1, "p1"),
    ]));

    let mut tasks = tokio::task::JoinSet::new();
    for id in &ids {
        let (client, id) = (Arc::clone(&client), id.clone());
        tasks.spawn(async move {
            let probe = Probe {
                trace: None,
                wait: None,
                watch: None,
                segment: 0,
                hedge: false,
                size: u32::try_from(article_size).unwrap(),
                held: None,
            };
            client
                .body(&id, Workload::Stream, Some(&probe))
                .await
                .map(drop)
        });
    }

    let mut peak_busy = 0;
    for _ in 0..40 {
        let busy = client.stats()[0].busy;
        peak_busy = peak_busy.max(busy);
        assert!(
            busy <= max_connections,
            "primary P0 over-admitted {busy} > {max_connections} large articles"
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert!(peak_busy >= 1, "requests ran on primary P0");

    tokio::time::timeout(Duration::from_secs(15), async {
        while let Some(task) = tasks.join_next().await {
            task.unwrap().unwrap();
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn saturated_background_imports_keep_headroom_for_playback() {
    let max_connections = 4;
    let pipeline_depth = 2;
    let large = Corpus::generate(1025, 1, 4_000_000);
    let small = Corpus::generate(1025, 1, ARTICLE_SIZE);
    let ids: Vec<_> = (0..max_connections * pipeline_depth)
        .map(|index| format!("sat-bg-{index}@loopback"))
        .collect();
    let mut articles = vec![small.articles[0].clone()];
    for id in &ids {
        let mut article = large.articles[0].clone();
        article.message_id.clone_from(id);
        articles.push(article);
    }
    let impairment = Impairment {
        bandwidth: Some(2_000_000),
        ..Impairment::default()
    };
    let server = LoopbackServer::start_impaired(articles, impairment)
        .await
        .unwrap();
    let port = server.addr().port();
    let downloads = Downloads::new(max_connections * pipeline_depth);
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
        pipeline_depth,
        idle_timeout: Duration::from_secs(5),
        min_connections: 0,
    };
    let client = Arc::new(Client::new([Provider {
        pool: Pool::new(endpoint, config, Arc::clone(&downloads)).unwrap(),
        ..provider(port, 0, None, &downloads)
    }]));

    let mut busy = tokio::task::JoinSet::new();
    for id in &ids {
        let (client, id) = (Arc::clone(&client), id.clone());
        busy.spawn(async move { client.body(&id, Workload::Queue, None).await.map(drop) });
    }
    let expected_bg = (max_connections - 1) * pipeline_depth;
    tokio::time::timeout(Duration::from_millis(600), async {
        while client.stats()[0].busy < expected_bg {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(client.stats()[0].busy, expected_bg);
    assert_eq!(client.stats()[0].connections.len(), max_connections - 1);

    let started = std::time::Instant::now();
    let received = body(&client, &small.articles[0].message_id).await.unwrap();
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_millis(600),
        "playback blocked behind saturated background imports: {elapsed:?}"
    );
    assert_eq!(received.data, small.data);

    tokio::time::timeout(Duration::from_secs(15), async {
        while let Some(task) = busy.join_next().await {
            task.unwrap().unwrap();
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn active_level_permits_ignore_idle_backup_and_separate_headroom() {
    let corpus = Corpus::generate(1025, 6, 4_000_000);
    let impairment = Impairment {
        bandwidth: Some(4_000_000),
        ..Impairment::default()
    };
    let primary = LoopbackServer::start_impaired(corpus.articles.clone(), impairment)
        .await
        .unwrap();
    let backup = LoopbackServer::start_impaired(corpus.articles.clone(), impairment)
        .await
        .unwrap();
    let make = |port, priority, key: &str| {
        let endpoint = Endpoint::new(
            "127.0.0.1",
            port,
            TlsMode::Plain,
            None,
            Duration::from_secs(5),
        )
        .unwrap();
        let config = PoolConfig {
            max_connections: 4,
            pipeline_depth: 2,
            idle_timeout: Duration::from_secs(5),
            min_connections: 0,
        };
        Provider {
            pool: Pool::with_own_downloads(endpoint, config).unwrap(),
            key: key.to_owned(),
            name: key.to_owned(),
            priority,
            backbone: None,
        }
    };
    let client = Arc::new(Client::new([
        make(primary.addr().port(), 0, "p0"),
        make(backup.addr().port(), 1, "p1"),
    ]));

    // Active priority level is P0 (4c * 2d = 8 total, 6 background), not P0 + P1 (16).
    assert_eq!(client.total_permits(), Some(8));
    assert_eq!(client.free_permits(), Some(8));
    assert_eq!(client.background_total_permits(), Some(6));
    assert_eq!(client.background_free_permits(), Some(6));

    let mut tasks = tokio::task::JoinSet::new();
    for article in &corpus.articles {
        let (client, id) = (Arc::clone(&client), article.message_id.clone());
        tasks.spawn(async move { client.body(&id, Workload::Queue, None).await.map(drop) });
    }
    tokio::time::timeout(Duration::from_millis(600), async {
        while client.background_free_permits() != Some(0) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(client.free_permits(), Some(2), "2 headroom slots stay free");
    assert_eq!(
        client.background_free_permits(),
        Some(0),
        "background sees 0 free slots while saturated"
    );

    tokio::time::timeout(Duration::from_secs(15), async {
        while let Some(task) = tasks.join_next().await {
            task.unwrap().unwrap();
        }
    })
    .await
    .unwrap();
    assert_eq!(client.free_permits(), Some(8));
    assert_eq!(client.background_free_permits(), Some(6));
}

#[tokio::test]
async fn unusable_equal_priority_peer_is_excluded_from_active_permit_counts() {
    let primary_a = LoopbackServer::start([]).await.unwrap();
    let primary_b = LoopbackServer::start([]).await.unwrap();
    let usage_a = Arc::new(Usage::default());
    let usage_b = Arc::new(Usage::default());
    usage_b.set_cap(Some(1));
    usage_b.set_used(1);

    let make = |port, key: &str, usage: Arc<Usage>| {
        let endpoint = Endpoint::new(
            "127.0.0.1",
            port,
            TlsMode::Plain,
            None,
            Duration::from_secs(5),
        )
        .unwrap()
        .with_usage(usage);
        let config = PoolConfig {
            max_connections: 4,
            pipeline_depth: 2,
            idle_timeout: Duration::from_secs(5),
            min_connections: 0,
        };
        Provider {
            pool: Pool::with_own_downloads(endpoint, config).unwrap(),
            key: key.to_owned(),
            name: key.to_owned(),
            priority: 0,
            backbone: None,
        }
    };
    let client = Client::new([
        make(primary_a.addr().port(), "p0a", Arc::clone(&usage_a)),
        make(primary_b.addr().port(), "p0b", usage_b),
    ]);

    // Only p0a is usable (4c * 2d = 8 total, 6 background); exhausted p0b is excluded.
    assert_eq!(client.total_permits(), Some(8));
    assert_eq!(client.free_permits(), Some(8));
    assert_eq!(client.background_total_permits(), Some(6));
    assert_eq!(client.background_free_permits(), Some(6));

    // When every provider on the level is exhausted, usable permits drop to 0.
    usage_a.set_cap(Some(1));
    usage_a.set_used(1);
    assert_eq!(client.total_permits(), Some(0));
    assert_eq!(client.free_permits(), Some(0));
    assert_eq!(client.background_total_permits(), Some(0));
    assert_eq!(client.background_free_permits(), Some(0));
}

#[tokio::test]
async fn shared_budget_permit_counts_are_bounded_by_active_pool_admission() {
    let primary = LoopbackServer::start([]).await.unwrap();
    let backup = LoopbackServer::start([]).await.unwrap();
    let shared = Downloads::new(32);
    let make = |port, priority, key: &str| {
        let endpoint = Endpoint::new(
            "127.0.0.1",
            port,
            TlsMode::Plain,
            None,
            Duration::from_secs(5),
        )
        .unwrap();
        let config = PoolConfig {
            max_connections: 4,
            pipeline_depth: 4,
            idle_timeout: Duration::from_secs(5),
            min_connections: 0,
        };
        Provider {
            pool: Pool::new(endpoint, config, Arc::clone(&shared)).unwrap(),
            key: key.to_owned(),
            name: key.to_owned(),
            priority,
            backbone: None,
        }
    };
    let client = Client::new([
        make(primary.addr().port(), 0, "p0"),
        make(backup.addr().port(), 1, "p1"),
    ]);

    // Primary P0's own admission is 4c * 4d = 16 (12 background), not the 32 shared cap.
    assert_eq!(client.total_permits(), Some(16));
    assert_eq!(client.free_permits(), Some(16));
    assert_eq!(client.background_total_permits(), Some(12));
    assert_eq!(client.background_free_permits(), Some(12));
}

#[tokio::test]
async fn shared_budget_caps_apply_per_budget_group_on_active_level() {
    let s1 = LoopbackServer::start([]).await.unwrap();
    let s2 = LoopbackServer::start([]).await.unwrap();
    let s3 = LoopbackServer::start([]).await.unwrap();
    let tight = Downloads::new(4);
    let wide = Downloads::new(32);
    let make = |port, key: &str, downloads: &Arc<Downloads>| {
        let endpoint = Endpoint::new(
            "127.0.0.1",
            port,
            TlsMode::Plain,
            None,
            Duration::from_secs(5),
        )
        .unwrap();
        let config = PoolConfig {
            max_connections: 2,
            pipeline_depth: 2,
            idle_timeout: Duration::from_secs(5),
            min_connections: 0,
        };
        Provider {
            pool: Pool::new(endpoint, config, Arc::clone(downloads)).unwrap(),
            key: key.to_owned(),
            name: key.to_owned(),
            priority: 0,
            backbone: None,
        }
    };
    let client = Client::new([
        make(s1.addr().port(), "p0a", &tight),
        make(s2.addr().port(), "p0b", &tight),
        make(s3.addr().port(), "p0c", &wide),
    ]);

    // p0a + p0b share a 4-slot cap (min(8, 4) = 4), plus p0c's 4-slot pool = 8, not 12.
    assert_eq!(client.total_permits(), Some(8));
    assert_eq!(client.free_permits(), Some(8));
    assert_eq!(client.background_total_permits(), Some(8));
    assert_eq!(client.background_free_permits(), Some(8));
}

#[tokio::test]
async fn retired_idle_backup_budget_stays_tracked_for_in_flight_cascade() {
    let corpus = Corpus::generate(1025, 1, ARTICLE_SIZE);
    let id = corpus.articles[0].message_id.clone();
    // Old primary lacks the article; old backup has it.
    let old_primary = LoopbackServer::start([]).await.unwrap();
    let old_backup = LoopbackServer::start(corpus.articles.clone())
        .await
        .unwrap();
    let replacement = LoopbackServer::start([]).await.unwrap();
    let (p0_arrived, p0_release) = old_primary.hold_article(&id);
    let (p1_arrived, p1_release) = old_backup.hold_article(&id);

    let make = |port, priority, key: &str| {
        let endpoint = Endpoint::new(
            "127.0.0.1",
            port,
            TlsMode::Plain,
            None,
            Duration::from_secs(5),
        )
        .unwrap();
        let config = PoolConfig {
            max_connections: 2,
            pipeline_depth: 2,
            idle_timeout: Duration::from_secs(5),
            min_connections: 0,
        };
        Provider {
            pool: Pool::with_own_downloads(endpoint, config).unwrap(),
            key: key.to_owned(),
            name: key.to_owned(),
            priority,
            backbone: None,
        }
    };
    let client = Arc::new(Client::new([
        make(old_primary.addr().port(), 0, "p0"),
        make(old_backup.addr().port(), 1, "p1"),
    ]));
    let fetch = tokio::spawn({
        let (client, id) = (Arc::clone(&client), id.clone());
        async move { body(&client, &id).await.map(drop) }
    });
    tokio::time::timeout(Duration::from_secs(2), p0_arrived)
        .await
        .expect("old P0 received the request")
        .unwrap();

    // Replace providers while the in-flight request is still on old P0 (old P1 is idle).
    client.replace([make(replacement.addr().port(), 0, "p2")]);
    assert_eq!(
        client.total_permits(),
        None,
        "old P0 still holds a slot; checking must not evict live idle old P1"
    );

    // Old P0 misses and the request cascades to old P1.
    p0_release.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(2), p1_arrived)
        .await
        .expect("old P1 received the cascaded request")
        .unwrap();
    assert_eq!(
        client.total_permits(),
        None,
        "old P1 now holds the cascaded slot, so totals remain unknown until it finishes"
    );

    p1_release.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(2), fetch)
        .await
        .expect("cascaded request finished")
        .unwrap()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while client.total_permits() != Some(4) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("new totals appear once the cascaded request finishes");
}

#[tokio::test]
async fn import_checks_share_one_fifo_across_replacements_and_cancellation() {
    use std::task::{Context, Waker};

    let mut cx = Context::from_waker(Waker::noop());
    let pools = |limit| {
        let shared = Downloads::new(limit);
        [
            provider(1, 0, None, &shared),
            provider(2, 0, None, &shared),
            provider(3, 1, None, &Downloads::new(4)),
        ]
    };
    let client = Client::new(pools(1));
    let a = client.begin_import_checks();
    let b = client.begin_import_checks();
    let mut first = Box::pin(a.acquire());
    let std::task::Poll::Ready(held) = first.as_mut().poll(&mut cx) else {
        panic!("one slot should be available");
    };
    let mut next = Box::pin(b.acquire());
    let mut last = Box::pin(a.acquire());
    assert!(next.as_mut().poll(&mut cx).is_pending());
    assert!(last.as_mut().poll(&mut cx).is_pending());

    // Growth must grant the first waiter without waiting for an old slot.
    client.replace(pools(2));
    assert!(last.as_mut().poll(&mut cx).is_pending());
    let std::task::Poll::Ready(second) = next.as_mut().poll(&mut cx) else {
        panic!("replacement did not wake the first waiter");
    };
    client.replace(pools(1));
    drop(held);
    assert!(last.as_mut().poll(&mut cx).is_pending());
    drop(last);
    let mut waiting = Box::pin(b.acquire());
    assert!(waiting.as_mut().poll(&mut cx).is_pending());
    drop(second);
    // Cancel after the grant but before the waiter consumes it.
    drop(waiting);
    client.retire([]);
    let mut recovery = Box::pin(a.acquire());
    assert!(recovery.as_mut().poll(&mut cx).is_ready());
}

#[tokio::test]
async fn playback_keeps_configured_peer_order_under_uneven_background_stat_load() {
    let corpus = Corpus::generate(1025, 8, ARTICLE_SIZE);
    let a = LoopbackServer::start(corpus.articles.clone())
        .await
        .unwrap();
    let b = LoopbackServer::start(corpus.articles.clone())
        .await
        .unwrap();
    let make = |key: &str, port: u16| {
        let endpoint = Endpoint::new(
            "127.0.0.1",
            port,
            TlsMode::Plain,
            None,
            Duration::from_secs(5),
        )
        .unwrap();
        let config = PoolConfig {
            max_connections: 4,
            pipeline_depth: 4,
            idle_timeout: Duration::from_secs(60),
            min_connections: 0,
        };
        Provider {
            pool: Pool::with_own_downloads(endpoint, config).unwrap(),
            priority: 0,
            key: key.into(),
            name: key.into(),
            backbone: None,
        }
    };
    let client = Arc::new(Client::new([
        make("a", a.addr().port()),
        make("b", b.addr().port()),
    ]));
    client.prewarm(8).await;

    // Three held background STATs put 2 on `a` and 1 on `b`, leaving warm idle sockets on both.
    let (a0_arrived, a0_release) = a.hold_stat(&corpus.articles[0].message_id);
    let (b1_arrived, b1_release) = b.hold_stat(&corpus.articles[1].message_id);
    let (a2_arrived, a2_release) = a.hold_stat(&corpus.articles[2].message_id);
    let stat0 = {
        let client = Arc::clone(&client);
        let id = corpus.articles[0].message_id.clone();
        tokio::spawn(async move { client.stat(&id, Workload::Queue, None).await })
    };
    tokio::time::timeout(Duration::from_secs(2), a0_arrived)
        .await
        .expect("first STAT should land on a")
        .unwrap();
    let stat1 = {
        let client = Arc::clone(&client);
        let id = corpus.articles[1].message_id.clone();
        tokio::spawn(async move { client.stat(&id, Workload::Queue, None).await })
    };
    tokio::time::timeout(Duration::from_secs(2), b1_arrived)
        .await
        .expect("second STAT should balance to b")
        .unwrap();
    let stat2 = {
        let client = Arc::clone(&client);
        let id = corpus.articles[2].message_id.clone();
        tokio::spawn(async move { client.stat(&id, Workload::Queue, None).await })
    };
    tokio::time::timeout(Duration::from_secs(2), a2_arrived)
        .await
        .expect("third STAT should land on a")
        .unwrap();

    // Even with `a` carrying more background STAT load, playback still starts on `a`.
    let (s3_arrived, s3_release) = a.hold_article(&corpus.articles[3].message_id);
    let stream0 = {
        let client = Arc::clone(&client);
        let id = corpus.articles[3].message_id.clone();
        tokio::spawn(async move { client.body(&id, Workload::Stream, None).await })
    };
    tokio::time::timeout(Duration::from_secs(2), s3_arrived)
        .await
        .expect("first playback read should pick configured-first ready peer a")
        .unwrap();

    // A second concurrent playback read spreads to `b` via stream load.
    client
        .body(&corpus.articles[4].message_id, Workload::Stream, None)
        .await
        .unwrap();
    assert_eq!(a.body_commands(), 1);
    assert_eq!(b.body_commands(), 1);

    // Once `stream0` finishes, stream load returns to zero and playback picks `a` again.
    let _ = s3_release.send(());
    stream0.await.unwrap().unwrap();
    client
        .body(&corpus.articles[5].message_id, Workload::Stream, None)
        .await
        .unwrap();
    assert_eq!(a.body_commands(), 2);
    assert_eq!(b.body_commands(), 1);

    // Background work still balances by total load (`b` has 1 busy vs `a`'s 2).
    let stats_before_a = a.stat_commands();
    let stats_before_b = b.stat_commands();
    client
        .stat(&corpus.articles[6].message_id, Workload::Queue, None)
        .await
        .unwrap();
    assert_eq!(a.stat_commands(), stats_before_a);
    assert_eq!(b.stat_commands(), stats_before_b + 1);

    let _ = a0_release.send(());
    let _ = b1_release.send(());
    let _ = a2_release.send(());
    stat0.await.unwrap().unwrap();
    stat1.await.unwrap().unwrap();
    stat2.await.unwrap().unwrap();
}

#[tokio::test]
async fn playback_avoids_background_saturated_peer_when_same_priority_peer_is_ready() {
    let corpus = Corpus::generate(1025, 6, ARTICLE_SIZE);
    let a = LoopbackServer::start(corpus.articles.clone())
        .await
        .unwrap();
    let b = LoopbackServer::start(corpus.articles.clone())
        .await
        .unwrap();
    let make = |key: &str, port: u16| {
        let endpoint = Endpoint::new(
            "127.0.0.1",
            port,
            TlsMode::Plain,
            None,
            Duration::from_secs(5),
        )
        .unwrap();
        let config = PoolConfig {
            max_connections: 2,
            pipeline_depth: 2,
            idle_timeout: Duration::from_secs(60),
            min_connections: 0,
        };
        Provider {
            pool: Pool::with_own_downloads(endpoint, config).unwrap(),
            priority: 0,
            key: key.into(),
            name: key.into(),
            backbone: None,
        }
    };
    let client = Arc::new(Client::new([
        make("a", a.addr().port()),
        make("b", b.addr().port()),
    ]));
    client.prewarm(4).await;

    // Two STATs fill both sockets of `a` (saturated); one STAT leaves an idle socket on `b`.
    let (a0_arrived, a0_release) = a.hold_stat(&corpus.articles[0].message_id);
    let (b1_arrived, b1_release) = b.hold_stat(&corpus.articles[1].message_id);
    let (a2_arrived, a2_release) = a.hold_stat(&corpus.articles[2].message_id);
    let stat0 = {
        let client = Arc::clone(&client);
        let id = corpus.articles[0].message_id.clone();
        tokio::spawn(async move { client.stat(&id, Workload::Queue, None).await })
    };
    tokio::time::timeout(Duration::from_secs(2), a0_arrived)
        .await
        .unwrap()
        .unwrap();
    let stat1 = {
        let client = Arc::clone(&client);
        let id = corpus.articles[1].message_id.clone();
        tokio::spawn(async move { client.stat(&id, Workload::Queue, None).await })
    };
    tokio::time::timeout(Duration::from_secs(2), b1_arrived)
        .await
        .unwrap()
        .unwrap();
    let stat2 = {
        let client = Arc::clone(&client);
        let id = corpus.articles[2].message_id.clone();
        tokio::spawn(async move { client.stat(&id, Workload::Queue, None).await })
    };
    tokio::time::timeout(Duration::from_secs(2), a2_arrived)
        .await
        .unwrap()
        .unwrap();

    // `a` has no idle or spare socket, so `can_hedge` and playback pick ready peer `b`.
    assert!(client.can_hedge(u32::try_from(ARTICLE_SIZE).unwrap()));
    client
        .body(&corpus.articles[3].message_id, Workload::Stream, None)
        .await
        .unwrap();
    assert_eq!(a.body_commands(), 0);
    assert_eq!(b.body_commands(), 1);

    // Cancelling an in-flight stream request on `b` still drains and clears stream load.
    let (b4_arrived, b4_release) = b.hold_article(&corpus.articles[4].message_id);
    let cancelled = {
        let client = Arc::clone(&client);
        let id = corpus.articles[4].message_id.clone();
        tokio::spawn(async move { client.body(&id, Workload::Stream, None).await })
    };
    tokio::time::timeout(Duration::from_secs(2), b4_arrived)
        .await
        .unwrap()
        .unwrap();
    cancelled.abort();
    let _ = b4_release.send(());
    let _ = a0_release.send(());
    let _ = b1_release.send(());
    let _ = a2_release.send(());
    stat0.await.unwrap().unwrap();
    stat1.await.unwrap().unwrap();
    stat2.await.unwrap().unwrap();
    // Wait until the drained reply finishes and releases its ticket.
    tokio::time::timeout(Duration::from_secs(2), async {
        while client.connections().1 < 4 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    client
        .body(&corpus.articles[5].message_id, Workload::Stream, None)
        .await
        .unwrap();
    assert_eq!(a.body_commands(), 1);
}

#[tokio::test]
async fn retire_keeps_shared_connection_limit_across_warm_and_lowering_limit() {
    let corpus = Corpus::generate(1025, 6, ARTICLE_SIZE);
    let server = LoopbackServer::start_limited(corpus.articles.clone(), 2)
        .await
        .unwrap();
    let make = |max_connections, min_connections| {
        let endpoint = Endpoint::new(
            "127.0.0.1",
            server.addr().port(),
            TlsMode::Plain,
            Some(Credentials {
                username: "u".to_owned(),
                password: "p".to_owned(),
            }),
            Duration::from_secs(5),
        )
        .unwrap();
        let config = PoolConfig {
            max_connections,
            pipeline_depth: 1,
            idle_timeout: Duration::from_secs(5),
            min_connections,
        };
        Provider {
            pool: Pool::with_own_downloads(endpoint, config).unwrap(),
            key: "primary".to_owned(),
            name: "primary".to_owned(),
            priority: 0,
            backbone: None,
        }
    };
    let client = Arc::new(Client::new([make(2, 2)]));

    // Phase 1: keep limit at 2 with warm floor 2; warm() opens nothing and a 3rd request
    // waits on the new pool instead of hitting 502 or failing with Unavailable.
    let (a0, r0) = server.hold_article(&corpus.articles[0].message_id);
    let (a1, r1) = server.hold_article(&corpus.articles[1].message_id);
    let f0 = tokio::spawn({
        let (client, id) = (Arc::clone(&client), corpus.articles[0].message_id.clone());
        async move { body(&client, &id).await.map(drop) }
    });
    let f1 = tokio::spawn({
        let (client, id) = (Arc::clone(&client), corpus.articles[1].message_id.clone());
        async move { body(&client, &id).await.map(drop) }
    });
    tokio::time::timeout(Duration::from_secs(2), a0)
        .await
        .unwrap()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), a1)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(server.open_connections(), 2);

    client.retire([make(2, 2)]);
    client.warm().await;
    assert_eq!(server.peak_connections(), 2);
    assert_eq!(client.stats()[0].connect_failures, 0);
    assert!(client.stats()[0].paused.is_none());

    let f2 = tokio::spawn({
        let (client, id) = (Arc::clone(&client), corpus.articles[2].message_id.clone());
        async move { body(&client, &id).await.map(drop) }
    });
    tokio::time::timeout(Duration::from_secs(2), async {
        while client.free_permits() != Some(1) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("third request entered the new pool and is waiting for a slot");
    assert!(!f2.is_finished(), "waiting for old slot, not Unavailable");
    assert_eq!(server.peak_connections(), 2);

    r0.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(2), f0)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), f2)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    r1.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(2), f1)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    // Wait for Phase-1 retired sockets to finish QUIT and release their client-side slots
    // by driving warm_after_retire() until the new pool reaches its full warm floor (2).
    tokio::time::timeout(Duration::from_secs(2), client.warm_after_retire())
        .await
        .expect("new pool warmed to full floor after retired sockets closed");
    assert_eq!(client.stats()[0].live, 2);
    assert_eq!(server.peak_connections(), 2);
    assert_eq!(client.stats()[0].connect_failures, 0);
    assert!(client.stats()[0].paused.is_none());

    // Phase 2: lower max_connections from 2 to 1 while both connections are held.
    // Releasing only one old BODY leaves 1 old socket open, so the new pool (cap 1)
    // must still not open a socket until the second old BODY finishes too.
    let (a3, r3) = server.hold_article(&corpus.articles[3].message_id);
    let (a4, r4) = server.hold_article(&corpus.articles[4].message_id);
    let f3 = tokio::spawn({
        let (client, id) = (Arc::clone(&client), corpus.articles[3].message_id.clone());
        async move { body(&client, &id).await.map(drop) }
    });
    let f4 = tokio::spawn({
        let (client, id) = (Arc::clone(&client), corpus.articles[4].message_id.clone());
        async move { body(&client, &id).await.map(drop) }
    });
    tokio::time::timeout(Duration::from_secs(2), a3)
        .await
        .unwrap()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), a4)
        .await
        .unwrap()
        .unwrap();

    client.retire([make(1, 1)]);
    client.warm().await;
    let f5 = tokio::spawn({
        let (client, id) = (Arc::clone(&client), corpus.articles[5].message_id.clone());
        async move { body(&client, &id).await.map(drop) }
    });
    tokio::time::timeout(Duration::from_secs(2), async {
        while client.free_permits() != Some(0) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("f5 claimed the single permit of the lowered pool");

    let logins_before = server.logins();
    assert!(logins_before >= 4, "credentials must record logins");
    r3.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(2), f3)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while server.open_connections() != 1 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("first retired socket closed");
    // Actively invoke warm() (cap 1, warm floor 1) while 1 old socket still holds the
    // provider's lone slot: it must synchronously decline to dial, and f5 must stay parked.
    client.warm().await;
    assert!(
        !f5.is_finished(),
        "new pool (cap 1) must stay blocked while 1 old socket is still open"
    );
    assert_eq!(server.open_connections(), 1);
    assert_eq!(server.logins(), logins_before);

    r4.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(2), f4)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), f5)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(server.logins(), logins_before + 1);
    assert_eq!(server.peak_connections(), 2);
    assert_eq!(client.stats()[0].connect_failures, 0);
    assert!(client.stats()[0].paused.is_none());
}

#[tokio::test]
async fn queued_request_follows_multiple_rapid_retires_without_exceeding_limit() {
    let corpus = Corpus::generate(1025, 3, ARTICLE_SIZE);
    let server = LoopbackServer::start_limited(corpus.articles.clone(), 2)
        .await
        .unwrap();
    let make = || {
        let endpoint = Endpoint::new(
            "127.0.0.1",
            server.addr().port(),
            TlsMode::Plain,
            None,
            Duration::from_secs(5),
        )
        .unwrap();
        let config = PoolConfig {
            max_connections: 2,
            pipeline_depth: 1,
            idle_timeout: Duration::from_secs(5),
            min_connections: 2,
        };
        Provider {
            pool: Pool::with_own_downloads(endpoint, config).unwrap(),
            key: "primary".to_owned(),
            name: "primary".to_owned(),
            priority: 0,
            backbone: None,
        }
    };
    let client = Arc::new(Client::new([make()]));
    let (a0, r0) = server.hold_article(&corpus.articles[0].message_id);
    let (a1, r1) = server.hold_article(&corpus.articles[1].message_id);
    let f0 = tokio::spawn({
        let (client, id) = (Arc::clone(&client), corpus.articles[0].message_id.clone());
        async move { body(&client, &id).await.map(drop) }
    });
    let f1 = tokio::spawn({
        let (client, id) = (Arc::clone(&client), corpus.articles[1].message_id.clone());
        async move { body(&client, &id).await.map(drop) }
    });
    tokio::time::timeout(Duration::from_secs(2), a0)
        .await
        .unwrap()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), a1)
        .await
        .unwrap()
        .unwrap();

    // Queue a 3rd request on generation 0 (admission is full at 2/2).
    let tracker = Arc::new(SlotTracker::default());
    let f2 = tokio::spawn({
        let (client, id, tracker) = (
            Arc::clone(&client),
            corpus.articles[2].message_id.clone(),
            Arc::clone(&tracker),
        );
        async move {
            let probe = Probe {
                trace: None,
                wait: None,
                watch: None,
                segment: 0,
                hedge: false,
                size: 0,
                held: Some(tracker),
            };
            client
                .body(&id, Workload::Queue, Some(&probe))
                .await
                .map(drop)
        }
    });
    tokio::time::timeout(Duration::from_secs(2), async {
        while tracker.active_providers() != [0] {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("f2 queued in generation 0 admission");
    assert_eq!(tracker.total_held(), 0);

    // Synchronize f2 into each of 3 successive generations before retiring it again, so
    // the request truly traverses 3 retires (failing any single-move limit).
    for _ in 0..3 {
        client.retire([make()]);
        client.warm().await;
        tokio::time::timeout(Duration::from_secs(2), async {
            while client.free_permits() != Some(1) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("f2 moved into the new generation and claimed a permit");
        assert_eq!(server.peak_connections(), 2);
        assert_eq!(client.stats()[0].connect_failures, 0);
    }

    r0.send(()).unwrap();
    r1.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(2), f0)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), f1)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), f2)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(server.peak_connections(), 2);
    assert_eq!(client.stats()[0].connect_failures, 0);
}

#[tokio::test]
async fn retire_preserves_priority_routing_defers_failed_stats_and_holds_slot_until_quit() {
    let corpus = Corpus::generate(1025, 3, ARTICLE_SIZE);
    let primary = LoopbackServer::start_limited(corpus.articles.clone(), 2)
        .await
        .unwrap();
    let backup = LoopbackServer::start_limited(corpus.articles.clone(), 2)
        .await
        .unwrap();
    let make = |port, priority, key: &str, max_connections| {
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
            pipeline_depth: 1,
            idle_timeout: Duration::from_secs(5),
            min_connections: 0,
        };
        Provider {
            pool: Pool::with_own_downloads(endpoint, config).unwrap(),
            key: key.to_owned(),
            name: key.to_owned(),
            priority,
            backbone: None,
        }
    };

    // 1. Saturated retiring primary must not spill ordinary reads to priority-1 backup.
    let client = Arc::new(Client::new([
        make(primary.addr().port(), 0, "p0", 2),
        make(backup.addr().port(), 1, "p1", 2),
    ]));
    let (a0, r0) = primary.hold_article(&corpus.articles[0].message_id);
    let (a1, r1) = primary.hold_article(&corpus.articles[1].message_id);
    let f0 = tokio::spawn({
        let (client, id) = (Arc::clone(&client), corpus.articles[0].message_id.clone());
        async move { body(&client, &id).await.map(drop) }
    });
    let f1 = tokio::spawn({
        let (client, id) = (Arc::clone(&client), corpus.articles[1].message_id.clone());
        async move { body(&client, &id).await.map(drop) }
    });
    tokio::time::timeout(Duration::from_secs(2), a0)
        .await
        .unwrap()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), a1)
        .await
        .unwrap()
        .unwrap();
    client.retire([
        make(primary.addr().port(), 0, "p0", 2),
        make(backup.addr().port(), 1, "p1", 2),
    ]);
    let f2 = tokio::spawn({
        let (client, id) = (Arc::clone(&client), corpus.articles[2].message_id.clone());
        async move { body(&client, &id).await.map(drop) }
    });
    tokio::time::timeout(Duration::from_secs(2), async {
        while client.free_permits() != Some(1) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(backup.body_commands(), 0);
    r0.send(()).unwrap();
    r1.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(2), f0)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), f1)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), f2)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(backup.body_commands(), 0);
    assert_eq!(primary.peak_connections(), 2);

    // 2. Corrupt copy on sole old A while a save retires old A and adds healthy backup B:
    //    no entry in the old snapshot returned `Retired`, yet `request` must still migrate
    //    to the new snapshot, succeed on B, and leave A's WorkloadStats::failed at 0.
    let mut corrupt_article = corpus.articles[0].clone();
    let at = corrupt_article
        .wire
        .windows(7)
        .position(|w| w == b"pcrc32=")
        .unwrap()
        + 7;
    corrupt_article.wire[at] = if corrupt_article.wire[at] == b'0' {
        b'1'
    } else {
        b'0'
    };
    let corrupt_primary = LoopbackServer::start([corrupt_article]).await.unwrap();
    let (ca, cr) = corrupt_primary.hold_article(&corpus.articles[0].message_id);
    let client = Arc::new(Client::new([make(
        corrupt_primary.addr().port(),
        0,
        "corrupt",
        2,
    )]));
    let migrated = tokio::spawn({
        let (client, id) = (Arc::clone(&client), corpus.articles[0].message_id.clone());
        async move { body(&client, &id).await.map(drop) }
    });
    tokio::time::timeout(Duration::from_secs(2), ca)
        .await
        .unwrap()
        .unwrap();
    client.retire([
        make(corrupt_primary.addr().port(), 0, "corrupt", 2),
        make(backup.addr().port(), 1, "backup", 2),
    ]);
    cr.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(2), migrated)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(
        client.stats()[0].workloads[0].failed,
        0,
        "migrated cascade that succeeded on new backup must not record a caller-visible failure"
    );

    // 3. A retired socket holding its slot until QUIT finishes blocks the new generation
    //    for the same provider key from opening a second connection past cap 1.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let quit_client = Arc::new(Client::new([make(port, 0, "scripted", 1)]));
    let warm_task = tokio::spawn({
        let client = Arc::clone(&quit_client);
        async move { client.prewarm(1).await }
    });
    let (stream, _) = tokio::time::timeout(Duration::from_secs(2), listener.accept())
        .await
        .unwrap()
        .unwrap();
    let mut first = BufReader::new(stream);
    first.get_mut().write_all(b"200 ready\r\n").await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), warm_task)
        .await
        .unwrap()
        .unwrap();

    quit_client.retire([make(port, 0, "scripted", 1)]);
    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(2), first.read_line(&mut line))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(line.trim_end(), "QUIT");

    let mut stat = Box::pin(quit_client.stat("a@test", Workload::Health, None));
    let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
    assert!(matches!(
        stat.as_mut().poll(&mut cx),
        std::task::Poll::Pending
    ));
    assert_eq!(
        quit_client.free_permits(),
        Some(0),
        "stat entered the new pool and reached the slot wait"
    );
    assert_eq!(quit_client.stats()[0].connecting, 0);
    tokio::select! {
        res = &mut stat => panic!("stat finished while retired socket held QUIT: {res:?}"),
        accepted = listener.accept() => {
            panic!("new pool connected before retired socket finished QUIT: {accepted:?}")
        }
        () = tokio::time::sleep(Duration::from_millis(50)) => {}
    }
    assert_eq!(quit_client.stats()[0].connecting, 0);
    first.get_mut().write_all(b"205 closing\r\n").await.unwrap();
    drop(first);

    let accept_and_answer = async {
        let (stream, _) = tokio::time::timeout(Duration::from_secs(2), listener.accept())
            .await
            .unwrap()
            .unwrap();
        let mut second = BufReader::new(stream);
        second.get_mut().write_all(b"200 ready\r\n").await.unwrap();
        let mut cmd = String::new();
        tokio::time::timeout(Duration::from_secs(2), second.read_line(&mut cmd))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(cmd.trim_end(), "STAT <a@test>");
        second
            .get_mut()
            .write_all(b"223 0 <a@test>\r\n")
            .await
            .unwrap();
    };
    let (stat_res, ()) = tokio::time::timeout(Duration::from_secs(2), async {
        tokio::join!(stat, accept_and_answer)
    })
    .await
    .unwrap();
    stat_res.unwrap();
}

#[tokio::test]
async fn manual_retry_waits_for_retired_slots_and_aborted_dials_release_capacity() {
    let corpus = Corpus::generate(1025, 2, ARTICLE_SIZE);
    let server = LoopbackServer::start_limited(corpus.articles.clone(), 1)
        .await
        .unwrap();
    let make = || {
        let endpoint = Endpoint::new(
            "127.0.0.1",
            server.addr().port(),
            TlsMode::Plain,
            None,
            Duration::from_secs(5),
        )
        .unwrap();
        let config = PoolConfig {
            max_connections: 1,
            pipeline_depth: 1,
            idle_timeout: Duration::from_secs(5),
            min_connections: 0,
        };
        Provider {
            pool: Pool::with_own_downloads(endpoint, config).unwrap(),
            key: "only".to_owned(),
            name: "only".to_owned(),
            priority: 0,
            backbone: None,
        }
    };
    // Retire while the sole slot is held on a scripted listener, then invoke manual retry.
    // Actively observe the listener while the retired socket stays open: retry must wait
    // without dialing a second socket and without falsely failing via `joined`.
    let retry_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let retry_port = retry_listener.local_addr().unwrap().port();
    let make_retry = || {
        let endpoint = Endpoint::new(
            "127.0.0.1",
            retry_port,
            TlsMode::Plain,
            None,
            Duration::from_secs(5),
        )
        .unwrap();
        let config = PoolConfig {
            max_connections: 1,
            pipeline_depth: 1,
            idle_timeout: Duration::from_secs(5),
            min_connections: 0,
        };
        Provider {
            pool: Pool::with_own_downloads(endpoint, config).unwrap(),
            key: "retry-only".to_owned(),
            name: "retry-only".to_owned(),
            priority: 0,
            backbone: None,
        }
    };
    let retry_client = Arc::new(Client::new([make_retry()]));
    let prewarm_first = tokio::spawn({
        let client = Arc::clone(&retry_client);
        async move { client.prewarm(1).await }
    });
    let (stream, _) = tokio::time::timeout(Duration::from_secs(2), retry_listener.accept())
        .await
        .unwrap()
        .unwrap();
    let mut first_conn = BufReader::new(stream);
    first_conn
        .get_mut()
        .write_all(b"200 ready\r\n")
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), prewarm_first)
        .await
        .unwrap()
        .unwrap();

    retry_client.retire([make_retry()]);
    let mut quit_line = String::new();
    tokio::time::timeout(Duration::from_secs(2), first_conn.read_line(&mut quit_line))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(quit_line.trim_end(), "QUIT");

    let mut retry = Box::pin(retry_client.retry("retry-only"));
    let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
    assert!(matches!(
        retry.as_mut().poll(&mut cx),
        std::task::Poll::Pending
    ));
    assert_eq!(retry_client.stats()[0].connecting, 0);
    tokio::select! {
        res = &mut retry => panic!("manual retry finished while retired socket held QUIT: {res:?}"),
        accepted = retry_listener.accept() => {
            panic!("manual retry connected before retired socket finished QUIT: {accepted:?}")
        }
        () = tokio::time::sleep(Duration::from_millis(50)) => {}
    }
    assert_eq!(retry_client.stats()[0].connecting, 0);

    first_conn
        .get_mut()
        .write_all(b"205 closing\r\n")
        .await
        .unwrap();
    drop(first_conn);

    let accept_retry = async {
        let (stream, _) = tokio::time::timeout(Duration::from_secs(2), retry_listener.accept())
            .await
            .unwrap()
            .unwrap();
        let mut second_conn = BufReader::new(stream);
        second_conn
            .get_mut()
            .write_all(b"200 ready\r\n")
            .await
            .unwrap();
        second_conn
    };
    let (retry_res, second_conn) = tokio::time::timeout(Duration::from_secs(2), async {
        tokio::join!(retry, accept_retry)
    })
    .await
    .unwrap();
    assert_eq!(retry_res, Some(Ok(())));
    assert_eq!(retry_client.stats()[0].connect_failures, 0);
    drop(second_conn);

    // Cancelled prewarm and interrupted handshake must release shared slots cleanly.
    let hanging = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let hanging_port = hanging.local_addr().unwrap().port();
    let make_hanging = |port| {
        let endpoint = Endpoint::new(
            "127.0.0.1",
            port,
            TlsMode::Plain,
            None,
            Duration::from_secs(5),
        )
        .unwrap();
        let config = PoolConfig {
            max_connections: 1,
            pipeline_depth: 1,
            idle_timeout: Duration::from_secs(5),
            min_connections: 0,
        };
        Provider {
            pool: Pool::with_own_downloads(endpoint, config).unwrap(),
            key: "only".to_owned(),
            name: "only".to_owned(),
            priority: 0,
            backbone: None,
        }
    };
    let client = Arc::new(Client::new([make_hanging(hanging_port)]));
    let prewarm = tokio::spawn({
        let client = Arc::clone(&client);
        async move { client.prewarm(1).await }
    });
    let (_accepted, _) = tokio::time::timeout(Duration::from_secs(2), hanging.accept())
        .await
        .unwrap()
        .unwrap();
    prewarm.abort();
    let _ = prewarm.await;

    // Retiring back to the working server must find full capacity (1) free.
    client.retire([make()]);
    tokio::time::timeout(
        Duration::from_secs(2),
        body(&client, &corpus.articles[1].message_id),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(server.peak_connections(), 1);
}

#[tokio::test]
async fn custom_provider_endpoint_change_does_not_inherit_retired_miss() {
    let corpus = Corpus::generate(1025, 1, ARTICLE_SIZE);
    let id = corpus.articles[0].message_id.clone();
    let old_server = LoopbackServer::start([]).await.unwrap();
    let new_server = LoopbackServer::start(corpus.articles.clone())
        .await
        .unwrap();
    let (arrived, release) = old_server.hold_article(&id);
    let make = |port| {
        let endpoint = Endpoint::new(
            "127.0.0.1",
            port,
            TlsMode::Plain,
            None,
            Duration::from_secs(5),
        )
        .unwrap();
        let config = PoolConfig {
            max_connections: 1,
            pipeline_depth: 1,
            idle_timeout: Duration::from_secs(5),
            min_connections: 0,
        };
        Provider {
            pool: Pool::with_own_downloads(endpoint, config).unwrap(),
            key: "custom-id".to_owned(),
            name: "custom".to_owned(),
            priority: 0,
            backbone: None,
        }
    };
    let client = Arc::new(Client::new([make(old_server.addr().port())]));
    let fetch = tokio::spawn({
        let (client, id) = (Arc::clone(&client), id.clone());
        async move { body(&client, &id).await }
    });
    tokio::time::timeout(Duration::from_secs(2), arrived)
        .await
        .unwrap()
        .unwrap();

    // Point the same custom provider id at a different server while the old one is
    // still serving 430; the migrated request must query the new endpoint instead of
    // skipping it via the old endpoint's miss-cache entry.
    client.retire([make(new_server.addr().port())]);
    release.send(()).unwrap();
    let got = tokio::time::timeout(Duration::from_secs(2), fetch)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(got.data, corpus.data);
    assert_eq!(new_server.body_commands(), 1);
}

#[tokio::test]
async fn client_replace_propagates_io_runtime_to_new_providers() {
    let corpus = Corpus::generate(1025, 1, 16 * 1024);
    let server = LoopbackServer::start(corpus.articles.clone())
        .await
        .unwrap();
    let io = Arc::new(
        infinidysk_nntp::IoRuntime::new(infinidysk_nntp::IoRuntimeConfig::fixed(1))
            .expect("io runtime"),
    );
    let client = Client::with_io_runtime([], Some(Arc::clone(&io)));
    assert_eq!(io.stats().shard_connections, vec![0]);

    client.replace([provider(server.addr().port(), 0, None, &Downloads::new(2))]);
    let got = tokio::time::timeout(
        Duration::from_secs(5),
        body(&client, &corpus.articles[0].message_id),
    )
    .await
    .expect("replaced provider body timed out")
    .unwrap();
    assert_eq!(got.data, corpus.data);
    assert_eq!(io.stats().shard_connections, vec![1]);

    client.close(Duration::from_secs(5)).await;
    assert_eq!(io.stats().shard_connections, vec![0]);
    io.shutdown();
}

#[tokio::test]
async fn seeded_concurrent_cancellations_return_permits_and_shard_slots() {
    use infinidysk_nntp::{IoRuntime, IoRuntimeConfig};

    let corpus = Corpus::generate(1025, 16, ARTICLE_SIZE);
    let server = LoopbackServer::start(corpus.articles.clone())
        .await
        .unwrap();
    let downloads = Downloads::new(2);
    let io = Arc::new(IoRuntime::new(IoRuntimeConfig::fixed(2)).unwrap());
    tokio::time::timeout(Duration::from_secs(15), async {
        // Use seed-1025 corpus bytes to vary which article is cancelled and how
        // far its reply has progressed. The other request must remain readable.
        for &sample in &corpus.data[..12] {
            // A slow dial can pipeline the live request behind the held reply.
            // Start each case with two idle sockets, even after a mid-body drop.
            let client = Arc::new(Client::with_io_runtime(
                [provider(server.addr().port(), 0, None, &downloads)],
                Some(Arc::clone(&io)),
            ));
            client.prewarm(2).await;
            assert_eq!(io.stats().shard_connections, [1, 1]);

            let index = usize::from(sample) % corpus.articles.len();
            let other = (index + 1) % corpus.articles.len();
            let id = &corpus.articles[index].message_id;
            let (arrived, release) = match sample % 3 {
                0 => server.hold_article(id),
                1 => server.hold_trailer(id),
                _ => server.drop_midway(id),
            };
            let (ready, resume) = server.hold_article(&corpus.articles[other].message_id);
            let fetch = |i: usize| {
                let client = Arc::clone(&client);
                let id = corpus.articles[i].message_id.clone();
                tokio::spawn(async move { body(&client, &id).await })
            };
            let cancelled = fetch(index);
            arrived.await.unwrap();
            let live = fetch(other);
            ready.await.unwrap();
            assert_eq!(downloads.available_permits(), 0);
            cancelled.abort();
            assert!(cancelled.await.unwrap_err().is_cancelled());
            let _ = release.send(());
            resume.send(()).unwrap();
            let got = live.await.unwrap().unwrap();
            assert_eq!(
                got.data,
                corpus.data[other * ARTICLE_SIZE..(other + 1) * ARTICLE_SIZE]
            );
            client.close(Duration::from_secs(5)).await;
            assert_eq!(downloads.available_permits(), downloads.total_permits());
            assert_eq!(io.stats().shard_connections, [0, 0]);
        }
    })
    .await
    .expect("cancelled requests must not block the pool");
    io.shutdown();
}
