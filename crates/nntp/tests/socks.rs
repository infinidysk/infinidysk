#![allow(clippy::unwrap_used)] // Test helpers outside `#[test]` fns; panics are the assertions.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use infinidysk_nntp::{
    Client, Connection, Credentials, Downloads, Endpoint, Error, Pool, PoolConfig, Provider,
    ProviderRoute, Proxy, TlsMode, Workload,
};
use infinidysk_testkit::{Corpus, LoopbackServer, SocksConfig, SocksProxy};

const TIMEOUT: Duration = Duration::from_secs(5);
const SIZE: usize = 4096;

fn proxy_at(addr: SocketAddr, login: Option<(&str, &str)>) -> Arc<Proxy> {
    let credentials = login.map(|(username, password)| Credentials {
        username: username.to_owned(),
        password: password.to_owned(),
    });
    Arc::new(Proxy::new(addr.ip().to_string(), addr.port(), credentials).unwrap())
}

fn endpoint(host: &str, port: u16, tls: TlsMode, proxy: impl Into<Option<Arc<Proxy>>>) -> Endpoint {
    Endpoint::new(host, port, tls, None, TIMEOUT)
        .unwrap()
        .with_proxy(proxy.into())
}

fn pool(endpoint: Endpoint) -> Pool {
    let config = PoolConfig {
        max_connections: 2,
        pipeline_depth: 1,
        idle_timeout: Duration::from_secs(60),
        min_connections: 0,
    };
    Pool::new(endpoint, config, Downloads::new(8)).unwrap()
}

fn provider(key: &str, endpoint: Endpoint) -> Provider {
    Provider {
        pool: pool(endpoint),
        key: key.to_owned(),
        name: key.to_owned(),
        priority: 0,
        backbone: None,
    }
}

/// A local port nothing listens on, held by a bound socket so no other test takes it.
fn closed_port() -> (socket2::Socket, SocketAddr) {
    let socket = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None).unwrap();
    socket
        .bind(&SocketAddr::from(([127, 0, 0, 1], 0)).into())
        .unwrap();
    let addr = socket.local_addr().unwrap().as_socket().unwrap();
    (socket, addr)
}

#[tokio::test]
async fn an_article_is_fetched_by_a_name_only_the_proxy_can_resolve() {
    let corpus = Corpus::generate(1025, 2, SIZE);
    let server = LoopbackServer::start(corpus.articles.clone())
        .await
        .unwrap();
    let socks = SocksProxy::routing("news.invalid", 119, server.addr())
        .await
        .unwrap();
    let pool = pool(endpoint(
        "news.invalid",
        119,
        TlsMode::Plain,
        proxy_at(socks.addr(), None),
    ));

    let article = &corpus.articles[0];
    let body = pool.body(&article.message_id).await.unwrap();

    assert_eq!(body.data, corpus.data[..SIZE]);
    assert_eq!(socks.connects(), ["news.invalid:119"]);
}

#[tokio::test]
async fn the_proxy_login_is_sent_and_a_wrong_one_fails_at_the_proxy() {
    let corpus = Corpus::generate(1025, 1, SIZE);
    let server = LoopbackServer::start(corpus.articles.clone())
        .await
        .unwrap();
    let socks = SocksProxy::start(SocksConfig {
        routes: HashMap::from([("news.invalid:119".to_owned(), server.addr())]),
        login: Some(("user".to_owned(), "secret".to_owned())),
        ..SocksConfig::default()
    })
    .await
    .unwrap();
    let connect = |login| {
        let endpoint = endpoint(
            "news.invalid",
            119,
            TlsMode::Plain,
            proxy_at(socks.addr(), login),
        );
        async move { Connection::connect(&endpoint).await }
    };

    assert!(connect(Some(("user", "secret"))).await.is_ok());
    let wrong = connect(Some(("user", "wrong"))).await.err().unwrap();
    assert!(
        matches!(&wrong, Error::Proxy(reason) if reason.contains("username or password")),
        "{wrong:?}"
    );
    let anonymous = connect(None).await.err().unwrap();
    assert!(matches!(anonymous, Error::Proxy(_)), "{anonymous:?}");
    assert_eq!(server.peak_connections(), 1);
}

