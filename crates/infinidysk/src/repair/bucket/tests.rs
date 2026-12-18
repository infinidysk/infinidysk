//! Loopback tests against a small in-process HTTPS S3 server with fault switches.

use std::collections::{HashMap, VecDeque};
use std::io;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tokio::time::Instant;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::server::TlsStream;

use super::probe::{Conditional, StepName};
use super::transport::Put;
use super::*;
use crate::config::{Par2Bucket, Secret};

mod activation;
mod archive;
mod backup;
mod copy;
mod delivery;
mod parity;
mod read;

const BUCKET: &str = "repairs";

/// How the server answers `If-None-Match: *` on `PUT`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Cond {
    Honor,
    Ignore,
    Reject,
}

/// How the server answers a `GET` of a key it does not have.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Absent {
    NoSuchKey,
    Denied,
}

/// An injected answer: status, S3 code, and whether a `PUT` is stored first.
#[derive(Clone, Copy)]
struct Fault {
    status: u16,
    code: &'static str,
    commit: bool,
}

#[derive(Debug, Clone)]
pub(super) struct Seen {
    pub(super) method: Method,
    host: String,
    pub(super) path: String,
    signed: bool,
}

pub(super) struct Fake {
    pub(super) objects: Mutex<HashMap<String, Bytes>>,
    cond: Mutex<Cond>,
    pub(super) absent: Mutex<Absent>,
    faults: Mutex<VecDeque<Fault>>,
    pub(super) delay: Mutex<Duration>,
    seen: Mutex<Vec<Seen>>,
    hold: Mutex<Option<oneshot::Sender<oneshot::Sender<()>>>>,
}

pub(super) fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Fake {
    /// Wait for the next request. Dropping the returned sender releases the reply.
    fn hold_next(&self) -> impl Future<Output = oneshot::Sender<()>> + use<> {
        let (arrived, wait) = oneshot::channel();
        assert!(lock(&self.hold).replace(arrived).is_none());
        async move {
            tokio::time::timeout(Duration::from_secs(5), wait)
                .await
                .expect("the request reaches the server")
                .unwrap()
        }
    }

    pub(super) fn fault(&self, status: u16, code: &'static str) {
        lock(&self.faults).push_back(Fault {
            status,
            code,
            commit: false,
        });
    }

    fn keys(&self) -> Vec<String> {
        let mut keys: Vec<_> = lock(&self.objects).keys().cloned().collect();
        keys.sort();
        keys
    }

    pub(super) fn seen(&self) -> Vec<Seen> {
        lock(&self.seen).clone()
    }
}

fn error(status: u16, code: &str) -> Response {
    let status = StatusCode::from_u16(status).unwrap();
    if code == "OversizedError" {
        let body = format!(
            "<Error><Code>NoSuchKey</Code><Message>{}</Message></Error>",
            "x".repeat(70_000)
        );
        return (status, body).into_response();
    }
    let body =
        format!("<?xml version=\"1.0\"?><Error><Code>{code}</Code><Message>m</Message></Error>");
    let mut response = (status, body).into_response();
    if status.is_redirection() {
        response.headers_mut().insert(
            header::LOCATION,
            "https://elsewhere.invalid/".parse().unwrap(),
        );
    }
    response
}

