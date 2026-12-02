#![allow(clippy::unwrap_used)] // Test helpers outside `#[test]` fns; panics are the assertions.
//! Its own test binary: tracing caches which callsites are on per process, so a test
//! running beside it without a subscriber could hide the events it captures.

use std::io::Write;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use infinidysk_nntp::{Downloads, Endpoint, Pool, PoolConfig, Proxy, TlsMode};
use infinidysk_testkit::Corpus;

/// Collects formatted log output.
#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl Write for Captured {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn a_proxy_outage_never_logs_the_proxy_name() {
    let logs = Captured::default();
    let writer = logs.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    // A local port nothing listens on, held so no other process takes it.
    let held = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None).unwrap();
    held.bind(&SocketAddr::from(([127, 0, 0, 1], 0)).into())
        .unwrap();
    let port = held.local_addr().unwrap().as_socket().unwrap().port();
    // A support pack masks only the proxy saved now, so no log may name this one.
    let proxy = Arc::new(Proxy::new("localhost", port, None).unwrap());
    let endpoint = Endpoint::new(
        "news.invalid",
        119,
        TlsMode::Plain,
        None,
        Duration::from_secs(5),
    )
    .unwrap()
    .with_proxy(Some(proxy));
    let config = PoolConfig {
        max_connections: 1,
        pipeline_depth: 1,
        idle_timeout: Duration::from_secs(60),
        min_connections: 0,
    };
    let pool = Pool::new(endpoint, config, Downloads::new(1)).unwrap();

    let corpus = Corpus::generate(1025, 1, 1024);
    assert!(pool.body(&corpus.articles[0].message_id).await.is_err());

    let text = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
    assert!(text.contains("cannot use the SOCKS5 proxy"), "{text}");
    assert!(text.contains("SOCKS5 proxy address lookup"), "{text}");
    assert!(!text.contains("localhost"), "{text}");
}