#[tokio::test]
async fn a_set_login_is_checked_even_where_the_proxy_takes_clients_without_one() {
    let corpus = Corpus::generate(1025, 1, SIZE);
    let server = LoopbackServer::start(corpus.articles.clone())
        .await
        .unwrap();
    let socks = SocksProxy::start(SocksConfig {
        routes: HashMap::from([("news.invalid:119".to_owned(), server.addr())]),
        login: Some(("user".to_owned(), "secret".to_owned())),
        anonymous: true,
        ..SocksConfig::default()
    })
    .await
    .unwrap();
    let connect = |password| {
        let endpoint = endpoint(
            "news.invalid",
            119,
            TlsMode::Plain,
            proxy_at(socks.addr(), Some(("user", password))),
        );
        async move { Connection::connect(&endpoint).await }
    };

    let wrong = connect("wrong").await.err().unwrap();
    assert!(
        matches!(&wrong, Error::Proxy(reason) if reason.contains("username or password")),
        "{wrong:?}"
    );
    assert!(connect("secret").await.is_ok());
    assert_eq!(server.peak_connections(), 1);
}

#[tokio::test]
async fn ip_literals_go_to_the_proxy_as_addresses() {
    let corpus = Corpus::generate(1025, 1, SIZE);
    let server = LoopbackServer::start(corpus.articles.clone())
        .await
        .unwrap();
    let socks = SocksProxy::start(SocksConfig {
        routes: HashMap::from([
            ("192.0.2.7:119".to_owned(), server.addr()),
            ("[2001:db8::7]:119".to_owned(), server.addr()),
        ]),
        ..SocksConfig::default()
    })
    .await
    .unwrap();
    for host in ["192.0.2.7", "2001:db8::7"] {
        let endpoint = endpoint(host, 119, TlsMode::Plain, proxy_at(socks.addr(), None));
        Connection::connect(&endpoint).await.unwrap();
    }
    assert_eq!(socks.connects(), ["192.0.2.7:119", "[2001:db8::7]:119"]);
}

#[tokio::test]
async fn tls_checks_the_provider_not_the_proxy() {
    let corpus = Corpus::generate(1025, 1, SIZE);
    let server = LoopbackServer::start_tls(corpus.articles.clone())
        .await
        .unwrap();
    let socks = SocksProxy::routing("localhost", 563, server.addr())
        .await
        .unwrap();
    let route = proxy_at(socks.addr(), None);

    let pool = pool(endpoint(
        "localhost",
        563,
        TlsMode::Unverified,
        route.clone(),
    ));
    let article = &corpus.articles[0];
    assert_eq!(
        pool.body(&article.message_id).await.unwrap().data,
        corpus.data[..SIZE]
    );

    // The self-signed provider certificate fails verification after the tunnel opened.
    let verified = endpoint("localhost", 563, TlsMode::Verified, route);
    let error = Connection::connect(&verified).await.err().unwrap();
    assert!(
        error.connect_problem().contains("TLS handshake"),
        "{error:?}"
    );
}

#[tokio::test]
async fn a_refused_tunnel_never_falls_back_to_a_direct_connection() {
    let server = LoopbackServer::start([]).await.unwrap();
    let socks = SocksProxy::start(SocksConfig {
        refuse: Some(5),
        ..SocksConfig::default()
    })
    .await
    .unwrap();
    let endpoint = endpoint(
        "127.0.0.1",
        server.addr().port(),
        TlsMode::Plain,
        proxy_at(socks.addr(), None),
    );

    let error = Connection::connect(&endpoint).await.err().unwrap();

    assert!(matches!(error, Error::Tunnel(5)), "{error:?}");
    assert_eq!(server.peak_connections(), 0);
    assert_eq!(socks.connects().len(), 1);
}