async fn handle(
    State(fake): State<Arc<Fake>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let host = headers
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    let signed = headers
        .get(header::AUTHORIZATION)
        .and_then(|h| h.to_str().ok())
        .is_some_and(|a| a.starts_with("AWS4-HMAC-SHA256 Credential=key-id/"));
    let path = uri.path().to_owned();
    lock(&fake.seen).push(Seen {
        method: method.clone(),
        host: host.clone(),
        path: path.clone(),
        signed,
    });
    let held = lock(&fake.hold).take();
    if let Some(arrived) = held {
        let (release, wait) = oneshot::channel();
        let _ = arrived.send(release);
        let _ = tokio::time::timeout(Duration::from_secs(5), wait).await;
    }
    let delay = *lock(&fake.delay);
    tokio::time::sleep(delay).await;
    let key = if host.starts_with(&format!("{BUCKET}.")) {
        path.strip_prefix('/')
    } else {
        path.strip_prefix(&format!("/{BUCKET}/"))
    };
    let Some(key) = key.map(str::to_owned) else {
        return error(404, "NoSuchBucket");
    };
    let fault = lock(&fake.faults).pop_front();
    if let Some(fault) = fault {
        if fault.commit && method == Method::PUT {
            lock(&fake.objects).insert(key, body);
        }
        return error(fault.status, fault.code);
    }
    match method {
        Method::GET => {
            let found = lock(&fake.objects).get(&key).cloned();
            match found {
                Some(body) => (
                    [
                        (header::ETAG, "\"e\""),
                        (header::LAST_MODIFIED, "Wed, 01 Jan 2025 00:00:00 GMT"),
                    ],
                    body,
                )
                    .into_response(),
                None if *lock(&fake.absent) == Absent::Denied => error(403, "AccessDenied"),
                None => error(404, "NoSuchKey"),
            }
        }
        Method::PUT => {
            let create = headers
                .get(header::IF_NONE_MATCH)
                .is_some_and(|v| v.as_bytes() == b"*");
            let cond = *lock(&fake.cond);
            if create && cond == Cond::Reject {
                return error(501, "NotImplemented");
            }
            {
                let mut objects = lock(&fake.objects);
                if create && cond == Cond::Honor && objects.contains_key(&key) {
                    return error(412, "PreconditionFailed");
                }
                objects.insert(key, body);
            }
            ([(header::ETAG, "\"e\"")], "").into_response()
        }
        _ => error(405, "MethodNotAllowed"),
    }
}

/// Accepts TLS connections for axum; a failed handshake is skipped.
struct Tls {
    tcp: TcpListener,
    acceptor: TlsAcceptor,
}

impl axum::serve::Listener for Tls {
    type Io = TlsStream<TcpStream>;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            let Ok((tcp, addr)) = self.tcp.accept().await else {
                continue;
            };
            let handshake = tokio::time::timeout(Duration::from_secs(5), self.acceptor.accept(tcp));
            if let Ok(Ok(tls)) = handshake.await {
                return (tls, addr);
            }
        }
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        self.tcp.local_addr()
    }
}

pub(super) struct Server {
    pub(super) fake: Arc<Fake>,
    addr: SocketAddr,
    cert: CertificateDer<'static>,
}

fn certificate(names: &[&str]) -> (CertificateDer<'static>, PrivateKeyDer<'static>) {
    let names = names.iter().map(|n| (*n).to_owned()).collect::<Vec<_>>();
    let cert = rcgen::generate_simple_self_signed(names).unwrap();
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(cert.signing_key.serialize_der()));
    (cert.cert.der().clone(), key)
}

pub(super) async fn server() -> Server {
    let (cert, key) = certificate(&["localhost", "repairs.localhost"]);
    let config = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(vec![cert.clone()], key)
    .unwrap();
    let fake = Arc::new(Fake {
        objects: Mutex::default(),
        cond: Mutex::new(Cond::Honor),
        absent: Mutex::new(Absent::NoSuchKey),
        faults: Mutex::default(),
        delay: Mutex::default(),
        seen: Mutex::default(),
        hold: Mutex::default(),
    });
    let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = tcp.local_addr().unwrap();
    let app = axum::Router::new()
        .fallback(handle)
        .with_state(Arc::clone(&fake));
    let listener = Tls {
        tcp,
        acceptor: TlsAcceptor::from(Arc::new(config)),
    };
    tokio::spawn(async move { axum::serve(listener, app).await });
    Server { fake, addr, cert }
}

impl Server {
    fn settings(&self) -> Par2Bucket {
        Par2Bucket {
            enabled: true,
            endpoint: format!("https://localhost:{}", self.addr.port()),
            bucket: BUCKET.into(),
            access_key_id: Secret("key-id".into()),
            secret_access_key: Secret("key-secret".into()),
            ..Par2Bucket::default()
        }
    }

