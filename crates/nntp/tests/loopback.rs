#![allow(clippy::unwrap_used)] // Test helpers outside `#[test]` fns; panics are the assertions.

use std::sync::Arc;
use std::time::{Duration, Instant};

use infinidysk_nntp::{Bandwidth, Connection, Credentials, Endpoint, Error, TlsMode};
use infinidysk_testkit::{Article, Corpus, LoopbackServer};

const ARTICLE_SIZE: usize = 64 * 1024;

fn corpus_with_corrupt_crc() -> (Corpus, Vec<Article>) {
    let corpus = Corpus::generate(1025, 3, ARTICLE_SIZE);
    let mut corrupt = corpus.articles[0].clone();
    corrupt.message_id = "corrupt@loopback".into();
    let at = corrupt
        .wire
        .windows(7)
        .position(|w| w == b"pcrc32=")
        .unwrap()
        + 7;
    corrupt.wire[at] = if corrupt.wire[at] == b'0' { b'1' } else { b'0' };
    let mut articles = corpus.articles.clone();
    articles.push(corrupt);
    (corpus, articles)
}

async fn pipelined_fetch(server: &LoopbackServer, tls: TlsMode, corpus: &Corpus) {
    let credentials = Credentials {
        username: "user".into(),
        password: "pass".into(),
    };
    let endpoint = Endpoint::new(
        "localhost",
        server.addr().port(),
        tls,
        Some(credentials),
        Duration::from_secs(5),
    )
    .unwrap();
    let mut conn = Connection::connect(&endpoint).await.unwrap();

    conn.send_body("missing@loopback").unwrap();
    conn.send_body("corrupt@loopback").unwrap();
    for article in &corpus.articles {
        conn.send_body(&article.message_id).unwrap();
    }
    conn.flush().await.unwrap();

    let missing = conn.read_body().await.unwrap_err();
    assert!(matches!(missing, Error::NotFound), "{missing:?}");
    let corrupt = conn.read_body().await.unwrap_err();
    assert!(matches!(corrupt, Error::CrcMismatch { .. }), "{corrupt:?}");
    assert!(missing.is_connection_reusable() && corrupt.is_connection_reusable());

    for index in 0..corpus.articles.len() {
        let body = conn.read_body().await.unwrap();
        let start = index * ARTICLE_SIZE;
        assert_eq!(body.offset, start as u64);
        assert_eq!(body.file_size, corpus.data.len() as u64);
        assert_eq!(body.data, corpus.data[start..start + ARTICLE_SIZE]);
    }
    assert_eq!(conn.pending(), 0);
}

/// Connects to a server that greets with `greeting` and answers `AUTHINFO USER` with
/// `user` and `AUTHINFO PASS` with `pass`; the error the connect ends with.
async fn refused(greeting: &'static str, user: &'static str, pass: &'static str) -> Error {
    refused_with("hunter22", greeting, user, pass).await
}

/// [`refused`] with `password` as the login's password.
async fn refused_with(
    password: &'static str,
    greeting: &'static str,
    user: &'static str,
    pass: &'static str,
) -> Error {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
        let (stream, _) = listener.accept().await.unwrap();
        let (read, mut write) = stream.into_split();
        write
            .write_all(format!("{greeting}\r\n").as_bytes())
            .await
            .unwrap();
        let mut lines = tokio::io::BufReader::new(read).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let reply = if line.contains("PASS") { pass } else { user };
            if write
                .write_all(format!("{reply}\r\n").as_bytes())
                .await
                .is_err()
            {
                break;
            }
        }
    });
    let credentials = Credentials {
        username: "user".into(),
        password: password.into(),
    };
    let endpoint = Endpoint::new(
        "127.0.0.1",
        port,
        TlsMode::Plain,
        Some(credentials),
        Duration::from_secs(5),
    )
    .unwrap();
    let Err(error) = Connection::connect(&endpoint).await else {
        panic!("{greeting} / {user} / {pass} fails the connect")
    };
    error
}

#[tokio::test]
async fn rejected_login_explains_itself() {
    let error = refused(
        "200 ready",
        "381 Password required",
        "481 Authentication failed",
    )
    .await;
    assert!(
        matches!(error, Error::AuthRejected { code: 481, .. }),
        "{error:?}"
    );
    assert_eq!(
        error.connect_problem(),
        "The server rejected the login: 481 Authentication failed. Check the username, password and account."
    );
}

#[derive(Debug, PartialEq, Eq)]
enum Kind {
    Login,
    Limit,
    Unexplained,
}

fn kind(error: &Error) -> Kind {
    match error {
        Error::AuthRejected { .. } => Kind::Login,
        Error::ConnectionLimit { .. } => Kind::Limit,
        Error::Status { .. } => Kind::Unexplained,
        other => panic!("unexpected error {other:?}"),
    }
}

#[tokio::test]
async fn refused_logins_are_told_apart_at_both_login_steps() {
    let cases = [
        ("481 Authentication failed", Kind::Login),
        ("481 Too many connections for this user", Kind::Limit),
        (
            "481 Exceeded maximum number of connections per user",
            Kind::Limit,
        ),
        ("502 Connection limit (8) reached", Kind::Limit),
        ("400 Too many simultaneous connections", Kind::Limit),
        ("502 Access denied", Kind::Login),
        ("502 Account expired", Kind::Login),
        ("502 Download quota exceeded", Kind::Login),
        (
            "482 Authentication commands issued out of sequence",
            Kind::Login,
        ),
        ("452 Authorization rejected", Kind::Login),
        ("400 Service temporarily unavailable", Kind::Unexplained),
        ("502 Service unavailable", Kind::Unexplained),
        ("499 Try again", Kind::Unexplained),
    ];
    for (reply, expected) in cases {
        let at_pass = refused("200 ready", "381 Password required", reply).await;
        assert_eq!(kind(&at_pass), expected, "PASS answered {reply}");
        let at_user = refused("200 ready", reply, "281 never sent").await;
        assert_eq!(kind(&at_user), expected, "USER answered {reply}");
    }
}