#[tokio::test]
async fn a_stalled_or_malformed_proxy_fails_at_the_proxy_within_the_deadline() {
    for config in [
        SocksConfig {
            stall: true,
            ..SocksConfig::default()
        },
        SocksConfig {
            malformed: true,
            ..SocksConfig::default()
        },
    ] {
        let socks = SocksProxy::start(config).await.unwrap();
        let endpoint = Endpoint::new(
            "news.invalid",
            119,
            TlsMode::Plain,
            None,
            Duration::from_millis(300),
        )
        .unwrap()
        .with_proxy(Some(proxy_at(socks.addr(), None)));
        let started = Instant::now();

        let error = Connection::connect(&endpoint).await.err().unwrap();

        assert!(matches!(error, Error::Proxy(_)), "{error:?}");
        assert!(started.elapsed() < Duration::from_secs(2));
    }
}

#[tokio::test]
async fn a_tunnel_refused_for_one_provider_cascades_to_the_next_through_the_proxy() {
    let corpus = Corpus::generate(1025, 1, SIZE);
    let unrouted = LoopbackServer::start(corpus.articles.clone())
        .await
        .unwrap();
    let routed = LoopbackServer::start(corpus.articles.clone())
        .await
        .unwrap();
    let socks = SocksProxy::routing("second.invalid", 119, routed.addr())
        .await
        .unwrap();
    let route = proxy_at(socks.addr(), None);
    let mut first = provider(
        "first",
        endpoint(
            "127.0.0.1",
            unrouted.addr().port(),
            TlsMode::Plain,
            route.clone(),
        ),
    );
    first.priority = 0;
    let mut second = provider(
        "second",
        endpoint("second.invalid", 119, TlsMode::Plain, route),
    );
    second.priority = 1;
    let client = Client::new([first, second]);

    let article = &corpus.articles[0];
    let body = client
        .body(&article.message_id, Workload::Stream, None)
        .await
        .unwrap();

    assert_eq!(body.data, corpus.data[..SIZE]);
    assert_eq!(unrouted.peak_connections(), 0);
}

#[tokio::test]
async fn a_proxy_outage_blames_no_provider_and_marks_nothing_missing() {
    let corpus = Corpus::generate(1025, 1, SIZE);
    let servers = [
        LoopbackServer::start(corpus.articles.clone())
            .await
            .unwrap(),
        LoopbackServer::start(corpus.articles.clone())
            .await
            .unwrap(),
    ];
    let socks = SocksProxy::start(SocksConfig {
        routes: servers
            .iter()
            .enumerate()
            .map(|(i, s)| (format!("p{i}.invalid:119"), s.addr()))
            .collect(),
        ..SocksConfig::default()
    })
    .await
    .unwrap();
    socks.refuse();
    let route = proxy_at(socks.addr(), None);
    let client = Client::new((0..2).map(|i| {
        provider(
            &format!("p{i}"),
            endpoint(&format!("p{i}.invalid"), 119, TlsMode::Plain, route.clone()),
        )
    }));
    let id = &corpus.articles[0].message_id;

    for _ in 0..3 {
        let error = client.body(id, Workload::Stream, None).await.err().unwrap();
        assert!(matches!(error, Error::Unavailable), "{error:?}");
    }

    for stats in client.stats() {
        assert_eq!(stats.trips, 0, "{}", stats.key);
        assert!(stats.open_for.is_none(), "{}", stats.key);
        let reason = stats.connect_error.unwrap();
        assert!(reason.contains("SOCKS5 proxy"), "{reason}");
    }
    assert!(servers.iter().all(|s| s.peak_connections() == 0));

    // The article was never remembered as missing: it plays once the proxy is back.
    socks.resume();
    tokio::time::sleep(Duration::from_millis(1100)).await;
    assert_eq!(
        client.body(id, Workload::Stream, None).await.unwrap().data,
        corpus.data[..SIZE]
    );
}