    /// A client trusting `roots` that finds every test name on the server.
    fn connect_trusting(&self, settings: &Par2Bucket, roots: &[CertificateDer<'static>]) -> Bucket {
        let addr = self.addr;
        let roots: Vec<_> = roots
            .iter()
            .map(|c| reqwest::Certificate::from_der(c).unwrap())
            .collect();
        Bucket::connect_with(settings, move |b| {
            ["localhost", "repairs.localhost", "other.localhost"]
                .into_iter()
                .fold(b.tls_certs_only(roots), |b, name| b.resolve(name, addr))
        })
        .unwrap()
    }

    pub(super) fn connect(&self) -> Bucket {
        self.connect_trusting(&self.settings(), std::slice::from_ref(&self.cert))
    }
}

fn key(name: &str) -> Key {
    Key::new(name).unwrap()
}

#[tokio::test]
async fn the_test_finds_create_only_writes_and_writes_only_below_probe() {
    for path_style in [true, false] {
        let server = server().await;
        let settings = Par2Bucket {
            path_style,
            ..server.settings()
        };
        let bucket = server.connect_trusting(&settings, std::slice::from_ref(&server.cert));
        assert_eq!(bucket.destination().prefix, "infinidysk/");
        let probe = bucket.probe().await;
        assert!(probe.ok, "{probe:?}");
        assert_eq!(probe.conditional_writes, Conditional::Supported);
        assert_eq!(probe.write_mode, Some(WriteMode::Conditional));
        assert_eq!(probe.objects_left, 1);
        let keys = server.fake.keys();
        assert_eq!(keys.len(), 1);
        assert!(keys[0].starts_with("infinidysk/probe/"), "{keys:?}");
        let seen = server.fake.seen();
        assert!(seen.iter().all(|s| s.signed), "{seen:?}");
        assert!(seen.iter().all(|s| s.method != Method::DELETE));
        let port = server.addr.port();
        let (host, path) = if path_style {
            (
                format!("localhost:{port}"),
                format!("/{BUCKET}/{}", keys[0]),
            )
        } else {
            (
                format!("{BUCKET}.localhost:{port}"),
                format!("/{}", keys[0]),
            )
        };
        assert!(
            seen.iter().all(|s| s.host == host && s.path == path),
            "{seen:?}"
        );
    }
}

#[tokio::test]
async fn without_create_only_writes_the_test_needs_a_clear_miss() {
    let server = server().await;
    *lock(&server.fake.cond) = Cond::Ignore;
    let probe = server.connect().probe().await;
    assert!(probe.ok, "{probe:?}");
    assert_eq!(probe.conditional_writes, Conditional::Ignored);
    assert_eq!(probe.write_mode, Some(WriteMode::CheckThenWrite));
    assert_eq!(probe.objects_left, 2);

    let server = super::tests::server().await;
    *lock(&server.fake.cond) = Cond::Reject;
    *lock(&server.fake.absent) = Absent::Denied;
    let probe = server.connect().probe().await;
    assert!(!probe.ok);
    assert_eq!(probe.conditional_writes, Conditional::Rejected);
    assert_eq!(probe.write_mode, None);
    assert_eq!(probe.problem, Some(Problem::AbsenceUnclear));
    assert_eq!(
        probe.steps.last().map(|s| s.name),
        Some(StepName::AbsentRead)
    );
}

#[tokio::test]
async fn the_test_never_falls_back_after_a_refused_login() {
    let server = server().await;
    server.fake.fault(403, "InvalidAccessKeyId");
    let probe = server.connect().probe().await;
    assert_eq!(probe.problem, Some(Problem::Credentials));
    assert_eq!(probe.conditional_writes, Conditional::Untested);
    assert_eq!(probe.steps.len(), 1);
    assert_eq!(server.fake.keys(), Vec::<String>::new());
}

#[tokio::test]
async fn a_store_is_accepted_only_after_a_matching_read_back() {
    let server = server().await;
    let bucket = server.connect();
    assert_eq!(bucket.transfers().last_success_at, None);
    let body = Bytes::from_static(b"repaired article");
    for mode in [WriteMode::Conditional, WriteMode::CheckThenWrite] {
        let k = key(&format!("v1/patch/{mode:?}"));
        assert_eq!(
            bucket.store(mode, &k, body.clone()).await,
            Ok(Stored::Created)
        );
        assert_eq!(
            bucket.store(mode, &k, body.clone()).await,
            Ok(Stored::AlreadyPresent)
        );
        // Another writer's object at the key is reported, never replaced.
        let other = Bytes::from_static(b"repaired articlX");
        assert_eq!(bucket.store(mode, &k, other).await, Err(Problem::Mismatch));
        let stored = bucket.get(Lane::Background, &k, 1024, None).await;
        assert_eq!(stored, Ok(Some(body.clone())));
    }
    // Each mode uploads once and reads four times, including the two duplicate
    // checks. Rejected conditional writes do not count as accepted uploads.
    let totals = bucket.clone().transfers();
    assert_eq!(totals.uploaded_bytes, 2 * body.len() as u64);
    assert_eq!(totals.downloaded_bytes, 8 * body.len() as u64);
    assert!(totals.last_success_at.is_some());
}

#[tokio::test]
async fn a_lost_reply_is_settled_by_reading_the_exact_key() {
    let server = server().await;
    let bucket = server.connect();
    for mode in [WriteMode::Conditional, WriteMode::CheckThenWrite] {
        if mode == WriteMode::CheckThenWrite {
            server.fake.fault(404, "NoSuchKey");
        }
        // The server persisted the bytes but the client lost the success response.
        lock(&server.fake.faults).push_back(Fault {
            status: 500,
            code: "InternalError",
            commit: true,
        });
        let k = key(&format!("v1/patch/lost-{mode:?}"));
        let stored = bucket.store(mode, &k, Bytes::from_static(b"article")).await;
        assert_eq!(stored, Ok(Stored::AlreadyPresent));
        let seen = server.fake.seen();
        let last = &seen[seen.len() - 2..];
        assert_eq!(last[0].method, Method::PUT);
        assert_eq!(last[1].method, Method::GET);
        assert_eq!(last[0].path, last[1].path);
        assert_eq!(
            seen.iter()
                .filter(|r| r.method == Method::PUT && r.path == last[0].path)
                .count(),
            1
        );
    }
    // Nothing was stored this time: the failure stays.
    server.fake.fault(503, "SlowDown");
    let other = key("v1/patch/other");
    let put = bucket
        .put(&other, Bytes::new(), object_store::PutMode::Create)
        .await;
    assert_eq!(put, Err(Problem::Throttled));
}

#[tokio::test]
async fn reads_are_bounded_and_only_no_such_key_is_missing() {
    let server = server().await;
    let bucket = server.connect();
    let k = key("v1/patch/a");
    assert_eq!(
        bucket
            .put(
                &k,
                Bytes::from_static(&[7; 100]),
                object_store::PutMode::Create
            )
            .await,
        Ok(Put::Written)
    );
    assert_eq!(
        bucket.get(Lane::Playback, &k, 99, None).await,
        Err(Problem::TooLarge)
    );
    assert!(
        bucket
            .get(Lane::Playback, &k, 100, None)
            .await
            .unwrap()
            .is_some()
    );
    let absent = key("v1/patch/b");
    assert_eq!(
        bucket.get(Lane::Playback, &absent, 100, None).await,
        Ok(None)
    );
    for (status, code, problem) in [
        (404, "", Problem::Ambiguous),
        (404, "NoSuchBucket", Problem::NoBucket),
        (403, "AccessDenied", Problem::Permission),
        (403, "NoSuchKey", Problem::Permission),
        (404, "OversizedError", Problem::Network),
        (403, "RequestTimeTooSkewed", Problem::Clock),
        (400, "AuthorizationHeaderMalformed", Problem::Region),
        // Reported, never followed: the location points elsewhere.
        (301, "PermanentRedirect", Problem::Redirect),
        (507, "", Problem::Capacity),
    ] {
        // A 5xx answer is retried once on the playback lane.
        let attempts = if status >= 500 { 2 } else { 1 };
        for _ in 0..attempts {
            server.fake.fault(status, code);
        }
        let read = bucket.get(Lane::Playback, &absent, 100, None).await;
        assert_eq!(read, Err(problem), "{status} {code}");
        assert!(lock(&server.fake.faults).is_empty(), "{status} {code}");
    }
}

#[tokio::test]
async fn playback_reads_stop_at_their_deadline() {
    let server = server().await;
    let bucket = server.connect();
    *lock(&server.fake.delay) = Duration::from_secs(4);
    let k = key("v1/patch/slow");
    let started = Instant::now();
    let deadline = Some(started + Duration::from_millis(300));
    assert_eq!(
        bucket.get(Lane::Playback, &k, 10, deadline).await,
        Err(Problem::Timeout)
    );
    assert!(started.elapsed() < Duration::from_secs(1));
    let started = Instant::now();
    assert_eq!(
        bucket.get(Lane::Playback, &k, 10, None).await,
        Err(Problem::Timeout)
    );
    let waited = started.elapsed();
    assert!(
        waited >= Lane::Playback.first_byte() && waited < Duration::from_secs(3),
        "{waited:?}"
    );
}

#[tokio::test]
async fn untrusted_or_misnamed_certificates_fail_as_tls_problems() {
    let server = server().await;
    let (stranger, _) = certificate(&["localhost"]);
    let bucket = server.connect_trusting(&server.settings(), &[stranger]);
    let read = bucket.get(Lane::Background, &key("a"), 10, None).await;
    assert_eq!(read, Err(Problem::TlsUntrusted));

    let settings = Par2Bucket {
        endpoint: format!("https://other.localhost:{}", server.addr.port()),
        ..server.settings()
    };
    let bucket = server.connect_trusting(&settings, std::slice::from_ref(&server.cert));
    let read = bucket.get(Lane::Background, &key("a"), 10, None).await;
    assert_eq!(read, Err(Problem::TlsName));
    assert!(server.fake.seen().is_empty());
}

#[tokio::test]
async fn markers_are_written_outside_probe_and_checked_by_digest() {
    let server = server().await;
    let bucket = server.connect();
    let marker = bucket.write_marker(WriteMode::Conditional).await.unwrap();
    assert!(marker.key.as_str().starts_with("marker/"));
    assert_eq!(bucket.check_marker(Lane::Playback, &marker).await, Ok(()));
    let full = format!("infinidysk/{}", marker.key.as_str());
    lock(&server.fake.objects).insert(full.clone(), Bytes::from_static(b"changed"));
    assert_eq!(
        bucket.check_marker(Lane::Playback, &marker).await,
        Err(Problem::Mismatch)
    );
    lock(&server.fake.objects).remove(&full);
    assert_eq!(
        bucket.check_marker(Lane::Playback, &marker).await,
        Err(Problem::Missing)
    );
}

#[tokio::test]
async fn a_check_reuses_a_saved_secret_only_for_the_saved_destination() {
    let server = server().await;
    let saved = server.settings();
    let connect =
        |s: &Par2Bucket| Ok(server.connect_trusting(s, std::slice::from_ref(&server.cert)));
    let mut draft = saved.clone();
    draft.access_key_id = Secret(crate::config::MASK.into());
    draft.secret_access_key = Secret(crate::config::MASK.into());
    let revision = uuid::Uuid::new_v4();
    let check = api::check(draft.clone(), &saved, revision, connect).await;
    let check = check.unwrap_or_else(|_| panic!("masked keys for the saved destination"));
    assert!(check.probe.ok);
    assert_eq!(check.revision, revision);
    assert_eq!(check.fingerprint, api::fingerprint(&saved));

    draft.bucket = "elsewhere".into();
    let moved = api::check(draft, &saved, revision, connect).await;
    assert!(
        matches!(moved, Err(crate::admin::Fail::Setting(path, _)) if path == "par2_bucket.access_key_id")
    );
    // Create, read back, repeat, read back; nothing for the moved draft.
    assert_eq!(server.fake.seen().len(), 4);
}

const PROXY_CHILD: &str = "INFINIDYSK_TEST_BUCKET_PROXY_CHILD";

/// `HTTPS_PROXY` and `ALL_PROXY` are process-wide, so a child process sets them.
#[test]
fn environment_proxies_are_never_used() {
    if std::env::var_os(PROXY_CHILD).is_some() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let server = server().await;
            let probe = server.connect().probe().await;
            assert!(probe.ok, "{probe:?}");
        });
        return;
    }
    let proxy = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    proxy.set_nonblocking(true).unwrap();
    let url = format!("http://{}", proxy.local_addr().unwrap());
    let mut child = std::process::Command::new(std::env::current_exe().unwrap());
    child
        .args([
            "--exact",
            "repair::bucket::tests::environment_proxies_are_never_used",
        ])
        .env(PROXY_CHILD, "1");
    for name in ["HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy"] {
        child.env(name, &url);
    }
    child.env_remove("NO_PROXY").env_remove("no_proxy");
    let output = child.output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("1 passed"), "{stdout}");
    assert_eq!(
        proxy.accept().map(|_| ()).unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
}