#[tokio::test]
async fn a_greeting_counts_only_explicit_connection_limit_text() {
    let limit = refused("502 Too many connections", "281 ok", "281 ok").await;
    assert_eq!(kind(&limit), Kind::Limit);
    for greeting in ["400 Service temporarily unavailable", "502 Access denied"] {
        let error = refused(greeting, "281 ok", "281 ok").await;
        assert_eq!(kind(&error), Kind::Unexplained, "{greeting}");
    }
}

#[tokio::test]
async fn a_password_echoed_where_the_reply_is_cut_is_masked() {
    // 113 bytes before the password: cutting first would keep "hunter2".
    const PASS: &str = concat!(
        "481 ",
        "xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx",
        "xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx",
        "hunter22 rejected"
    );
    let error = refused("200 ready", "381 Password required", PASS).await;
    for text in [error.to_string(), error.connect_problem()] {
        assert!(!text.contains("hunter2"), "{text}");
    }
}

#[tokio::test]
async fn a_password_that_matches_reply_words_never_changes_the_refusal() {
    let error = refused_with(
        "connections",
        "200 ready",
        "381 Password required",
        "481 Too many connections",
    )
    .await;
    assert_eq!(kind(&error), Kind::Limit);
    assert!(!error.to_string().contains("connections"), "{error}");
}

#[tokio::test]
async fn a_password_the_server_echoes_is_masked() {
    let error = refused(
        "200 ready",
        "381 Password required",
        "481 Bad password hunter22 for user",
    )
    .await;
    assert!(matches!(error, Error::AuthRejected { .. }), "{error:?}");
    for text in [
        error.to_string(),
        error.connect_problem(),
        format!("{error:?}"),
    ] {
        assert!(!text.contains("hunter22"), "{text}");
        assert!(text.contains("***"), "{text}");
    }
}

#[tokio::test]
async fn pipelined_bodies_over_plain_tcp() {
    let (corpus, articles) = corpus_with_corrupt_crc();
    let server = LoopbackServer::start(articles).await.unwrap();
    pipelined_fetch(&server, TlsMode::Plain, &corpus).await;
}

#[tokio::test]
async fn pipelined_bodies_over_tls() {
    let (corpus, articles) = corpus_with_corrupt_crc();
    let server = LoopbackServer::start_tls(articles).await.unwrap();
    pipelined_fetch(&server, TlsMode::Unverified, &corpus).await;
}

#[tokio::test]
async fn download_limit_waits_outside_the_read_timeout_and_lifts_live() {
    let corpus = Corpus::generate(1025, 1, 512 * 1024);
    let server = LoopbackServer::start(corpus.articles.clone())
        .await
        .unwrap();
    let bandwidth = Arc::new(Bandwidth::new(Some(100_000)));
    let endpoint = Endpoint::new(
        "127.0.0.1",
        server.addr().port(),
        TlsMode::Plain,
        None,
        Duration::from_millis(500),
    )
    .unwrap()
    .with_bandwidth(Arc::clone(&bandwidth));
    let mut conn = Connection::connect(&endpoint).await.unwrap();

    let lift = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(1)).await;
        bandwidth.set_limit(None);
    });
    let started = Instant::now();
    let body = conn.body(&corpus.articles[0].message_id).await.unwrap();
    let elapsed = started.elapsed();
    lift.await.unwrap();

    assert_eq!(body.data, corpus.data);
    // Unlimited takes milliseconds; held to the limit to the end it takes over 5 s.
    assert!(
        elapsed > Duration::from_millis(900) && elapsed < Duration::from_secs(3),
        "{elapsed:?}"
    );
}

#[tokio::test]
async fn a_handshake_ends_by_the_connect_deadline() {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    // Each step answers inside the 500 ms read timeout, but PASS is never answered.
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (read, mut write) = stream.into_split();
        let mut read = BufReader::new(read);
        tokio::time::sleep(Duration::from_millis(400)).await;
        write.write_all(b"200 ready\r\n").await.unwrap();
        let mut line = String::new();
        read.read_line(&mut line).await.unwrap();
        assert!(line.starts_with("AUTHINFO USER "));
        tokio::time::sleep(Duration::from_millis(400)).await;
        let _ = write.write_all(b"381 password required\r\n").await;
        // The client gives up: the rest of the stream ends, PASS or not.
        let mut rest = Vec::new();
        let _ = read.read_to_end(&mut rest).await;
    });
    let credentials = Credentials {
        username: "user".into(),
        password: "pass".into(),
    };
    let endpoint = Endpoint::new(
        "127.0.0.1",
        port,
        TlsMode::Plain,
        Some(credentials),
        Duration::from_millis(500),
    )
    .unwrap();

    let started = Instant::now();
    let result = Connection::connect(&endpoint).await;
    let elapsed = started.elapsed();
    assert!(matches!(result, Err(Error::Timeout)), "{:?}", result.err());
    // Per step this took 400 + 400 + 500 ms.
    assert!(elapsed < Duration::from_millis(1000), "{elapsed:?}");
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("the partial connection is closed")
        .unwrap();
}