#[tokio::test]
async fn retiring_a_route_stops_its_dials_and_moves_waiting_requests_to_the_new_route() {
    let corpus = Corpus::generate(1025, 1, SIZE);
    let server = LoopbackServer::start(corpus.articles.clone())
        .await
        .unwrap();
    let stalled = SocksProxy::start(SocksConfig {
        stall: true,
        ..SocksConfig::default()
    })
    .await
    .unwrap();
    let route = ProviderRoute::new(Some(proxy_at(stalled.addr(), None)));
    let old =
        endpoint("127.0.0.1", server.addr().port(), TlsMode::Plain, None).with_route(route.clone());
    let client = Arc::new(Client::new([provider("p", old.clone())]));
    let check = tokio::spawn({
        let old = old.clone();
        async move { Connection::connect(&old).await }
    });
    let id = corpus.articles[0].message_id.clone();
    let waiting = tokio::spawn({
        let (client, id) = (Arc::clone(&client), id.clone());
        async move { client.body(&id, Workload::Health, None).await }
    });
    tokio::time::timeout(TIMEOUT, async {
        while stalled.accepted() < 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    // A provider edit displaced the snapshot that still owns the pending read.
    client.replace([provider("p", old.clone())]);
    let started = Instant::now();

    client.retire([provider(
        "p",
        endpoint("127.0.0.1", server.addr().port(), TlsMode::Plain, None),
    )]);

    route.retire();
    assert!(matches!(check.await.unwrap(), Err(Error::Closed)));
    assert!(matches!(
        Connection::connect(&old).await,
        Err(Error::Closed)
    ));

    // The dial on the old route stops at once, and the waiting request is served on
    // the new route instead of failing.
    assert_eq!(waiting.await.unwrap().unwrap().data, corpus.data[..SIZE]);
    assert!(started.elapsed() < Duration::from_secs(2));
    assert_eq!(stalled.accepted(), 2);
}

#[tokio::test]
async fn a_check_with_a_retired_direct_route_never_contacts_the_provider() {
    let server = LoopbackServer::start(Vec::new()).await.unwrap();
    let direct = ProviderRoute::default();
    let check = endpoint("127.0.0.1", server.addr().port(), TlsMode::Plain, None)
        .with_route(direct.clone());
    direct.retire();

    assert!(matches!(
        Connection::connect(&check).await,
        Err(Error::Closed)
    ));
    assert_eq!(server.peak_connections(), 0);
}

#[tokio::test]
async fn an_unreachable_proxy_is_reported_as_the_proxy() {
    let (_held, closed) = closed_port();
    // Linux refuses the connect; macOS lets it time out.
    let endpoint = Endpoint::new(
        "news.invalid",
        119,
        TlsMode::Plain,
        None,
        Duration::from_millis(500),
    )
    .unwrap()
    .with_proxy(Some(proxy_at(closed, None)));
    let error = Connection::connect(&endpoint).await.err().unwrap();
    let problem = error.connect_problem();
    assert!(matches!(error, Error::Proxy(_)), "{error:?}");
    assert!(
        [
            "The SOCKS5 proxy is unreachable",
            "The SOCKS5 proxy did not answer"
        ]
        .iter()
        .any(|start| problem.starts_with(start)),
        "{problem}"
    );
}

#[tokio::test]
async fn a_tunnel_the_proxy_itself_cannot_open_blames_no_provider() {
    let corpus = Corpus::generate(1025, 1, SIZE);
    let server = LoopbackServer::start(corpus.articles.clone())
        .await
        .unwrap();
    // 1: general failure, 3: network unreachable. Both are the proxy's.
    for code in [1, 3] {
        let socks = SocksProxy::start(SocksConfig {
            refuse: Some(code),
            ..SocksConfig::default()
        })
        .await
        .unwrap();
        let client = Client::new([provider(
            "p",
            endpoint(
                "127.0.0.1",
                server.addr().port(),
                TlsMode::Plain,
                proxy_at(socks.addr(), None),
            ),
        )]);
        for _ in 0..3 {
            let error = client
                .body(&corpus.articles[0].message_id, Workload::Stream, None)
                .await
                .err()
                .unwrap();
            assert!(matches!(error, Error::Unavailable), "{error:?}");
        }
        let stats = &client.stats()[0];
        assert_eq!((stats.trips, stats.connect_failures), (0, 0));
        let reason = stats.connect_error.clone().unwrap();
        assert!(
            reason.contains("SOCKS5 proxy refused the tunnel"),
            "{reason}"
        );
    }
    assert_eq!(server.peak_connections(), 0);
}
