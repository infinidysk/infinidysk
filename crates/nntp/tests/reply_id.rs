#![allow(clippy::unwrap_used)] // Test helpers outside `#[test]` fns; panics are the assertions.

//! A 222 or 223 naming another article than its request asked for: the connection is
//! out of step, so the reply is refused before any of its bytes are used.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use infinidysk_nntp::{
    Client, Connection, Downloads, Endpoint, Error, Pool, PoolConfig, Progress, Provider, TlsMode,
    Workload,
};
use infinidysk_testkit::Corpus;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

const ARTICLE_SIZE: usize = 4 * 1024;

fn endpoint(port: u16) -> Endpoint {
    Endpoint::new(
        "127.0.0.1",
        port,
        TlsMode::Plain,
        None,
        Duration::from_secs(5),
    )
    .unwrap()
}

/// One connection: greets, reads `commands` lines, writes `reply`, then waits for the
/// client to close. Returns the lines read.
async fn scripted(commands: usize, reply: Vec<u8>) -> (u16, JoinHandle<Vec<String>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (read, mut write) = stream.into_split();
        write.write_all(b"200 ready\r\n").await.unwrap();
        let mut lines = BufReader::new(read).lines();
        let mut seen = Vec::new();
        for _ in 0..commands {
            seen.push(lines.next_line().await.unwrap().unwrap());
        }
        write.write_all(&reply).await.unwrap();
        while let Ok(Some(_)) = lines.next_line().await {}
        seen
    });
    (port, server)
}

#[tokio::test]
async fn a_body_naming_another_article_fails_before_any_byte_is_published() {
    let corpus = Corpus::generate(1025, 1, ARTICLE_SIZE);
    let reply = [
        b"222 0 <y@test> body follows\r\n",
        &corpus.articles[0].wire[..],
    ]
    .concat();
    let (port, server) = scripted(2, reply).await;
    let mut conn = Connection::connect(&endpoint(port)).await.unwrap();
    conn.send_body("x@test").unwrap();
    conn.send_body("y@test").unwrap();
    conn.flush().await.unwrap();

    let (tx, mut published) = tokio::sync::mpsc::unbounded_channel();
    let progress = Progress {
        tx,
        wanted: Arc::new(AtomicBool::new(true)),
    };
    let mut replied = false;
    let result = conn
        .read_body_with(Some(&progress), None, || replied = true)
        .await;
    assert!(matches!(result, Err(Error::WrongArticle)));
    assert!(!result.err().unwrap().is_connection_reusable());
    // The status line still ends the wait for a reply.
    assert!(replied);
    assert!(published.try_recv().is_err());
    assert_eq!(conn.pending(), 1);
    drop(conn);
    assert_eq!(server.await.unwrap(), ["BODY <x@test>", "BODY <y@test>"]);
}

#[tokio::test]
async fn a_stat_naming_another_article_is_no_hit_even_when_only_case_differs() {
    let (port, server) = scripted(2, b"223 0 <X@test>\r\n".to_vec()).await;
    let mut conn = Connection::connect(&endpoint(port)).await.unwrap();
    conn.send_stat("x@test").unwrap();
    conn.send_stat("X@test").unwrap();
    conn.flush().await.unwrap();

    assert!(matches!(conn.read_stat().await, Err(Error::WrongArticle)));
    drop(conn);
    assert_eq!(server.await.unwrap(), ["STAT <x@test>", "STAT <X@test>"]);
}

#[tokio::test]
async fn replies_that_omit_the_id_are_accepted() {
    let corpus = Corpus::generate(1025, 1, ARTICLE_SIZE);
    let reply = [
        b"223 0\r\n".as_slice(),
        b"222 body follows\r\n",
        &corpus.articles[0].wire,
    ]
    .concat();
    let (port, server) = scripted(2, reply).await;
    let mut conn = Connection::connect(&endpoint(port)).await.unwrap();
    conn.send_stat("x@test").unwrap();
    conn.send_body("y@test").unwrap();
    conn.flush().await.unwrap();

    conn.read_stat().await.unwrap();
    let body = conn.read_body().await.unwrap();
    assert_eq!(body.data, corpus.data);
    assert_eq!(conn.pending(), 0);
    drop(conn);
    server.await.unwrap();
}

/// A provider whose every BODY reply names `named`, sent once `release` fires. Tells
/// `received` when the BODY is in.
async fn held_body_server(
    named: &'static str,
    received: oneshot::Sender<()>,
    release: oneshot::Receiver<()>,
) -> u16 {
    let corpus = Corpus::generate(1025, 1, ARTICLE_SIZE);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (read, mut write) = stream.into_split();
        write.write_all(b"200 ready\r\n").await.unwrap();
        let mut lines = BufReader::new(read).lines();
        assert!(
            lines
                .next_line()
                .await
                .unwrap()
                .unwrap()
                .starts_with("BODY ")
        );
        received.send(()).unwrap();
        release.await.unwrap();
        let head = format!("222 0 <{named}> body follows\r\n");
        write.write_all(head.as_bytes()).await.unwrap();
        write.write_all(&corpus.articles[0].wire).await.unwrap();
        while let Ok(Some(_)) = lines.next_line().await {}
    });
    port
}

#[tokio::test]
async fn an_abandoned_body_reaches_the_sink_only_when_it_is_the_article_asked_for() {
    for (named, delivered) in [("a@test", 1), ("b@test", 0)] {
        let (received_tx, received) = oneshot::channel();
        let (release, release_rx) = oneshot::channel();
        let port = held_body_server(named, received_tx, release_rx).await;
        let downloads = Downloads::new(4);
        let config = PoolConfig {
            max_connections: 1,
            pipeline_depth: 2,
            idle_timeout: Duration::from_secs(5),
            min_connections: 0,
        };
        let client = Client::new([Provider {
            pool: Pool::new(endpoint(port), config, Arc::clone(&downloads)).unwrap(),
            key: port.to_string(),
            name: port.to_string(),
            priority: 0,
            backbone: None,
        }]);
        let sunk = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&sunk);
        client.set_sink(Box::new(move |id, _, _, _| {
            assert_eq!(id, "a@test");
            counter.fetch_add(1, Ordering::SeqCst);
        }));

        // The caller leaves once its BODY is on the wire.
        tokio::select! {
            _ = client.body("a@test", Workload::Health, None) => panic!("no reply was sent"),
            r = received => r.unwrap(),
        }
        release.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(3), async {
            while downloads.available_permits() != downloads.total_permits() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the abandoned request completes");
        assert_eq!(sunk.load(Ordering::SeqCst), delivered, "{named}");
    }
}
