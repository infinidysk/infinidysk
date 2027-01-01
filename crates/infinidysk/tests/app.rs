//! The server answers the SAB API, the admin API and `WebDAV` on one port, applies settings
//! live and shuts down on cancel.
#![allow(clippy::unwrap_used)] // Test helpers outside `#[test]` fns; panics are the assertions.

use std::net::SocketAddr;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Json;
use axum::extract::{Request, State};
use infinidysk::app::{Boot, Exit, serve};
use infinidysk_core::{ItemId, ItemKind, JobId};
use infinidysk_db::{HistoryEntry, Item, JobStatus};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_util::sync::CancellationToken;

const NZB: &str = r#"<?xml version="1.0"?><nzb><file poster="p" date="0" subject="a.mkv"><groups><group>a.b</group></groups><segments><segment bytes="100" number="1">a@b</segment></segments></file></nzb>"#;

/// Sends one raw HTTP/1.1 request; returns the status line and body.
async fn send(addr: SocketAddr, request: &str) -> (String, String) {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).await.unwrap();
    let (head, body) = response.split_once("\r\n\r\n").unwrap();
    (head.lines().next().unwrap().to_owned(), body.to_owned())
}

async fn status(addr: SocketAddr, request: &str) -> String {
    send(addr, request).await.0
}

fn admin_request(method: &str, path: &str, body: &str) -> String {
    format!(
        "{method} {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\nX-Api-Key: adminkey\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
}

type Server = tokio::task::JoinHandle<anyhow::Result<Exit>>;

/// Starts a fresh install with the `WebDAV` password `pw`, admin key `adminkey` and SAB
/// key `sabkey`; also returns its database URL.
async fn start() -> (SocketAddr, CancellationToken, Server, String) {
    start_from(None).await
}

/// Like [`start`], beside a C# `/config` whose `db.sqlite` holds `csharp_db`.
async fn start_from(csharp_db: Option<&[u8]>) -> (SocketAddr, CancellationToken, Server, String) {
    start_with(csharp_db, []).await
}

/// Like [`start_from`], with more environment variables.
async fn start_with(
    csharp_db: Option<&[u8]>,
    extra: impl IntoIterator<Item = (&str, String)>,
) -> (SocketAddr, CancellationToken, Server, String) {
    launch(csharp_db, extra, false).await
}

/// Like [`start_with`], with the API browser switched on or off.
async fn launch(
    csharp_db: Option<&[u8]>,
    extra: impl IntoIterator<Item = (&str, String)>,
    api_docs: bool,
) -> (SocketAddr, CancellationToken, Server, String) {
    let path = std::env::temp_dir().join(format!("infinidysk-app-{}.sqlite", ItemId::new()));
    launch_at(path, csharp_db, extra, api_docs).await
}

/// Like [`launch`], on the database at `path`, which may already exist.
async fn launch_at(
    path: std::path::PathBuf,
    csharp_db: Option<&[u8]>,
    extra: impl IntoIterator<Item = (&str, String)>,
    api_docs: bool,
) -> (SocketAddr, CancellationToken, Server, String) {
    if let Some(data) = csharp_db {
        std::fs::create_dir_all(path.with_extension("config")).unwrap();
        std::fs::write(path.with_extension("config").join("db.sqlite"), data).unwrap();
    }
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let boot = Boot {
        listen: addr,
        database_url: format!("sqlite:{}", path.display()),
        database_source: infinidysk::database::Source::Env,
        uid: 0,
        gid: 0,
        trace_minutes: 0,
        metrics_path: path.with_extension("metrics.sqlite"),
        log_dir: path.with_extension("logs"),
        home: path.with_extension("config"),
        config_dir: path.with_extension("config"),
        ffprobe: "ffprobe".to_owned(),
        api_docs,
    };
    // No providers: a fresh install starts and is configured from the UI.
    let vars = [
        ("INFINIDYSK__WEBDAV__PASSWORD".to_owned(), "pw".to_owned()),
        (
            "INFINIDYSK__AUTH__API_KEY".to_owned(),
            "adminkey".to_owned(),
        ),
        ("INFINIDYSK__SAB__API_KEY".to_owned(), "sabkey".to_owned()),
    ]
    .into_iter()
    .chain(extra.into_iter().map(|(k, v)| (k.to_owned(), v)))
    .collect::<Vec<_>>();
    let cancel = CancellationToken::new();
    let database_url = boot.database_url.clone();
    let server = tokio::spawn({
        let cancel = cancel.clone();
        async move { serve(listener, &boot, vars, cancel).await }
    });
    (addr, cancel, server, database_url)
}

/// The response head, lowercased, and the body as bytes.
async fn exchange(addr: SocketAddr, request: &str) -> (String, Vec<u8>) {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut response = Vec::new();
    stream.read_to_end(&mut response).await.unwrap();
    let end = response.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let head = String::from_utf8(response[..end].to_vec()).unwrap();
    (head.to_ascii_lowercase(), response[end + 4..].to_vec())
}

#[tokio::test]
async fn serves_the_api_browser_only_when_switched_on() {
    let get = |path: &str, key: &str| {
        format!("GET {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n{key}\r\n")
    };
    let admin = "X-Api-Key: adminkey\r\n";
    for api_docs in [false, true] {
        let (addr, cancel, server, _) = launch(None, [], api_docs).await;
        let (_, body) = send(addr, &admin_request("GET", "/api/v1/status", "")).await;
        assert_eq!(
            serde_json::from_str::<Value>(&body).unwrap()["api_docs"],
            api_docs
        );
        if api_docs {
            // A browser without a session goes to the sign-in form; scripts get a 401.
            let (head, _) = exchange(addr, &get("/api/v1/docs", "")).await;
            assert!(head.starts_with("http/1.1 303 see other"), "{head}");
            assert!(head.contains("\r\nlocation: /\r\n"), "{head}");
            let anonymous = get("/api/v1/docs/scalar.js", "");
            assert_eq!(status(addr, &anonymous).await, "HTTP/1.1 401 Unauthorized");

            let (head, page) = exchange(addr, &get("/api/v1/docs", admin)).await;
            assert!(head.starts_with("http/1.1 200 ok"), "{head}");
            assert!(
                head.contains("content-security-policy: default-src 'self'"),
                "{head}"
            );
            let page = String::from_utf8(page).unwrap();
            assert!(page.contains("/api/v1/docs/scalar.js?v="), "{page}");
            assert!(page.contains("/api/v1/docs/boot.js"), "{page}");
            let (head, script) = exchange(addr, &get("/api/v1/docs/scalar.js", admin)).await;
            assert!(head.contains("content-encoding: gzip"), "{head}");
            assert!(head.contains("cache-control: private,"), "{head}");
            assert_eq!(script[..2], [0x1f, 0x8b]);
            let (head, _) = exchange(addr, &get("/api/v1/docs/boot.js", admin)).await;
            assert!(head.starts_with("http/1.1 200 ok"), "{head}");
            let (_, sab) = send(addr, &get("/api/v1/docs/sab.json", admin)).await;
            let sab: Value = serde_json::from_str(&sab).unwrap();
            assert_eq!(sab["info"]["title"], "SABnzbd API");

            // No path under /api/v1/docs reaches WebDAV and its password prompt.
            let (head, _) = exchange(addr, &get("/api/v1/docs/", "")).await;
            assert!(head.starts_with("http/1.1 308"), "{head}");
            assert!(head.contains("\r\nlocation: /api/v1/docs\r\n"), "{head}");
            let missing = get("/api/v1/docs/missing.js", "");
            assert_eq!(status(addr, &missing).await, "HTTP/1.1 401 Unauthorized");
            let missing = get("/api/v1/docs/missing.js", admin);
            assert_eq!(status(addr, &missing).await, "HTTP/1.1 404 Not Found");
        } else {
            for path in [
                "/api/v1/docs",
                "/api/v1/docs/",
                "/api/v1/docs/scalar.js",
                "/api/v1/docs/boot.js",
                "/api/v1/docs/sab.json",
            ] {
                assert_eq!(
                    status(addr, &get(path, admin)).await,
                    "HTTP/1.1 404 Not Found"
                );
            }
        }
        cancel.cancel();
        server.await.unwrap().unwrap();
    }
}

#[tokio::test]
async fn unknown_admin_api_paths_answer_json_404_instead_of_a_webdav_challenge() {
    use reqwest::{Method, StatusCode, header};

    let (addr, cancel, server, _) = start().await;
    let base = format!("http://{addr}");
    let http = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap();
    let propfind = Method::from_bytes(b"PROPFIND").unwrap();
    // admin:pw
    let webdav_basic = "Basic YWRtaW46cHc=";

    // Authenticated callers get JSON 404 (no Basic challenge) for every unmatched `/api/v1` path.
    for (method, path) in [
        (Method::GET, "/api/v1/does-not-exist"),
        (Method::POST, "/api/v1/does-not-exist"),
        (propfind.clone(), "/api/v1/does-not-exist"),
        (Method::GET, "/api/v1"),
        (Method::GET, "/api/v1/"),
        (Method::GET, "/api/v1/files/123/does-not-exist"),
    ] {
        let res = http
            .request(method.clone(), format!("{base}{path}"))
            .header("X-Api-Key", "adminkey")
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::NOT_FOUND, "{method} {path}");
        assert!(
            !res.headers().contains_key(header::WWW_AUTHENTICATE),
            "{method} {path}: {:?}",
            res.headers()
        );
        assert!(
            res.headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .is_some_and(|v| v.starts_with("application/json")),
            "{method} {path}: {:?}",
            res.headers()
        );
        let body: Value = res.json().await.unwrap();
        assert_eq!(body, json!({ "error": "not found" }), "{method} {path}");
    }

    let head = http
        .head(format!("{base}/api/v1/does-not-exist"))
        .header("X-Api-Key", "adminkey")
        .send()
        .await
        .unwrap();
    assert_eq!(head.status(), StatusCode::NOT_FOUND);
    assert!(!head.headers().contains_key(header::WWW_AUTHENTICATE));
    assert!(head.bytes().await.unwrap().is_empty());

    // Send valid WebDAV Basic credentials alongside the admin key so the old WebDAV fallback
    // would have answered `200 OK` with `DAV: 1` instead of stopping at its Basic challenge.
    let options = http
        .request(Method::OPTIONS, format!("{base}/api/v1/does-not-exist"))
        .header("X-Api-Key", "adminkey")
        .header(header::AUTHORIZATION, webdav_basic)
        .send()
        .await
        .unwrap();
    assert_eq!(options.status(), StatusCode::NOT_FOUND);
    assert!(!options.headers().contains_key(header::WWW_AUTHENTICATE));
    assert!(!options.headers().contains_key("dav"));
    assert_eq!(
        options.json::<Value>().await.unwrap(),
        json!({ "error": "not found" })
    );

    // Bearer tokens and session cookies behave like X-Api-Key.
    let bearer = http
        .get(format!("{base}/api/v1/does-not-exist"))
        .header(header::AUTHORIZATION, "Bearer adminkey")
        .send()
        .await
        .unwrap();
    assert_eq!(bearer.status(), StatusCode::NOT_FOUND);
    assert!(!bearer.headers().contains_key(header::WWW_AUTHENTICATE));
    assert_eq!(
        bearer.json::<Value>().await.unwrap(),
        json!({ "error": "not found" })
    );

    let setup = http
        .post(format!("{base}/api/v1/auth/setup"))
        .json(&json!({"username": "admin", "password": "password1"}))
        .send()
        .await
        .unwrap();
    assert_eq!(setup.status(), StatusCode::NO_CONTENT);
    let session = setup
        .headers()
        .get(header::SET_COOKIE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .expect("setup sets a session cookie")
        .to_owned();
    let cookie = http
        .get(format!("{base}/api/v1/does-not-exist"))
        .header(header::COOKIE, session)
        .send()
        .await
        .unwrap();
    assert_eq!(cookie.status(), StatusCode::NOT_FOUND);
    assert!(!cookie.headers().contains_key(header::WWW_AUTHENTICATE));
    assert_eq!(
        cookie.json::<Value>().await.unwrap(),
        json!({ "error": "not found" })
    );

    // Without admin credentials (including with WebDAV Basic credentials), answer JSON 401.
    for auth_header in [None, Some(webdav_basic)] {
        for (method, path) in [
            (Method::GET, "/api/v1/does-not-exist"),
            (Method::POST, "/api/v1/does-not-exist"),
            (Method::GET, "/api/v1"),
            (Method::GET, "/api/v1/"),
        ] {
            let mut req = http.request(method.clone(), format!("{base}{path}"));
            if let Some(value) = auth_header {
                req = req.header(header::AUTHORIZATION, value);
            }
            let res = req.send().await.unwrap();
            assert_eq!(res.status(), StatusCode::UNAUTHORIZED, "{method} {path}");
            assert!(
                !res.headers().contains_key(header::WWW_AUTHENTICATE),
                "{method} {path}: {:?}",
                res.headers()
            );
            assert!(
                res.headers()
                    .get(header::CONTENT_TYPE)
                    .and_then(|v| v.to_str().ok())
                    .is_some_and(|v| v.starts_with("application/json")),
                "{method} {path}: {:?}",
                res.headers()
            );
            let body: Value = res.json().await.unwrap();
            assert_eq!(body, json!({ "error": "not signed in" }), "{method} {path}");
        }
    }

    // Existing admin routes, public auth routes, and WebDAV outside `/api/v1` keep working.
    let wrong_method = http
        .delete(format!("{base}/api/v1/status"))
        .header("X-Api-Key", "adminkey")
        .send()
        .await
        .unwrap();
    assert_eq!(wrong_method.status(), StatusCode::METHOD_NOT_ALLOWED);
    let allow = wrong_method
        .headers()
        .get(header::ALLOW)
        .and_then(|v| v.to_str().ok())
        .expect("405 carries an Allow header")
        .to_ascii_lowercase();
    assert!(allow.contains("get") && allow.contains("head"), "{allow}");

    let public_auth = http
        .get(format!("{base}/api/v1/auth"))
        .send()
        .await
        .unwrap();
    assert_eq!(public_auth.status(), StatusCode::OK);

    let dav_root = http
        .request(propfind, format!("{base}/"))
        .header("Depth", "0")
        .send()
        .await
        .unwrap();
    assert_eq!(dav_root.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        dav_root
            .headers()
            .get(header::WWW_AUTHENTICATE)
            .and_then(|v| v.to_str().ok()),
        Some("Basic realm=\"infinidysk\"")
    );

    cancel.cancel();
    tokio::time::timeout(Duration::from_secs(10), server)
        .await
        .expect("server stopped in time")
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn a_refused_postgres_login_stops_startup_without_the_password() {
    // Short, and in none of the fixed texts.
    const SHORT: &str = "qz7";
    let postgres = infinidysk_testkit::FakePostgres::start(infinidysk_testkit::Login::Reject {
        code: "28P01".to_owned(),
        message: format!("password {SHORT} is wrong"),
    })
    .await
    .unwrap();
    let path = std::env::temp_dir().join(format!("infinidysk-app-{}", ItemId::new()));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let boot = Boot {
        listen: listener.local_addr().unwrap(),
        // Pinned against `PGSSLMODE` and `PGHOSTADDR`.
        database_url: format!(
            "postgres://user:{SHORT}@{}/db?sslmode=disable&hostaddr=127.0.0.1",
            postgres.addr()
        ),
        database_source: infinidysk::database::Source::Env,
        uid: 0,
        gid: 0,
        trace_minutes: 0,
        metrics_path: path.join("metrics.sqlite"),
        log_dir: path.join("logs"),
        home: path.clone(),
        config_dir: path.join("csharp"),
        ffprobe: "ffprobe".to_owned(),
        api_docs: false,
    };
    let result = serve(listener, &boot, Vec::new(), CancellationToken::new()).await;
    let _ = std::fs::remove_dir_all(&path);
    let error = result.expect_err("the login is refused");
    // `main` prints the Debug form.
    let shown = format!("{error:#} | {error:?}");
    assert!(shown.contains("opening the database"), "{shown}");
    assert!(
        shown.contains("rejected the user name or password"),
        "{shown}"
    );
    assert!(!shown.contains(SHORT), "{shown}");
}

#[tokio::test]
async fn a_failed_csharp_import_serves_only_the_ui_and_why() {
    let (addr, cancel, server, _) = start_from(Some(b"not a database")).await;
    let request = |method: &str, path: &str| {
        format!(
            "{method} {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\nContent-Length: 0\r\n\r\n"
        )
    };
    let failed = wait_for_failed_import(addr).await;
    assert_eq!(failed["state"], "failed");
    assert!(failed["error"].is_string());
    // Arrs and media servers wait instead of acting on an empty install.
    for (method, path) in [
        ("GET", "/api?mode=queue"),
        ("PROPFIND", "/"),
        ("GET", "/api/v1/auth"),
    ] {
        assert_eq!(
            status(addr, &request(method, path)).await,
            "HTTP/1.1 503 Service Unavailable",
            "{method} {path}"
        );
    }
    let (code, body) = send(addr, &request("GET", "/overview")).await;
    assert_eq!(code, "HTTP/1.1 200 OK");
    assert!(body.starts_with("<!doctype html>"));
    let (code, body) = send(addr, &request("GET", "/healthz")).await;
    assert_eq!(code, "HTTP/1.1 503 Service Unavailable");
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap(),
        json!({"status": "unhealthy", "checks": {"import": "fail"}})
    );
    assert!(infinidysk::healthcheck::probe(addr).await.is_err());

    // A retry runs the import again; it fails the same way here.
    let retry = request("POST", "/api/v1/upgrade/retry");
    assert_eq!(status(addr, &retry).await, "HTTP/1.1 202 Accepted");
    assert_eq!(wait_for_failed_import(addr).await["state"], "failed");
    cancel.cancel();
    server.await.unwrap().unwrap();
}

async fn wait_for_failed_import(addr: SocketAddr) -> Value {
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let (code, body) = send(
                addr,
                "GET /api/v1/upgrade/status HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
            )
            .await;
            assert_eq!(code, "HTTP/1.1 200 OK");
            let status: Value = serde_json::from_str(&body).unwrap();
            if status["state"] == "failed" {
                return status;
            }
            assert_eq!(status["state"], "importing");
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn a_restart_request_stops_the_server_for_a_restart() {
    let (addr, _cancel, server, _) = start().await;
    let (code, _) = send(addr, &admin_request("POST", "/api/v1/restart", "")).await;
    assert_eq!(code, "HTTP/1.1 202 Accepted");
    assert_eq!(server.await.unwrap().unwrap(), Exit::Restart);
}

/// A build that is no release never replaces its own binary, and says what to do instead.
#[tokio::test]
async fn a_test_build_says_how_it_is_updated() {
    let (addr, cancel, server, _) = start().await;
    let (code, body) = send(addr, &admin_request("GET", "/api/v1/update", "")).await;
    assert_eq!(code, "HTTP/1.1 200 OK");
    let view: Value = serde_json::from_str(&body).unwrap();
    // A test run inside a container reports the container first. A build that names its
    // commit and holds a release key counts as a release, which this binary in `target/`
    // is not installed as.
    let reason = view["reason"].as_str().unwrap();
    let expected = matches!(reason, "test_build" | "container" | "not_archive");
    assert!(expected, "{reason}");
    assert_ne!(view["method"], "in_app");
    assert!(
        view["advice"]
            .as_str()
            .is_some_and(|advice| !advice.is_empty())
    );
    assert_eq!(view["offered"], Value::Null);
    cancel.cancel();
    server.await.unwrap().unwrap();
}

/// After an import from 1.x, the System page lists 1.x data still on disk; signed in only.
#[tokio::test]
async fn lists_1x_data_left_after_the_import() {
    let (addr, cancel, server, database_url) = start().await;
    let get = admin_request("GET", "/api/v1/upgrade/leftovers", "");
    let (code, body) = send(addr, &get).await;
    assert_eq!(code, "HTTP/1.1 200 OK");
    let view: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(view["imported"], false);
    assert_eq!(view["present"], false);

    let config = std::path::PathBuf::from(database_url.trim_start_matches("sqlite:"))
        .with_extension("config");
    std::fs::create_dir_all(config.join("blobs")).unwrap();
    std::fs::write(config.join("db.sqlite"), vec![1u8; 8192]).unwrap();
    // Not imported from 1.x: a db.sqlite there means nothing.
    let (_, body) = send(addr, &get).await;
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap()["present"],
        false
    );

    let db = infinidysk_db::Db::connect(&database_url).await.unwrap();
    db.write_config(
        &[("upgrade.state", "\"done\""), ("upgrade.report", "\"r\"")],
        &[],
    )
    .await
    .unwrap();
    let (_, body) = send(addr, &get).await;
    let view: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(view["imported"], true);
    assert_eq!(view["present"], true);
    assert!(view["scan"].is_null());

    db.write_config(&[("upgrade.handoff_jobs", "true")], &[])
        .await
        .unwrap();
    db.close().await;
    let scan = admin_request("POST", "/api/v1/upgrade/leftovers/scan", "");
    let (code, body) = send(addr, &scan).await;
    assert_eq!(code, "HTTP/1.1 200 OK");
    let view: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(view["scan"]["gone"], false);
    assert!(view["scan"]["bytes"].as_u64().unwrap() > 0);

    // Dismissing the notice leaves the import report's own notice alone.
    let dismiss = admin_request("POST", "/api/v1/upgrade/leftovers/dismiss", "");
    assert_eq!(status(addr, &dismiss).await, "HTTP/1.1 204 No Content");
    let (_, body) = send(addr, &get).await;
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap()["dismissed"],
        true
    );
    let report = admin_request("GET", "/api/v1/upgrade/report", "");
    let (_, body) = send(addr, &report).await;
    assert_eq!(serde_json::from_str::<Value>(&body).unwrap()["seen"], false);

    // A library folder inside `blobs` makes it 2.x data.
    let library = config.join("blobs/library");
    std::fs::create_dir_all(&library).unwrap();
    let (_, body) = send(addr, &admin_request("GET", "/api/v1/settings", "")).await;
    let mut settings = serde_json::from_str::<Value>(&body).unwrap()["settings"].take();
    settings["imports"]["library_dirs"] = json!([{ "path": library, "arr_path": "" }]);
    let put = admin_request("PUT", "/api/v1/settings", &settings.to_string());
    assert_eq!(status(addr, &put).await, "HTTP/1.1 200 OK");
    let (_, body) = send(addr, &get).await;
    let view: Value = serde_json::from_str(&body).unwrap();
    let blobs = view["scan"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["path"].as_str().unwrap().ends_with("/blobs"))
        .unwrap();
    assert_eq!(blobs["status"], "not_assessed");
    assert_eq!(blobs["reason"], "live_data");

    for (method, path) in [
        ("GET", "/api/v1/upgrade/leftovers"),
        ("POST", "/api/v1/upgrade/leftovers/scan"),
        ("POST", "/api/v1/upgrade/leftovers/dismiss"),
    ] {
        let anonymous = format!(
            "{method} {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\nContent-Length: 0\r\n\r\n"
        );
        assert_eq!(
            status(addr, &anonymous).await,
            "HTTP/1.1 401 Unauthorized",
            "{method} {path}"
        );
    }
    cancel.cancel();
    server.await.unwrap().unwrap();
}

/// The boot file, the default disk cache and the shown SQLite file use `Boot::home`.
#[tokio::test]
async fn keeps_the_boot_file_and_disk_cache_in_the_config_folder() {
    use infinidysk::database::{BootFile, Migration, MigrationState, Source};
    let home = std::env::temp_dir().join(format!("infinidysk-home-{}", ItemId::new()));
    std::fs::create_dir_all(&home).unwrap();
    let sqlite = home.join("infinidysk.sqlite");
    // A move to PostgreSQL left from before a restart; its target never answers.
    BootFile {
        url: None,
        migration: Some(Migration {
            target: "postgres://u:p@127.0.0.1:1/x".to_owned(),
            state: MigrationState::Copying,
            schema_version: 0,
        }),
    }
    .save(&home, (0, 0))
    .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let boot = Boot {
        listen: addr,
        database_url: format!("sqlite:{}", sqlite.display()),
        database_source: Source::Default,
        uid: 0,
        gid: 0,
        trace_minutes: 0,
        metrics_path: home.join("metrics.sqlite"),
        log_dir: home.join("logs"),
        home: home.clone(),
        config_dir: home.clone(),
        ffprobe: "ffprobe".to_owned(),
        api_docs: false,
    };
    let vars = [
        ("INFINIDYSK__WEBDAV__PASSWORD".to_owned(), "pw".to_owned()),
        (
            "INFINIDYSK__AUTH__API_KEY".to_owned(),
            "adminkey".to_owned(),
        ),
        ("INFINIDYSK__SAB__API_KEY".to_owned(), "sabkey".to_owned()),
        (
            "INFINIDYSK__PERFORMANCE__DISK_CACHE_ENABLED".to_owned(),
            "true".to_owned(),
        ),
    ];
    let cancel = CancellationToken::new();
    let server = tokio::spawn({
        let cancel = cancel.clone();
        async move { serve(listener, &boot, vars, cancel).await }
    });

    let (code, body) = send(addr, &admin_request("GET", "/api/v1/database", "")).await;
    assert_eq!(code, "HTTP/1.1 200 OK");
    let database: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(database["migration"]["state"], "copying");

    let (_, body) = send(addr, &admin_request("GET", "/api/v1/status", "")).await;
    let status_body: Value = serde_json::from_str(&body).unwrap();
    // The running cache reports its folder resolved (`/var` is `/private/var` on macOS).
    assert_eq!(
        status_body["disk_cache"]["dir"],
        std::fs::canonicalize(home.join("cache"))
            .unwrap()
            .display()
            .to_string()
    );
    assert_eq!(database["sqlite_path"], sqlite.display().to_string());

    let (_, body) = send(addr, &admin_request("GET", "/api/v1/performance", "")).await;
    let performance: Value = serde_json::from_str(&body).unwrap();
    let cache = home.join("cache").display().to_string();
    assert_eq!(performance["effective"]["disk_cache_dir"], cache);
    for preset in performance["presets"].as_array().unwrap() {
        assert_eq!(preset["tuning"]["disk_cache_dir"], cache);
    }

    // A mount over the config folder would hide its files, even with the disk cache elsewhere.
    let (_, body) = send(addr, &admin_request("GET", "/api/v1/settings", "")).await;
    let mut settings = serde_json::from_str::<Value>(&body).unwrap()["settings"].take();
    settings["mount"]["dir"] = home.display().to_string().into();
    settings["performance"]["disk_cache_dir"] = std::env::temp_dir()
        .join("infinidysk-elsewhere")
        .display()
        .to_string()
        .into();
    let put = admin_request("PUT", "/api/v1/settings", &settings.to_string());
    let (code, body) = send(addr, &put).await;
    assert_eq!(code, "HTTP/1.1 400 Bad Request");
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap()["path"],
        "mount.dir"
    );

    let cancel_move = admin_request("DELETE", "/api/v1/database/migration", "");
    assert_eq!(status(addr, &cancel_move).await, "HTTP/1.1 200 OK");
    assert!(BootFile::load(&home).unwrap().migration.is_none());

    cancel.cancel();
    server.await.unwrap().unwrap();
}

/// The real binary with only `PATH`, `HOME` and `TMPDIR` from this process, so a developer's
/// `INFINIDYSK_*` or 1.x variables never reach it.
fn binary() -> tokio::process::Command {
    let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_infinidysk"));
    command
        .env_clear()
        .env("RUST_LOG", "info")
        .kill_on_drop(true);
    for key in ["PATH", "HOME", "TMPDIR"] {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    command
}

#[tokio::test]
async fn reset_password_refuses_unsafe_starts_without_printing_secrets() {
    use infinidysk::instance::{Attempt, InstanceLock};

    let dir = ShutdownTempDir::new("reset");
    let run = async |args: &[&str], url: Option<&str>| {
        let mut cmd = binary();
        cmd.arg("reset-password")
            .args(args)
            .env("INFINIDYSK_CONFIG_DIR", &dir.0)
            .env("RUST_BACKTRACE", "1")
            .stdin(Stdio::null());
        if let Some(url) = url {
            cmd.env("INFINIDYSK_DATABASE_URL", url);
        }
        tokio::time::timeout(Duration::from_secs(10), cmd.output())
            .await
            .expect("command must not wait or serve")
            .expect("run binary")
    };
    let failed = |out: std::process::Output, reason: &str| {
        assert_eq!(out.status.code(), Some(1));
        assert_eq!(out.stdout, b"");
        let line = String::from_utf8(out.stderr).expect("UTF-8 warning");
        assert_eq!(line.lines().count(), 1);
        assert!(line.contains("WARN") && line.contains("reason=") && line.contains(reason));
        assert!(!line.contains("backtrace") && !line.contains("placeholder-"));
    };
    let usage = run(&["placeholder-argument"], None).await;
    assert_eq!(usage.status.code(), Some(2));
    assert_eq!(usage.stdout, b"");
    assert_eq!(usage.stderr, b"usage: infinidysk reset-password\n");

    let bad_url = "postgres://user:placeholder-db-password@localhost/db?unknown=placeholder-value";
    failed(run(&[], Some(bad_url)).await, "service environment");
    let Attempt::Acquired(lock) = InstanceLock::try_acquire(&dir.0).expect("lock") else {
        panic!("test folder must be free");
    };
    failed(run(&[], None).await, "stop infinidysk");
    drop(lock);
    failed(run(&[], None).await, "interactive terminal");

    let intent = dir.0.join("infinidysk.sqlite.restore.json");
    std::fs::write(&intent, b"placeholder-intent").expect("stage intent");
    failed(run(&[], None).await, "pending restore");
    let postgres = "postgres://user:placeholder-db-password@localhost/db";
    failed(run(&[], Some(postgres)).await, "pending restore");
    assert_eq!(
        std::fs::read(intent).expect("untouched intent"),
        b"placeholder-intent"
    );
    for name in ["infinidysk.sqlite", "metrics.sqlite", "logs"] {
        assert!(!dir.0.join(name).try_exists().expect("stat"));
    }
}

/// An update asks the new binary what it is before it replaces the old one.
#[tokio::test]
async fn the_binary_says_which_version_it_is() {
    let output = binary().arg("version").output().await.unwrap();
    assert!(output.status.success(), "{output:?}");
    let about: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        about["version"],
        include_str!("../../../version.txt").trim()
    );
    assert!(about["schema"]["sqlite"].as_i64().is_some_and(|n| n > 0));
    assert!(about["schema"]["postgres"].as_i64().is_some_and(|n| n > 0));
    assert!(about["schema"]["metrics"].as_i64().is_some_and(|n| n > 0));
    assert!(output.stderr.is_empty(), "{output:?}");
}

/// A config folder or saved settings that cannot be used stop startup with one warning,
/// even with backtraces on.
#[tokio::test]
async fn an_unusable_config_dir_stops_startup_with_one_warning() {
    let root = std::env::temp_dir().join(format!("infinidysk-config-dir-{}", ItemId::new()));
    let home = root.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let file = root.join("file");
    std::fs::write(&file, b"").unwrap();
    let home_text = home.display().to_string();
    let cases = [
        (file.display().to_string(), None, "creating"),
        ("relative".to_owned(), None, "absolute path"),
        // A mount over the config folder would hide its files.
        (
            home_text.clone(),
            Some(home_text.clone()),
            "must not contain the config folder",
        ),
    ];
    for (dir, mount, reason) in cases {
        let mut command = binary();
        command
            .env("INFINIDYSK_CONFIG_DIR", &dir)
            .env("INFINIDYSK_LISTEN", "127.0.0.1:0")
            .env("RUST_BACKTRACE", "1")
            .env("NO_COLOR", "1");
        if let Some(mount) = &mount {
            command.env("INFINIDYSK__MOUNT__DIR", mount);
        }
        let output = tokio::time::timeout(Duration::from_secs(60), command.output())
            .await
            .expect("startup did not stop")
            .unwrap();
        let printed = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(output.status.code(), Some(1), "{dir}: {printed}");
        let warnings: Vec<&str> = printed.lines().filter(|l| l.contains(" WARN ")).collect();
        assert_eq!(warnings.len(), 1, "{dir}: {printed}");
        assert!(
            warnings[0].contains("reason=") && warnings[0].contains(reason),
            "{dir}: {printed}"
        );
        assert!(
            !printed.contains("Error:") && !printed.contains("backtrace"),
            "{dir}: {printed}"
        );
    }
    std::fs::remove_dir_all(&root).unwrap();
}

/// One HTTP request with an optional admin key; returns the status line and body.
async fn api(
    addr: SocketAddr,
    method: &str,
    path: &str,
    key: Option<&str>,
    body: &str,
) -> (String, String) {
    let key = key.map_or_default(|k| format!("X-Api-Key: {k}\r\n"));
    let request = format!(
        "{method} {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n{key}\
         Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    send(addr, &request).await
}

/// Stops the real binary as a container stop would.
async fn stop(child: &mut tokio::process::Child) {
    let pid = child.id().unwrap().to_string();
    tokio::process::Command::new("sh")
        .args(["-c", "kill -TERM \"$1\"", "sh", &pid])
        .status()
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(60), child.wait())
        .await
        .expect("the server did not stop")
        .unwrap();
}

/// A deployment that supplies the account, keys and lists through mounted files starts
/// without the setup page, and a restart keeps what the running server changed.
#[tokio::test]
async fn headless_boot_and_restart_keep_the_account_settings_and_ids() {
    let root = std::env::temp_dir().join(format!("infinidysk-headless-{}", ItemId::new()));
    let (home, data, secrets) = (root.join("config"), root.join("data"), root.join("secrets"));
    std::fs::create_dir_all(&data).unwrap();
    std::fs::create_dir_all(&secrets).unwrap();
    let secret = |name: &str, text: &str| {
        let path = secrets.join(name);
        std::fs::write(&path, text).unwrap();
        path
    };
    let database = data.join("infinidysk.sqlite");
    let url_file = secret("database-url", &format!("sqlite:{}\n", database.display()));
    let password_file = secret("admin-password", "initial-password\n");
    let key_file = secret("admin-key", "headless-admin-key\n");
    let providers = secret(
        "providers.json",
        r#"[{"name":"p","hostname":"news.example","port":563,"password":"pw","enabled":false}]"#,
    );
    let arrs = secret(
        "arrs.json",
        r#"[{"name":"tv","profile":"sonarr","url":"http://sonarr:8989","api_key":"k","enabled":false}]"#,
    );
    let start = |addr: SocketAddr| {
        binary()
            .env("INFINIDYSK_CONFIG_DIR", &home)
            .env("INFINIDYSK_LISTEN", addr.to_string())
            .env("INFINIDYSK_DATABASE_URL_FILE", &url_file)
            .env("INFINIDYSK_ADMIN_USERNAME", "admin")
            .env("INFINIDYSK_ADMIN_PASSWORD_FILE", &password_file)
            .env("INFINIDYSK__AUTH__API_KEY_FILE", &key_file)
            .env("INFINIDYSK__PROVIDERS_FILE", &providers)
            .env("INFINIDYSK__ARR_INSTANCES_FILE", &arrs)
            .env("INFINIDYSK__MOUNT__FUSE", "false")
            .env("INFINIDYSK__MOUNT__DIR", root.join("mnt"))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap()
    };
    let up = async |addr: SocketAddr| {
        tokio::time::timeout(Duration::from_secs(60), async {
            while TcpStream::connect(addr).await.is_err() {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .expect("the server did not answer");
    };
    let key = Some("headless-admin-key");
    let login = async |addr, password: &str| {
        let body = json!({"username": "admin", "password": password}).to_string();
        api(addr, "POST", "/api/v1/auth/login", None, &body).await.0
    };
    let settings = async |addr| {
        let (code, body) = api(addr, "GET", "/api/v1/settings", key, "").await;
        assert_eq!(code, "HTTP/1.1 200 OK", "{body}");
        let mut settings: Value = serde_json::from_str(&body).unwrap();
        settings.as_object_mut().unwrap().remove("revision");
        settings
    };
    let admin_hash = async || {
        let db = infinidysk_db::Db::connect(&format!("sqlite:{}", database.display()))
            .await
            .unwrap();
        let (_, hash) = db.admin().await.unwrap().expect("an account");
        db.close().await;
        hash
    };
    let free = || async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        listener.local_addr().unwrap()
    };

    let addr = free().await;
    let mut child = start(addr);
    up(addr).await;
    let (_, status) = api(addr, "GET", "/api/v1/auth", None, "").await;
    let status: Value = serde_json::from_str(&status).unwrap();
    assert_eq!(status["setup_required"], false, "{status}");
    assert_eq!(status["account"], true, "{status}");
    let claim = json!({"username": "intruder", "password": "intruder-password"}).to_string();
    let (code, _) = api(addr, "POST", "/api/v1/auth/setup", None, &claim).await;
    assert_eq!(code, "HTTP/1.1 409 Conflict");
    assert_eq!(
        login(addr, "initial-password").await,
        "HTTP/1.1 204 No Content"
    );
    let (_, view) = api(addr, "GET", "/api/v1/database", key, "").await;
    let view: Value = serde_json::from_str(&view).unwrap();
    assert_eq!(
        view["sqlite_path"],
        database.display().to_string(),
        "{view}"
    );
    assert_eq!(view["env_managed"], true, "{view}");
    let before = settings(addr).await;
    for list in ["providers", "arr_instances"] {
        uuid::Uuid::parse_str(before["settings"][list][0]["id"].as_str().unwrap()).unwrap();
    }
    let change = json!({"current_password": "initial-password", "password": "rotated-password"});
    let (code, body) = api(
        addr,
        "PUT",
        "/api/v1/auth/password",
        key,
        &change.to_string(),
    )
    .await;
    assert_eq!(code, "HTTP/1.1 204 No Content", "{body}");
    stop(&mut child).await;
    let rotated = admin_hash().await;

    let addr = free().await;
    let mut child = start(addr);
    up(addr).await;
    assert_eq!(
        login(addr, "rotated-password").await,
        "HTTP/1.1 204 No Content"
    );
    assert_ne!(
        login(addr, "initial-password").await,
        "HTTP/1.1 204 No Content"
    );
    assert_eq!(settings(addr).await, before);
    stop(&mut child).await;
    assert_eq!(admin_hash().await, rotated);
    assert!(!home.join("infinidysk.sqlite").exists());
    std::fs::remove_dir_all(&root).unwrap();
}

/// Bad deployment input stops startup with one line naming the input, before any setup
/// page is served, and never prints a secret.
#[tokio::test]
async fn invalid_provisioning_fails_without_opening_setup() {
    use std::os::unix::ffi::OsStrExt as _;
    const SENTINEL: &str = "sentinel-secret-4e8a";
    let root = std::env::temp_dir().join(format!("infinidysk-provision-{}", ItemId::new()));
    std::fs::create_dir_all(&root).unwrap();
    let password_file = root.join("password");
    std::fs::write(&password_file, SENTINEL).unwrap();
    let password_file = password_file.display().to_string();
    let absent = root.join("absent").display().to_string();
    // The driver would log an unknown parameter and its value.
    let bad_url = format!("postgres://u@127.0.0.1/x?connect_timeout={SENTINEL}");
    let malformed = format!(r#"[{{"id":"x","password":"{SENTINEL}""#);
    let user = ("INFINIDYSK_ADMIN_USERNAME", "admin");
    let cases: [(Vec<(&str, &str)>, &str); 8] = [
        (vec![user], "INFINIDYSK_ADMIN_PASSWORD"),
        (
            vec![
                user,
                ("INFINIDYSK_ADMIN_PASSWORD", SENTINEL),
                ("INFINIDYSK_ADMIN_PASSWORD_FILE", &password_file),
            ],
            "INFINIDYSK_ADMIN_PASSWORD",
        ),
        (
            vec![user, ("INFINIDYSK_ADMIN_PASSWORD", "short")],
            "at least 8 characters",
        ),
        (
            vec![user, ("INFINIDYSK_ADMIN_PASWORD", SENTINEL)],
            "INFINIDYSK_ADMIN_PASWORD",
        ),
        (
            vec![("INFINIDYSK_DATABASE_URL_FILE", &absent)],
            "INFINIDYSK_DATABASE_URL",
        ),
        (
            vec![("INFINIDYSK__QUEUE__CONCURRENCY", "50")],
            "queue.concurrency",
        ),
        (
            vec![("INFINIDYSK__PROVIDERS", &malformed)],
            "INFINIDYSK__PROVIDERS",
        ),
        (
            vec![("INFINIDYSK_DATABASE_URL", &bad_url)],
            "INFINIDYSK_DATABASE_URL",
        ),
    ];
    let run = async |command: &mut tokio::process::Command, want: &str| {
        let home = root.join(ItemId::new().to_string());
        command
            .env("INFINIDYSK_CONFIG_DIR", &home)
            .env("INFINIDYSK_LISTEN", "127.0.0.1:0")
            .env("INFINIDYSK__MOUNT__DIR", root.join("mnt"))
            .env("RUST_LOG", "off")
            .env("RUST_BACKTRACE", "1")
            .env("NO_COLOR", "1");
        let output = tokio::time::timeout(Duration::from_secs(60), command.output())
            .await
            .expect("startup did not stop")
            .unwrap();
        let printed = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(output.status.code(), Some(1), "{want}: {printed}");
        let lines: Vec<&str> = printed.lines().filter(|l| !l.trim().is_empty()).collect();
        assert_eq!(lines.len(), 1, "{want}: {printed}");
        assert!(lines[0].contains(want), "{want}: {printed}");
        for leak in [SENTINEL, "Error:", "backtrace", "panicked"] {
            assert!(!printed.contains(leak), "{want}: {printed}");
        }
    };
    for (vars, want) in cases {
        let mut command = binary();
        command.envs(vars);
        run(&mut command, want).await;
    }
    let mut command = binary();
    command.env(
        "INFINIDYSK_TEST_BYTES",
        std::ffi::OsStr::from_bytes(b"\xff"),
    );
    run(&mut command, "INFINIDYSK_TEST_BYTES").await;
    std::fs::remove_dir_all(&root).unwrap();
}

/// `config validate` checks a deployment for a fresh installation without a config folder,
/// database or free port, and leaves nothing behind.
#[tokio::test]
async fn config_validate_is_offline_and_creates_nothing() {
    use std::os::unix::ffi::OsStrExt as _;
    let root = std::env::temp_dir().join(format!("infinidysk-validate-{}", ItemId::new()));
    let secrets = root.join("secrets");
    std::fs::create_dir_all(&secrets).unwrap();
    let home = root.join("config");
    let taken = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let secret = |name: &str, text: &str| {
        let path = secrets.join(name);
        std::fs::write(&path, text).unwrap();
        path.display().to_string()
    };
    let provider = |hostname: &str, enabled: bool| {
        json!([{"name": "p", "hostname": hostname,
            "port": 563, "tls": true, "enabled": enabled}])
        .to_string()
    };
    let valid = [
        ("INFINIDYSK_CONFIG_DIR", home.display().to_string()),
        ("INFINIDYSK_LISTEN", taken.local_addr().unwrap().to_string()),
        (
            "INFINIDYSK_DATABASE_URL_FILE",
            secret("url", "postgres://u:p@127.0.0.1:1/x\n"),
        ),
        ("INFINIDYSK_ADMIN_USERNAME", "admin".to_owned()),
        (
            "INFINIDYSK_ADMIN_PASSWORD_FILE",
            secret("password", "a-long-password\n"),
        ),
        (
            "INFINIDYSK__AUTH__API_KEY_FILE",
            secret("key", "admin-key\n"),
        ),
        (
            "INFINIDYSK__PROVIDERS_FILE",
            secret("providers", &provider("news.example", true)),
        ),
        ("INFINIDYSK__MOUNT__FUSE", "false".to_owned()),
    ];
    let run = async |args: &[&str], extra: &[(&str, &std::ffi::OsStr)]| {
        // A direct variable in `extra` replaces the base value and its _FILE.
        let replaced = |key: &str| {
            extra
                .iter()
                .any(|(k, _)| key == *k || key.strip_suffix("_FILE") == Some(*k))
        };
        let mut command = binary();
        command.args(args).envs(
            valid
                .iter()
                .filter(|(k, _)| !replaced(k))
                .map(|(k, v)| (*k, v)),
        );
        for (key, value) in extra {
            command.env(key, value);
        }
        let output = tokio::time::timeout(Duration::from_secs(60), command.output())
            .await
            .expect("validate did not finish")
            .unwrap();
        let (out, err) = (
            String::from_utf8_lossy(&output.stdout).into_owned(),
            String::from_utf8_lossy(&output.stderr).into_owned(),
        );
        (output.status.code(), out, err)
    };
    let text = |value: &'static str| std::ffi::OsStr::new(value);

    let (code, out, err) = run(&["config", "validate"], &[]).await;
    assert_eq!(code, Some(0), "{out}{err}");
    assert_eq!(out, "fresh-install configuration valid\n");
    let disabled = provider("news.example:563", false);
    let (code, _, err) = run(
        &["config", "validate"],
        &[("INFINIDYSK__PROVIDERS", disabled.as_ref())],
    )
    .await;
    assert_eq!(code, Some(0), "a disabled provider is not built: {err}");

    let broken = provider("news.example:563", true);
    let rejected: [(&[(&str, &std::ffi::OsStr)], &str); 8] = [
        (
            &[("INFINIDYSK__WEBDAV__PASWORD", text("x"))],
            "INFINIDYSK__WEBDAV__PASWORD",
        ),
        (
            &[("INFINIDYSK__QUEUE__CONCURRENCY", text("50"))],
            "queue.concurrency",
        ),
        (
            &[("INFINIDYSK_DATABASE_URL", text("mysql://u:p@127.0.0.1/x"))],
            "INFINIDYSK_DATABASE_URL",
        ),
        (
            &[("INFINIDYSK__PROVIDERS", broken.as_ref())],
            "providers[0].hostname",
        ),
        (
            &[(
                "INFINIDYSK_DATABASE_URL",
                text("postgres://u@127.0.0.1/x?pasword=hunter2"),
            )],
            "INFINIDYSK_DATABASE_URL",
        ),
        (
            &[("INFINIDYSK_CONFIG_DIR", text("relative"))],
            "absolute path",
        ),
        (
            &[(
                "INFINIDYSK_TEST_BYTES",
                std::ffi::OsStr::from_bytes(b"\xff"),
            )],
            "INFINIDYSK_TEST_BYTES",
        ),
        (
            &[(
                "INFINIDYSK_CONFIG_DIR",
                std::ffi::OsStr::from_bytes(b"/tmp/hunter2-\xff"),
            )],
            "INFINIDYSK_CONFIG_DIR",
        ),
    ];
    for (extra, want) in rejected {
        let (code, out, err) = run(&["config", "validate"], extra).await;
        assert_eq!(code, Some(1), "{want}: {out}{err}");
        assert!(out.is_empty(), "{want}: {out}");
        let lines: Vec<&str> = err.lines().collect();
        assert_eq!(lines.len(), 1, "{want}: {err}");
        assert!(
            lines[0].starts_with("invalid: ") && lines[0].contains(want),
            "{err}"
        );
        assert!(
            !err.contains("news.example") && !err.contains("u:p@") && !err.contains("hunter2"),
            "{err}"
        );
    }
    for args in [
        &["config"][..],
        &["config", "check"],
        &["config", "validate", "x"],
    ] {
        let (code, _, err) = run(args, &[]).await;
        assert_eq!(code, Some(2), "{args:?}");
        assert_eq!(err, "usage: infinidysk config validate\n");
    }

    assert!(!home.exists(), "validate created the config folder");
    let left: Vec<_> = std::fs::read_dir(&root)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(left, ["secrets"]);
    drop(taken);
    std::fs::remove_dir_all(&root).unwrap();
}

/// `INFINIDYSK_CONFIG_DIR` decides where the real binary makes its database and logs, and
/// where it looks for a 1.x install to import.
#[tokio::test]
async fn the_binary_keeps_its_files_in_the_config_dir() {
    let root = std::env::temp_dir().join(format!("infinidysk-config-dir-{}", ItemId::new()));
    let home = root.join("home");
    std::fs::create_dir_all(&home).unwrap();
    // A 1.x install the importer finds and cannot read.
    std::fs::write(home.join("db.sqlite"), b"not a database").unwrap();
    let port = TcpListener::bind("127.0.0.1:0")
        .await
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let mut child = binary()
        .env("INFINIDYSK_CONFIG_DIR", &home)
        .env("INFINIDYSK_LISTEN", addr.to_string())
        .env("INFINIDYSK__MOUNT__DIR", root.join("mnt"))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let failed = tokio::time::timeout(Duration::from_secs(60), async {
        while TcpStream::connect(addr).await.is_err() {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        wait_for_failed_import(addr).await
    })
    .await
    .expect("the server did not answer");
    assert_eq!(failed["state"], "failed");
    assert!(home.join("infinidysk.sqlite").is_file());
    assert!(home.join("logs").is_dir());
    child.kill().await.unwrap();
    std::fs::remove_dir_all(&root).unwrap();
}

#[tokio::test]
async fn healthz_answers_without_sign_in_and_the_probe_reads_it() {
    let (addr, cancel, server, _) = start().await;
    let get = "GET /healthz HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n";
    let (code, body) = send(addr, get).await;
    let report: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(report["checks"]["database"], "pass");
    // The switch status answers without sign-in; starting a switch does not.
    let cutover = "GET /api/v1/database/cutover HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n";
    let (cutover_code, cutover_body) = send(addr, cutover).await;
    assert_eq!(cutover_code, "HTTP/1.1 200 OK");
    let cutover_status: Value = serde_json::from_str(&cutover_body).unwrap();
    assert_eq!(cutover_status["state"], "none");
    let start = "POST /api/v1/database/cutover HTTP/1.1\r\nHost: x\r\nConnection: close\r\nContent-Length: 0\r\n\r\n";
    assert_eq!(send(addr, start).await.0, "HTTP/1.1 401 Unauthorized");
    assert_eq!(report["checks"]["queue"], "pass");
    assert_eq!(code == "HTTP/1.1 200 OK", report["status"] == "healthy");
    let probed = infinidysk::healthcheck::probe(addr).await;
    assert_eq!(probed.is_ok(), report["status"] == "healthy", "{probed:?}");
    // Without FUSE the mount does not count.
    #[cfg(not(target_os = "linux"))]
    {
        assert_eq!(report["checks"]["mount"], "off");
        assert_eq!(code, "HTTP/1.1 200 OK");
        assert_eq!(probed.unwrap(), body);
    }
    cancel.cancel();
    server.await.unwrap().unwrap();
    assert!(infinidysk::healthcheck::probe(addr).await.is_err());
}

#[tokio::test]
async fn notification_tests_respect_environment_locked_destinations() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/hook", listener.local_addr().unwrap());
    let destinations = json!([{
        "id": uuid::Uuid::new_v4(), "name": "managed", "enabled": false,
        "events": [], "allow_private": true,
        "service": {"kind": "webhook", "url": url, "secret": uuid::Uuid::new_v4().to_string()}
    }]);
    let (addr, cancel, server, _) = start_with(
        None,
        [
            ("INFINIDYSK__UPDATE__CHECK", "false".into()),
            (
                "INFINIDYSK__NOTIFICATION_DESTINATIONS",
                destinations.to_string(),
            ),
        ],
    )
    .await;
    let (_, raw) = send(addr, &admin_request("GET", "/api/v1/settings", "")).await;
    let view: Value = serde_json::from_str(&raw).unwrap();
    let mut draft = json!({"revision":view["revision"],"destination":view["settings"]["notification_destinations"][0]});
    let test = async |draft: &Value| {
        send(
            addr,
            &admin_request("POST", "/api/v1/notifications/test", &draft.to_string()),
        )
        .await
    };
    assert_eq!(draft["destination"]["service"]["secret"], "********");
    draft["destination"]["allow_private"] = json!(false);
    assert_eq!(test(&draft).await.0, "HTTP/1.1 400 Bad Request");
    draft["destination"]["allow_private"] = json!(true);
    draft["destination"]["service"]["secret"] = json!("");
    assert_eq!(test(&draft).await.0, "HTTP/1.1 400 Bad Request");
    draft["destination"]["service"]["secret"] = json!("********");
    let hook = axum::Router::new().route(
        "/hook",
        axum::routing::post(|| async { axum::http::StatusCode::NO_CONTENT }),
    );
    let receiver = tokio::spawn(async move { axum::serve(listener, hook).await });
    let (code, result) = test(&draft).await;
    assert_eq!(code, "HTTP/1.1 200 OK");
    assert_eq!(serde_json::from_str::<Value>(&result).unwrap()["ok"], true);
    cancel.cancel();
    tokio::time::timeout(Duration::from_secs(10), server)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    receiver.abort();
}

/// Exercise the same settings, test and status requests as the notification editor.
#[tokio::test]
async fn notification_test_restores_a_saved_signature_only_for_the_original_receiver() {
    use axum::http::{HeaderMap, StatusCode};
    use infinidysk::notifications::adapters::sign;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/hook", listener.local_addr().unwrap());
    let received = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&received);
    let key = uuid::Uuid::new_v4().to_string();
    let receiver_key = key.clone();
    let hook = axum::Router::new().route(
        "/hook",
        axum::routing::post(move |headers: HeaderMap, body: String| async move {
            count.fetch_add(1, Ordering::Relaxed);
            let event: Value = serde_json::from_str(&body).unwrap();
            assert_eq!(event["event"], "notification.test");
            assert_eq!(event["version"], 1);
            assert_eq!(event["id"], headers["x-notification-id"].to_str().unwrap());
            let stamp = headers["x-notification-timestamp"].to_str().unwrap();
            assert_eq!(event["timestamp"], stamp);
            let signature = sign(&receiver_key, stamp, body.as_bytes());
            assert_eq!(
                headers["x-notification-signature"],
                format!("sha256={signature}")
            );
            StatusCode::NO_CONTENT
        }),
    );
    let receiver = tokio::spawn(async move { axum::serve(listener, hook).await });
    let (addr, cancel, server, database_url) =
        start_with(None, [("INFINIDYSK__UPDATE__CHECK", "false".into())]).await;
    let stored = async || -> Value {
        let db = infinidysk_db::Db::connect(&database_url).await.unwrap();
        let config = db.config().await.unwrap();
        db.close().await;
        config
            .into_iter()
            .find(|(k, _)| k == "notification_destinations")
            .map_or(Value::Null, |(_, v)| serde_json::from_str(&v).unwrap())
    };
    let call = async |method: &str, path: &str, data: &Value, expected: &str| -> Value {
        let request = admin_request(method, path, &data.to_string());
        let (status, raw) = tokio::time::timeout(Duration::from_secs(15), send(addr, &request))
            .await
            .unwrap();
        assert_eq!(status, expected, "{raw}");
        assert!(!raw.contains(&key));
        assert!(!raw.contains(&url));
        serde_json::from_str(&raw).unwrap()
    };
    let ok = "HTTP/1.1 200 OK";
    let settings = "/api/v1/settings";
    let test = "/api/v1/notifications/test";
    let view = call("GET", settings, &Value::Null, ok).await;
    let patch = json!({"revision": view["revision"], "changes": {"notification_destinations": [{
        "id": uuid::Uuid::new_v4(), "name": "loopback", "enabled": true,
        "events": ["queue.import.failed"], "allow_private": true,
        "service": {"kind": "webhook", "url": url, "secret": key}
    }]}});
    let saved = call("PATCH", settings, &patch, ok).await;
    let d = &saved["settings"]["notification_destinations"][0];
    assert_eq!(d["service"]["secret"], "********");
    assert_eq!(d["service"]["url"], "********");
    let mut draft = json!({"revision": view["revision"], "destination": d});
    call("POST", test, &draft, "HTTP/1.1 409 Conflict").await;
    draft["revision"] = saved["revision"].clone();
    draft["destination"]["service"]["url"] = json!(format!("{url}/other"));
    call("POST", test, &draft, "HTTP/1.1 400 Bad Request").await;
    draft["destination"] = d.clone();
    draft["destination"]["enabled"] = json!(false);
    assert_eq!(call("POST", test, &draft, ok).await["ok"], true);
    assert_eq!(received.load(Ordering::Relaxed), 1);
    let report = call("GET", "/api/v1/notifications", &Value::Null, ok).await;
    assert_eq!(report["revision"], saved["revision"]);
    assert_eq!(report["destinations"][0]["id"], d["id"]);
    assert!(report["destinations"][0]["last_attempt_ms"].is_null());

    // A full PUT of a document saved before notifications existed keeps them, with
    // their stored secrets.
    let before = stored().await;
    assert_eq!(before[0]["service"]["secret"], key);
    let mut old = call("GET", settings, &Value::Null, ok).await["settings"].clone();
    old.as_object_mut()
        .unwrap()
        .remove("notification_destinations");
    let kept = call("PUT", settings, &old, ok).await;
    assert_eq!(
        kept["settings"]["notification_destinations"][0]["id"],
        d["id"]
    );
    assert_eq!(stored().await, before);

    // Moving the webhook is safe when the editor explicitly clears the signing key.
    let mut moved = d.clone();
    moved["service"]["url"] = json!(format!("{url}/other"));
    moved["service"]["secret"] = json!("");
    let patch =
        json!({"revision": kept["revision"], "changes": {"notification_destinations": [moved]}});
    let updated = call("PATCH", settings, &patch, ok).await;
    assert_eq!(stored().await[0]["service"], moved["service"]);
    let current = call("GET", "/api/v1/notifications", &Value::Null, ok).await;
    assert_eq!(current["destinations"][0]["id"], d["id"]);
    assert_ne!(current["revision"], report["revision"]);
    assert_eq!(current["revision"], updated["revision"]);

    // An explicit empty list still removes them.
    old["notification_destinations"] = json!([]);
    let cleared = call("PUT", settings, &old, ok).await;
    assert_eq!(cleared["settings"]["notification_destinations"], json!([]));
    cancel.cancel();
    tokio::time::timeout(Duration::from_secs(10), server)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    receiver.abort();
}

/// A conditional partial write changes only what it names, keeps the secrets of list
/// entries that stay, and refuses to land on settings it did not read.
#[tokio::test]
async fn settings_patch_preserves_omissions_and_rejects_stale_writes() {
    const P1: &str = "0190f6c4-0000-7000-8000-0000000000e1";
    const P2: &str = "0190f6c4-0000-7000-8000-0000000000e2";
    const P3: &str = "0190f6c4-0000-7000-8000-0000000000e3";
    const A1: &str = "0190f6c4-0000-7000-8000-0000000000e4";
    const A2: &str = "0190f6c4-0000-7000-8000-0000000000e5";
    let (addr, cancel, server, database_url) = start().await;
    let get = async || -> Value {
        let (code, body) = send(addr, &admin_request("GET", "/api/v1/settings", "")).await;
        assert_eq!(code, "HTTP/1.1 200 OK", "{body}");
        serde_json::from_str(&body).unwrap()
    };
    let patch = async |revision: &Value, changes: Value| -> (String, Value) {
        let body = json!({"revision": revision, "changes": changes}).to_string();
        let (code, body) = send(addr, &admin_request("PATCH", "/api/v1/settings", &body)).await;
        (code, serde_json::from_str(&body).unwrap_or(Value::Null))
    };
    let ok = "HTTP/1.1 200 OK";
    let conflict = "HTTP/1.1 409 Conflict";
    let bad = "HTTP/1.1 400 Bad Request";
    let stored = async |key: &str| -> Value {
        let db = infinidysk_db::Db::connect(&database_url).await.unwrap();
        let config = db.config().await.unwrap();
        db.close().await;
        config
            .into_iter()
            .find(|(k, _)| k == key)
            .map_or(Value::Null, |(_, v)| serde_json::from_str(&v).unwrap())
    };
    let provider = |id: &str, password: Option<&str>| {
        let mut p = json!({"id": id, "name": id, "hostname": "news.example", "enabled": false});
        if let Some(password) = password {
            p["password"] = password.into();
        }
        p
    };
    let arr = |id: &str, key: Option<&str>| {
        let mut a = json!({"id": id, "name": id, "profile": "sonarr",
            "url": "http://sonarr:8989", "enabled": false});
        if let Some(key) = key {
            a["api_key"] = key.into();
        }
        a
    };

    let first = get().await;
    let (code, body) = patch(
        &first["revision"],
        json!({
            "providers": [provider(P1, Some("pw-one")), provider(P2, Some("pw-two"))],
            "arr_instances": [arr(A1, Some("arr-key"))],
        }),
    )
    .await;
    assert_eq!(code, ok, "{body}");
    assert_ne!(body["revision"], first["revision"]);
    let read = body["revision"].clone();

    // Two clients read one revision; the second write is refused.
    let (code, a) = patch(&read, json!({"queue": {"concurrency": 3}})).await;
    assert_eq!(code, ok, "{a}");
    let (code, _) = patch(&read, json!({"queue": {"concurrency": 4}})).await;
    assert_eq!(code, conflict);
    assert_eq!(get().await["settings"]["queue"]["concurrency"], 3);
    let before_removal = a["revision"].clone();
    let listed = a["settings"]["providers"].clone();
    let (code, body) = patch(&before_removal, json!({"providers": [provider(P1, None)]})).await;
    assert_eq!(code, ok, "{body}");
    // Still stale, not a MASK on an id that is gone.
    let (code, _) = patch(&before_removal, json!({"providers": listed})).await;
    assert_eq!(code, conflict);

    let current = get().await;
    let revision = current["revision"].clone();
    let path = |body: &Value| body["path"].as_str().unwrap_or_default().to_owned();
    let (code, body) = patch(&revision, json!({"maintenance": {"scheduled": ["dust"]}})).await;
    assert_eq!(
        (code.as_str(), path(&body)),
        (bad, "maintenance.scheduled[0]".into())
    );
    let (code, body) = patch(&revision, json!({"bogus": 1})).await;
    assert_eq!((code.as_str(), path(&body)), (bad, "bogus".into()));
    let (code, body) = patch(&revision, json!({"queue": []})).await;
    assert_eq!((code.as_str(), path(&body)), (bad, "queue".into()));
    let (code, body) = patch(&revision, json!({"webdav": {"password": "other"}})).await;
    assert_eq!(
        (code.as_str(), path(&body)),
        (bad, "webdav.password".into())
    );
    let unknown = format!(
        r#"{{"revision":"{}","changes":{{}},"extra":1}}"#,
        revision.as_str().unwrap()
    );
    let (code, _) = send(addr, &admin_request("PATCH", "/api/v1/settings", &unknown)).await;
    assert_eq!(code, bad);
    let after = get().await;
    assert_eq!(
        after["revision"], revision,
        "refused writes keep the revision"
    );
    assert_eq!(after["settings"]["queue"]["concurrency"], 3);

    // Lists replaced by id keep secrets left out or masked.
    let (code, body) = patch(
        &revision,
        json!({
            "providers": [provider(P1, None)],
            "arr_instances": [{"id": A1, "name": "renamed", "profile": "sonarr",
                "url": "http://sonarr:8989", "enabled": false}],
        }),
    )
    .await;
    assert_eq!(code, ok, "{body}");
    assert_eq!(stored("providers").await[0]["password"], "pw-one");
    assert_eq!(stored("arr_instances").await[0]["api_key"], "arr-key");
    assert_eq!(stored("arr_instances").await[0]["name"], "renamed");
    let (code, body) = patch(
        &body["revision"],
        json!({"providers": [provider(P1, Some(infinidysk::config::MASK))],
            "network": {"download_limit_mb_per_s": 100}}),
    )
    .await;
    assert_eq!(code, ok, "{body}");
    assert_eq!(stored("providers").await[0]["password"], "pw-one");
    assert_eq!(body["settings"]["network"]["download_limit_mb_per_s"], 100);
    let webdav = body["settings"]["webdav"].clone();
    let (code, body) = patch(
        &body["revision"],
        json!({"providers": [provider(P1, Some(""))],
            "network": {"download_limit_mb_per_s": null}}),
    )
    .await;
    assert_eq!(code, ok, "{body}");
    let password = &stored("providers").await[0]["password"];
    assert!(password.is_null() || password == "");
    assert_eq!(
        body["settings"]["network"]["download_limit_mb_per_s"],
        Value::Null
    );
    assert_eq!(body["settings"]["webdav"], webdav);
    assert_eq!(body["settings"]["queue"]["concurrency"], 3);

    let revision = body["revision"].clone();
    let refused = [
        (
            json!({"providers": [{"name": "no-id", "hostname": "news.example"}]}),
            "providers[0].id",
        ),
        (
            json!({"providers": [provider(P3, Some(infinidysk::config::MASK))]}),
            "providers[0].password",
        ),
        (
            json!({"arr_instances": [arr(A2, None)]}),
            "arr_instances[0]",
        ),
        // Valid as a setting, but startup could not build its TLS endpoint.
        (
            json!({"providers": [{"id": P3, "name": "p3",
                "hostname": "news.example:563", "tls": true, "enabled": true}]}),
            "providers[0].hostname",
        ),
    ];
    let before = get().await;
    for (changes, want) in refused {
        let (code, body) = patch(&revision, changes).await;
        assert_eq!(code, bad, "{want}: {body}");
        assert!(path(&body).starts_with(want), "{want}: {body}");
    }
    assert_eq!(get().await, before, "refused writes change nothing");

    // A PUT changes a secret behind an identical mask; the old revision is stale.
    let (code, body) = patch(
        &revision,
        json!({
            "providers": [provider(P1, Some("placeholder-provider"))],
            "webdav": {"client_delete": true},
            "queue": {"history_retention_days": null, "nzb_user_agent": "infinidysk"}
        }),
    )
    .await;
    assert_eq!(code, ok, "{body}");
    let (revision, masked) = (body["revision"].clone(), body["settings"].clone());
    let mut settings = masked.clone();
    // An older client omits settings it doesn't know.
    settings["webdav"]
        .as_object_mut()
        .unwrap()
        .remove("client_delete");
    let queue = settings["queue"].as_object_mut().unwrap();
    queue.remove("history_retention_days");
    queue.remove("nzb_user_agent");
    settings["providers"][0]["password"] = "pw-put".into();
    let (code, body) = send(
        addr,
        &admin_request("PUT", "/api/v1/settings", &settings.to_string()),
    )
    .await;
    assert_eq!(code, ok, "{body}");
    assert_eq!(stored("providers").await[0]["password"], "pw-put");
    assert_eq!(get().await["settings"], masked, "the mask hides the change");
    let (code, _) = patch(&revision, json!({"queue": {"concurrency": 5}})).await;
    assert_eq!(code, conflict);
    // Omitting the whole queue keeps retention and the user agent, but resets concurrency.
    let mut settings = get().await["settings"].clone();
    let sections = settings.as_object_mut().unwrap();
    sections.remove("queue");
    sections.remove("providers");
    let (code, body) = send(
        addr,
        &admin_request("PUT", "/api/v1/settings", &settings.to_string()),
    )
    .await;
    assert_eq!(code, ok, "{body}");
    let body: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(body["settings"]["queue"]["concurrency"], 2);
    assert_eq!(body["settings"]["queue"]["nzb_user_agent"], "infinidysk");
    assert_eq!(
        body["settings"]["queue"]["history_retention_days"],
        Value::Null
    );
    assert_eq!(body["settings"]["providers"], json!([]));

    cancel.cancel();
    server.await.unwrap().unwrap();
}

/// The pipeline auto-tune is retired: a request from an old client finds no route, so it
/// cannot start a sweep or save a depth. Neither can the old bodyless start or the old
/// stop of every test. A restart keeps a saved depth.
#[tokio::test]
async fn an_old_auto_tune_request_changes_no_saved_depth() {
    const P1: &str = "0190f6c4-0000-7000-8000-0000000000f1";
    let path = std::env::temp_dir().join(format!("infinidysk-app-{}.sqlite", ItemId::new()));
    let (addr, cancel, server, _) = launch_at(path.clone(), None, [], false).await;
    let get = async |addr| -> Value {
        let (code, body) = send(addr, &admin_request("GET", "/api/v1/settings", "")).await;
        assert_eq!(code, "HTTP/1.1 200 OK", "{body}");
        serde_json::from_str(&body).unwrap()
    };
    let first = get(addr).await;
    // Enabled, so the old tuner would have picked it. Port 1 refuses on loopback.
    let provider = json!({"id": P1, "name": "p1", "hostname": "127.0.0.1", "port": 1,
        "enabled": true, "pipeline_depth": 7});
    let body = json!({"revision": first["revision"], "changes": {"providers": [provider]}});
    let (code, body) = send(
        addr,
        &admin_request("PATCH", "/api/v1/settings", &body.to_string()),
    )
    .await;
    assert_eq!(code, "HTTP/1.1 200 OK", "{body}");
    let saved = get(addr).await;
    assert_eq!(saved["settings"]["providers"][0]["pipeline_depth"], 7);

    // No admin route matches, so it falls through like any unknown path; nothing starts.
    let tune = admin_request("POST", "/api/v1/providers/tune-pipeline", "");
    let code = status(addr, &tune).await;
    assert!(code.contains(" 4"), "{code}");
    let (code, body) = send(addr, &admin_request("GET", "/api/v1/provider-tests", "")).await;
    assert_eq!(code, "HTTP/1.1 200 OK");
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap()["job"],
        Value::Null
    );
    let start = admin_request("POST", &format!("/api/v1/providers/{P1}/speed-test"), "");
    assert_eq!(status(addr, &start).await, "HTTP/1.1 400 Bad Request");
    let stop = admin_request("DELETE", "/api/v1/provider-tests", "");
    assert_eq!(status(addr, &stop).await, "HTTP/1.1 405 Method Not Allowed");
    let spec = "GET /api/v1/openapi.json HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n";
    let spec: Value = serde_json::from_str(&send(addr, spec).await.1).unwrap();
    assert!(spec["paths"]["/api/v1/providers/{id}/speed-test"]["post"]["requestBody"].is_object());
    assert!(spec["paths"]["/api/v1/provider-tests/{id}"]["delete"].is_object());
    assert!(spec["paths"]["/api/v1/provider-tests"]["delete"].is_null());
    assert!(spec["paths"]["/api/v1/providers/tune-pipeline"].is_null());
    assert_eq!(get(addr).await["revision"], saved["revision"]);
    cancel.cancel();
    server.await.unwrap().unwrap();

    let (addr, cancel, server, _) = launch_at(path, None, [], false).await;
    let restarted = get(addr).await;
    assert_eq!(restarted["settings"]["providers"][0]["pipeline_depth"], 7);
    cancel.cancel();
    server.await.unwrap().unwrap();
}

/// After a migration adds an index, `SQLite` analyses the whole table and holds the write
/// lock. On a large library that outlasts the busy timeout, and a startup write that times
/// out ends the process. So the statistics are complete before startup tasks write.
#[tokio::test]
async fn statistics_are_refreshed_before_startup_tasks_write() {
    use sqlx::Connection as _;

    let path = std::env::temp_dir().join(format!("infinidysk-app-{}.sqlite", ItemId::new()));
    let url = format!("sqlite:{}", path.display());
    let db = infinidysk_db::Db::connect(&url).await.unwrap();
    db.close().await;
    let mut conn = sqlx::SqliteConnection::connect(&url).await.unwrap();
    // As right after the migration, only the new index has no statistics. Startup deletes
    // expired pins, and that write notes whether the index has them yet.
    sqlx::raw_sql(
        "ANALYZE;
         DELETE FROM sqlite_stat1 WHERE idx = 'items_health_work';
         INSERT INTO cache_pins (item_id, source, expires_at) SELECT id, 'test', 1 FROM items LIMIT 1;
         CREATE TABLE seen (analyzed INTEGER NOT NULL);
         CREATE TRIGGER note_statistics AFTER DELETE ON cache_pins BEGIN
             INSERT INTO seen SELECT EXISTS (
                 SELECT 1 FROM sqlite_stat1 WHERE idx = 'items_health_work');
         END;",
    )
    .execute(&mut conn)
    .await
    .unwrap();

    let (addr, cancel, server, _) = launch_at(path, None, [], false).await;
    let (code, body) = send(addr, &admin_request("GET", "/api/v1/settings", "")).await;
    assert_eq!(code, "HTTP/1.1 200 OK", "{body}");
    let seen: Vec<i64> = sqlx::query_scalar("SELECT analyzed FROM seen")
        .fetch_all(&mut conn)
        .await
        .unwrap();
    assert_eq!(seen, [1]);
    conn.close().await.unwrap();
    cancel.cancel();
    server.await.unwrap().unwrap();
}

/// The test status previews every saved provider at the current settings revision, with
/// block consent and the tightest quota of entries that likely share an account. It
/// dials nothing: the providers point at a port that refuses.
#[tokio::test]
async fn provider_test_previews_follow_the_settings_and_sibling_accounts() {
    const TARGET: &str = "0190f6c4-0000-7000-8000-0000000000f1";
    const BLOCK: &str = "0190f6c4-0000-7000-8000-0000000000f2";
    const OTHER: &str = "0190f6c4-0000-7000-8000-0000000000f3";
    let (addr, cancel, server, _) = start().await;
    let (_, body) = send(addr, &admin_request("GET", "/api/v1/settings", "")).await;
    let first: Value = serde_json::from_str(&body).unwrap();
    let entry = |id, username, quota: Value, enabled| {
        json!({"id": id, "name": id, "hostname": "127.0.0.1", "port": 1, "username": username,
            "password": "secret-password", "quota": quota, "enabled": enabled})
    };
    let changes = json!({
        "providers": [
            entry(TARGET, "user", json!({"gb": 100, "period": "monthly"}), true),
            // Disabled, and still a sibling: same username and hostname.
            entry(BLOCK, "user", json!({"gb": 5, "period": "block"}), false),
            entry(OTHER, "other", Value::Null, true),
        ],
        "network": {"download_limit_mb_per_s": 50},
    });
    let body = json!({"revision": first["revision"], "changes": changes});
    let (code, body) = send(
        addr,
        &admin_request("PATCH", "/api/v1/settings", &body.to_string()),
    )
    .await;
    assert_eq!(code, "HTTP/1.1 200 OK", "{body}");
    let revision = serde_json::from_str::<Value>(&body).unwrap()["revision"].clone();

    let (code, body) = send(addr, &admin_request("GET", "/api/v1/provider-tests", "")).await;
    assert_eq!(code, "HTTP/1.1 200 OK");
    assert!(!body.contains("secret-password"));
    let previews = &serde_json::from_str::<Value>(&body).unwrap()["previews"];
    // The default 10 connections at depth 4: an enabled entry keeps 2 for playback and
    // tests 8, a disabled one tests all 10. The floor is (depth + 1) bodies of 1 MB per
    // tested connection plus a QUIT reserve of 327,680 bytes each.
    let preview = |block: bool, remaining: Value, tested: u64| {
        json!({"revision": revision, "route": "direct", "block_consent_required": block,
            "tested_connections": tested, "depth": 4,
            "in_flight_bytes": tested * (5 * 1_000_000 + 327_680),
            "remaining_quota_bytes": remaining, "estimate_bytes": null, "limit_mb_per_s": 50})
    };
    assert_eq!(previews[TARGET], preview(true, json!(5_000_000_000_u64), 8));
    assert_eq!(previews[BLOCK], preview(true, json!(5_000_000_000_u64), 10));
    assert_eq!(previews[OTHER], preview(false, Value::Null, 8));
    cancel.cancel();
    server.await.unwrap().unwrap();
}

/// A speed test start is checked against the settings before any network work: a
/// missing or invalid body, a stale revision, missing block consent and a used-up quota
/// are refused, and nothing starts. So is a stop of a job that does not exist.
#[tokio::test]
async fn speed_test_starts_are_refused_before_any_network_work() {
    const TARGET: &str = "0190f6c4-0000-7000-8000-0000000000f1";
    const BLOCK: &str = "0190f6c4-0000-7000-8000-0000000000f2";
    let (addr, cancel, server, _) = start().await;
    let (_, body) = send(addr, &admin_request("GET", "/api/v1/settings", "")).await;
    let first: Value = serde_json::from_str(&body).unwrap();
    // Port 1 refuses on loopback: a dial would fail the job, not the request.
    let entry = |id, quota: Value| {
        json!({"id": id, "name": id, "hostname": "127.0.0.1", "port": 1, "username": "user",
            "quota": quota, "enabled": true})
    };
    let changes = json!({"providers": [
        entry(TARGET, json!({"gb": 1, "period": "monthly"})),
        entry(BLOCK, json!({"gb": 5, "period": "block"})),
    ]});
    let body = json!({"revision": first["revision"], "changes": changes});
    let (code, body) = send(
        addr,
        &admin_request("PATCH", "/api/v1/settings", &body.to_string()),
    )
    .await;
    assert_eq!(code, "HTTP/1.1 200 OK", "{body}");
    let revision = serde_json::from_str::<Value>(&body).unwrap()["revision"].clone();
    let path = format!("/api/v1/providers/{TARGET}/speed-test");
    let post = async |body: Value| {
        let (code, body) = send(addr, &admin_request("POST", &path, &body.to_string())).await;
        (
            code,
            serde_json::from_str::<Value>(&body).unwrap_or(Value::Null),
        )
    };
    let refused = [
        (json!({"revision": revision}), "HTTP/1.1 400 Bad Request"),
        (
            json!({"budget_bytes": 0, "revision": revision}),
            "HTTP/1.1 400 Bad Request",
        ),
        (
            json!({"budget_bytes": 1_000_000, "revision": "0190f6c4-0000-7000-8000-000000000000"}),
            "HTTP/1.1 409 Conflict",
        ),
        // The sibling's block quota needs consent.
        (
            json!({"budget_bytes": 1_000_000, "revision": revision}),
            "HTTP/1.1 400 Bad Request",
        ),
    ];
    for (body, code) in refused {
        assert_eq!(post(body.clone()).await.0, code, "{body}");
    }
    let unknown = admin_request(
        "POST",
        "/api/v1/providers/0190f6c4-0000-7000-8000-0000000000f9/speed-test",
        &json!({"budget_bytes": 1, "revision": revision}).to_string(),
    );
    assert_eq!(status(addr, &unknown).await, "HTTP/1.1 404 Not Found");

    // The target's quota is used up.
    let reset = admin_request(
        "POST",
        &format!("/api/v1/providers/{TARGET}/usage/reset"),
        &json!({"used_bytes": 1_000_000_000_u64}).to_string(),
    );
    assert_eq!(status(addr, &reset).await, "HTTP/1.1 200 OK");
    let (code, body) = post(json!({"budget_bytes": 1_000_000, "revision": revision,
        "allow_block": true}))
    .await;
    assert_eq!(code, "HTTP/1.1 409 Conflict", "{body}");
    assert!(body["error"].as_str().unwrap().contains("quota"), "{body}");

    let (_, body) = send(addr, &admin_request("GET", "/api/v1/provider-tests", "")).await;
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap()["job"],
        Value::Null
    );
    let stop = admin_request(
        "DELETE",
        "/api/v1/provider-tests/0190f6c4-0000-7000-8000-0000000000f9",
        "",
    );
    assert_eq!(status(addr, &stop).await, "HTTP/1.1 404 Not Found");
    cancel.cancel();
    server.await.unwrap().unwrap();
}

#[tokio::test]
async fn serves_every_api_on_one_port_and_applies_settings_live() {
    let (addr, cancel, server, database_url) = start().await;

    let get = "GET /api?mode=version&output=json HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n";
    assert_eq!(status(addr, get).await, "HTTP/1.1 200 OK");
    let propfind = "PROPFIND / HTTP/1.1\r\nHost: x\r\nDepth: 0\r\nConnection: close\r\n";
    assert_eq!(
        status(addr, &format!("{propfind}\r\n")).await,
        "HTTP/1.1 401 Unauthorized"
    );
    // admin:pw
    let admin_pw = format!("{propfind}Authorization: Basic YWRtaW46cHc=\r\n\r\n");
    assert_eq!(status(addr, &admin_pw).await, "HTTP/1.1 207 Multi-Status");

    // Browsers get the UI from any path the APIs and WebDAV do not own, client routes included.
    for page in ["/", "/queue"] {
        let get = format!("GET {page} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n");
        let (code, body) = send(addr, &get).await;
        assert_eq!(code, "HTTP/1.1 200 OK");
        assert!(body.starts_with("<!doctype html>"), "{body}");
    }
    let missing = "GET /assets/x.js HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n";
    assert_eq!(status(addr, missing).await, "HTTP/1.1 404 Not Found");
    let dav = "GET /content HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n";
    assert_eq!(status(addr, dav).await, "HTTP/1.1 401 Unauthorized");

    let spec = "GET /api/v1/openapi.json HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n";
    let (code, body) = send(addr, spec).await;
    assert_eq!(code, "HTTP/1.1 200 OK");
    let spec: Value = serde_json::from_str(&body).unwrap();
    assert!(spec["paths"]["/api/v1/settings"]["put"].is_object());
    assert_eq!(spec["info"]["version"], infinidysk::update::VERSION);
    let anonymous = "GET /api/v1/settings HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n";
    assert_eq!(status(addr, anonymous).await, "HTTP/1.1 401 Unauthorized");

    // Renaming the WebDAV user applies at once; the masked password round-trips unchanged.
    let (code, body) = send(addr, &admin_request("GET", "/api/v1/settings", "")).await;
    assert_eq!(code, "HTTP/1.1 200 OK");
    let mut view = serde_json::from_str::<Value>(&body).unwrap();
    assert!(
        !view["experiments"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["name"] == "idle-memory-trim")
    );
    let mut settings = view["settings"].take();
    assert_eq!(settings["webdav"]["password"], "********");
    settings["webdav"]["user"] = "dav".into();
    settings["network"]["trusted_proxies"] = serde_json::json!(["172.18.0.0/16"]);
    let put = admin_request("PUT", "/api/v1/settings", &settings.to_string());
    assert_eq!(status(addr, &put).await, "HTTP/1.1 200 OK");
    let (_, body) = send(addr, &admin_request("GET", "/api/v1/settings", "")).await;
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap()["settings"]["network"]["trusted_proxies"],
        serde_json::json!(["172.18.0.0/16"])
    );
    assert_eq!(status(addr, &admin_pw).await, "HTTP/1.1 401 Unauthorized");
    // dav:pw
    let dav_pw = format!("{propfind}Authorization: Basic ZGF2OnB3\r\n\r\n");
    assert_eq!(status(addr, &dav_pw).await, "HTTP/1.1 207 Multi-Status");

    // A refused setting names its path, so the UI can show the error on its field.
    let mut relative = settings.clone();
    relative["mount"]["dir"] = "mnt".into();
    let put = admin_request("PUT", "/api/v1/settings", &relative.to_string());
    let (code, body) = send(addr, &put).await;
    assert_eq!(code, "HTTP/1.1 400 Bad Request");
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap()["path"],
        "mount.dir"
    );

    // A remote rclone mount is told of changes only after a restart turned it on.
    let rc_calls = Arc::new(AtomicUsize::new(0));
    let rc_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let rc = rc_listener.local_addr().unwrap();
    tokio::spawn({
        let rc_calls = Arc::clone(&rc_calls);
        let recorder = axum::Router::new().fallback(move || {
            rc_calls.fetch_add(1, Ordering::SeqCst);
            async { Json(json!({ "forgotten": [] })) }
        });
        async move { axum::serve(rc_listener, recorder).await }
    });
    let restart_required = |settings: &Value| {
        let settings = settings.clone();
        async move {
            let put = admin_request("PUT", "/api/v1/settings", &settings.to_string());
            assert_eq!(status(addr, &put).await, "HTTP/1.1 200 OK");
            let (_, body) = send(addr, &admin_request("GET", "/api/v1/settings", "")).await;
            serde_json::from_str::<Value>(&body).unwrap()["restart_required"].clone()
        }
    };
    let mut remote = settings.clone();
    let mut exp = settings.clone();
    exp["experiments"] = json!(["win-floor"]);
    assert_eq!(restart_required(&exp).await, true);
    let mut par2 = settings.clone();
    par2["health"]["par2_repair"] = true.into();
    assert_eq!(restart_required(&par2).await, true);
    assert_eq!(restart_required(&settings).await, false);
    remote["rclone_rc"] = json!({ "enabled": false, "url": format!("http://{rc}/") });
    assert_eq!(restart_required(&remote).await, false, "off stays off");
    remote["rclone_rc"]["enabled"] = true.into();
    assert_eq!(restart_required(&remote).await, true);
    assert_eq!(restart_required(&settings).await, false);

    // Keys can be revealed; passwords cannot.
    let (code, body) = send(
        addr,
        &admin_request("GET", "/api/v1/settings/keys/sab.api_key", ""),
    )
    .await;
    assert_eq!(code, "HTTP/1.1 200 OK");
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap()["value"],
        "sabkey"
    );
    let password = admin_request("GET", "/api/v1/settings/keys/webdav.password", "");
    assert_eq!(status(addr, &password).await, "HTTP/1.1 404 Not Found");

    // Tracing turns on for a while and off again; nonsense is refused.
    let (code, body) = send(
        addr,
        &admin_request("PUT", "/api/v1/tracing", r#"{"minutes":15}"#),
    )
    .await;
    assert_eq!(code, "HTTP/1.1 200 OK");
    assert!(serde_json::from_str::<Value>(&body).unwrap()["until"].is_i64());
    let too_long = admin_request("PUT", "/api/v1/tracing", r#"{"minutes":100000}"#);
    assert_eq!(status(addr, &too_long).await, "HTTP/1.1 400 Bad Request");
    let off = admin_request("PUT", "/api/v1/tracing", r#"{"minutes":0}"#);
    assert_eq!(status(addr, &off).await, "HTTP/1.1 200 OK");
    let (_, body) = send(addr, &admin_request("GET", "/api/v1/tracing", "")).await;
    assert!(serde_json::from_str::<Value>(&body).unwrap()["until"].is_null());
    let missing = admin_request("GET", "/api/v1/traces/1", "");
    assert_eq!(status(addr, &missing).await, "HTTP/1.1 404 Not Found");

    // Adding an NZB announces a queue change on the event stream.
    let mut events = TcpStream::connect(addr).await.unwrap();
    let subscribe = admin_request("GET", "/api/v1/events", "");
    events.write_all(subscribe.as_bytes()).await.unwrap();
    let mut seen = Vec::new();
    let mut buf = [0; 4096];
    while !seen.windows(4).any(|w| w == b"\r\n\r\n") {
        let n = events.read(&mut buf).await.unwrap();
        assert_ne!(n, 0, "stream ended early");
        seen.extend_from_slice(&buf[..n]);
    }
    let head = String::from_utf8_lossy(&seen);
    assert!(head.contains("text/event-stream"));
    assert!(
        head.lines()
            .any(|l| l.eq_ignore_ascii_case("x-accel-buffering: no"))
    );
    let multipart = format!(
        "--b\r\nContent-Disposition: form-data; name=\"nzbfile\"; filename=\"job.nzb\"\r\n\r\n{NZB}\r\n--b--\r\n"
    );
    let add = format!(
        "POST /api?mode=addfile&apikey=sabkey HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\
         Content-Type: multipart/form-data; boundary=b\r\nContent-Length: {}\r\n\r\n{multipart}",
        multipart.len()
    );
    assert_eq!(status(addr, &add).await, "HTTP/1.1 200 OK");
    while !String::from_utf8_lossy(&seen).contains("event: queue") {
        let n = events.read(&mut buf).await.unwrap();
        assert_ne!(n, 0, "stream ended early");
        seen.extend_from_slice(&buf[..n]);
    }

    // The UI uploads into a configured category; unknown ones are refused.
    for (category, expected) in [
        ("tv", "HTTP/1.1 201 Created"),
        ("nope", "HTTP/1.1 400 Bad Request"),
    ] {
        let form = format!(
            "--b\r\nContent-Disposition: form-data; name=\"category\"\r\n\r\n{category}\r\n\
             --b\r\nContent-Disposition: form-data; name=\"nzb\"; filename=\"up.nzb\"\r\n\r\n{NZB}\r\n--b--\r\n"
        );
        let upload = format!(
            "POST /api/v1/queue HTTP/1.1\r\nHost: x\r\nConnection: close\r\nX-Api-Key: adminkey\r\n\
             Content-Type: multipart/form-data; boundary=b\r\nContent-Length: {}\r\n\r\n{form}",
            form.len()
        );
        assert_eq!(status(addr, &upload).await, expected, "{category}");
    }

    // The explorer lists the whole tree and keeps /content itself.
    let (code, body) = send(addr, &admin_request("GET", "/api/v1/files?path=/", "")).await;
    assert_eq!(code, "HTTP/1.1 200 OK");
    assert_eq!(serde_json::from_str::<Value>(&body).unwrap()["total"], 5);
    let flat = admin_request(
        "GET",
        "/api/v1/files?health=unchecked&sort=size&order=desc",
        "",
    );
    assert_eq!(status(addr, &flat).await, "HTTP/1.1 200 OK");
    let missing = admin_request("GET", "/api/v1/files?path=/content/nope", "");
    assert_eq!(status(addr, &missing).await, "HTTP/1.1 404 Not Found");

    // It keeps /content, offered categories, and other category folders until no files
    // are left in them.
    let db = infinidysk_db::Db::connect(&database_url).await.unwrap();
    let content = db.item(ItemId::CONTENT).await.unwrap().unwrap();
    let tv = db.item_by_path("/content/tv").await.unwrap().unwrap();
    let emptied = Item::child(&content, "gone", ItemKind::Directory).unwrap();
    let job = Item::child(&emptied, "job", ItemKind::Directory).unwrap();
    let full = Item::child(&content, "kept", ItemKind::Directory).unwrap();
    let file = Item::child(&full, "e.mkv", ItemKind::NzbFile).unwrap();
    let release = Item::child(&full, "release", ItemKind::Directory).unwrap();
    let inner = Item::child(&release, "e.mkv", ItemKind::NzbFile).unwrap();
    db.insert(
        &[
            emptied.clone(),
            job,
            full.clone(),
            file.clone(),
            release.clone(),
            inner.clone(),
        ],
        &[],
    )
    .await
    .unwrap();
    db.close().await;
    // A file below a category's folder offers that folder; one directly in a category, or a
    // folder, offers none.
    for (id, folder) in [
        (inner.id, json!(release.id.0)),
        (file.id, Value::Null),
        (release.id, Value::Null),
    ] {
        let removal = admin_request("GET", &format!("/api/v1/files/{id}/removal"), "");
        let (_, body) = send(addr, &removal).await;
        assert_eq!(
            serde_json::from_str::<Value>(&body).unwrap()["folder"],
            folder,
            "{id}"
        );
    }
    let refused = "HTTP/1.1 400 Bad Request";
    for (id, kept, removed) in [
        (content.id, json!("root"), refused),
        (tv.id, json!("configured"), refused),
        (full.id, json!("not_empty"), refused),
        (emptied.id, Value::Null, "HTTP/1.1 204 No Content"),
    ] {
        let removal = admin_request("GET", &format!("/api/v1/files/{id}/removal"), "");
        let (_, body) = send(addr, &removal).await;
        assert_eq!(serde_json::from_str::<Value>(&body).unwrap()["kept"], kept);
        let remove = admin_request("DELETE", &format!("/api/v1/files/{id}"), "");
        assert_eq!(status(addr, &remove).await, removed, "{id}");
    }
    // A removal that names the confirmed file count goes only while the folder still holds
    // that many files.
    for (files, removed) in [(2, "HTTP/1.1 409 Conflict"), (1, "HTTP/1.1 204 No Content")] {
        let remove = admin_request(
            "DELETE",
            &format!("/api/v1/files/{}?files={files}", release.id),
            "",
        );
        assert_eq!(status(addr, &remove).await, removed, "{files}");
    }

    // A signed link opens its one path without the download key.
    let link = admin_request("POST", "/api/v1/links", r#"{"path":"/README"}"#);
    let (_, body) = send(addr, &link).await;
    let url = serde_json::from_str::<Value>(&body).unwrap()["url"]
        .as_str()
        .unwrap()
        .to_owned();
    let view = |url: &str| format!("GET {url} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n");
    assert_eq!(status(addr, &view(&url)).await, "HTTP/1.1 200 OK");
    let other = url.replace("/view/README", "/view/content");
    assert_eq!(
        status(addr, &view(&other)).await,
        "HTTP/1.1 401 Unauthorized"
    );

    // Shutdown ends the open stream instead of waiting out the drain timeout.
    let started = std::time::Instant::now();
    cancel.cancel();
    server.await.unwrap().unwrap();
    assert!(started.elapsed() < std::time::Duration::from_secs(3));
    assert_eq!(
        rc_calls.load(Ordering::SeqCst),
        0,
        "an off install never calls RC"
    );
}

#[tokio::test]
async fn support_pack_holds_diagnostics_without_secrets() {
    use std::io::Read as _;

    let (addr, cancel, server, _) = start().await;
    let body = r#"{"note":"sabkey leaked, adminkey too","include_traces":true}"#;
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let request = admin_request("POST", "/api/v1/support-pack", body);
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut response = Vec::new();
    stream.read_to_end(&mut response).await.unwrap();
    let split = response.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let head = String::from_utf8_lossy(&response[..split]);
    assert!(head.starts_with("HTTP/1.1 200 OK"), "{head}");
    assert!(head.contains("application/zip"));

    let mut zip = zip::ZipArchive::new(std::io::Cursor::new(&response[split + 4..])).unwrap();
    let mut all = String::new();
    for i in 0..zip.len() {
        zip.by_index(i).unwrap().read_to_string(&mut all).unwrap();
    }
    assert!(!all.contains("sabkey") && !all.contains("adminkey"));
    let mut note = String::new();
    zip.by_name("NOTE.txt")
        .unwrap()
        .read_to_string(&mut note)
        .unwrap();
    assert_eq!(note, "[REDACTED] leaked, [REDACTED] too\n");
    for name in [
        "README.txt",
        "manifest.json",
        "settings.json",
        "system.json",
        "status/queue.json",
        "logs/recent.jsonl",
        "traces/index.json",
        "traces/fuse-ops.json",
        "status/resources.json",
        "status/runtime.json",
        "status/memory.json",
    ] {
        assert!(zip.by_name(name).is_ok(), "{name}");
    }
    if infinidysk_allocator::SUPPORTED {
        assert!(
            zip.by_name("status/malloc-info.xml").is_ok(),
            "status/malloc-info.xml"
        );
    }
    let json = |zip: &mut zip::ZipArchive<_>, name: &str| -> Value {
        let mut text = String::new();
        zip.by_name(name)
            .unwrap()
            .read_to_string(&mut text)
            .unwrap();
        serde_json::from_str(&text).unwrap()
    };
    let manifest = json(&mut zip, "manifest.json");
    assert_eq!(manifest["pack_version"], 7);
    // Unfinished torrent jobs, then finished ones.
    let torrents = json(&mut zip, "status/torrents.json");
    let none = serde_json::json!({ "torrents": [], "total": 0 });
    assert_eq!(torrents, serde_json::json!([none, none]));
    assert!(manifest["generated_unix_ms"].as_u64().unwrap() > 0);
    let resources = json(&mut zip, "status/resources.json");
    assert_eq!(resources["sample_every_ms"], 2000);
    assert!(resources["samples"].is_array());
    let runtime = json(&mut zip, "status/runtime.json");
    assert_eq!(runtime["sample_every_ms"], 2000);
    assert!(runtime["samples"].is_array());
    let memory = json(&mut zip, "status/memory.json");
    assert!(memory["subsystems"]["decoding_articles_bytes"].is_u64());
    assert!(memory["idle_trims"]["recent"].is_array());
    let ops = json(&mut zip, "traces/fuse-ops.json");
    assert_eq!(ops["min_took_us"], 1000);
    assert!(ops["ops"].is_array());

    let long = format!(r#"{{"note":"{}"}}"#, "a".repeat(10_001));
    let request = admin_request("POST", "/api/v1/support-pack", &long);
    assert_eq!(status(addr, &request).await, "HTTP/1.1 400 Bad Request");
    cancel.cancel();
    server.await.unwrap().unwrap();
}

/// Refresh commands the fake Sonarr received.
static REFRESHES: AtomicUsize = AtomicUsize::new(0);
/// Webhooks the fake Arrs were asked to save: (path, body).
static HOOKS: Mutex<Vec<(String, Value)>> = Mutex::new(Vec::new());
/// The fake Sonarr's queue records, and the removals it was asked for (path and query).
static QUEUE: Mutex<Vec<Value>> = Mutex::new(Vec::new());
static REMOVED: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// The distinct values of a webhook's `on*` event flags.
fn events(hook: &Value) -> std::collections::BTreeSet<bool> {
    let flags = hook.as_object().unwrap().iter();
    flags
        .filter(|(k, _)| k.starts_with("on"))
        .map(|(_, v)| v.as_bool().unwrap())
        .collect()
}

/// Answers like a Sonarr under `/sonarr` holding two masked SAB clients, and a Chaptarr
/// under `/chaptarr` holding two unmasked ones; `app` is our server.
async fn fake_arr(State(app): State<SocketAddr>, req: Request) -> Json<Value> {
    let sab = |id: i64, field: &str, category: &str, key: &str| {
        json!({
            "id": id, "name": format!("sab {id}"), "enable": true, "implementation": "Sabnzbd",
            "fields": [
                { "name": "host", "value": "127.0.0.1" },
                { "name": "port", "value": app.port() },
                { "name": "useSsl", "value": false },
                { "name": "urlBase", "value": "/sab" },
                { "name": "apiKey", "value": key },
                { "name": field, "value": category },
            ],
        })
    };
    let path = req.uri().path().to_owned();
    Json(match path.as_str() {
        // Sonarr v4: only the v3 API.
        "/sonarr/api" => json!({ "current": "v3", "deprecated": [] }),
        "/sonarr/api/v3/system/status" => json!({ "appName": "Sonarr", "version": "4.0.0" }),
        "/sonarr/api/v3/downloadclient" => json!([
            sab(1, "tvCategory", "TV", "********"),
            sab(2, "tvCategory", "anime", "********"),
            { "id": 3, "name": "torrents", "enable": true, "implementation": "QBittorrent", "fields": [] },
        ]),
        "/sonarr/api/v3/downloadclient/1" => sab(1, "tvCategory", "TV", "********"),
        "/sonarr/api/v3/downloadclient/2" => sab(2, "tvCategory", "anime", "********"),
        "/sonarr/api/v3/downloadclient/test" => {
            let body = axum::body::to_bytes(req.into_body(), usize::MAX)
                .await
                .unwrap();
            let client: Value = serde_json::from_slice(&body).unwrap();
            let fields = client["fields"].as_array().unwrap();
            let base = fields.iter().find(|f| f["name"] == "urlBase").unwrap()["value"]
                .as_str()
                .unwrap()
                .to_owned();
            // Client 1 holds our key; client 2 is another SABnzbd that answers here.
            let key = if client["id"] == 1 { "sabkey" } else { "wrong" };
            reqwest::get(format!(
                "http://{app}{base}/api?mode=get_config&apikey={key}"
            ))
            .await
            .unwrap();
            json!({})
        }
        "/chaptarr/api/v1/system/status" => json!({ "appName": "Chaptarr", "version": "0.9.0" }),
        "/sonarr/api/v3/notification" | "/chaptarr/api/v1/notification"
            if req.method() == axum::http::Method::GET =>
        {
            json!([])
        }
        "/sonarr/api/v3/notification" | "/chaptarr/api/v1/notification" => {
            assert_eq!(req.method(), axum::http::Method::POST);
            assert_eq!(req.uri().query(), Some("forceSave=true"));
            let body = axum::body::to_bytes(req.into_body(), usize::MAX)
                .await
                .unwrap();
            let hook: Value = serde_json::from_slice(&body).unwrap();
            // Any event left on enables it, and the Arr tests an enabled create.
            assert_eq!(events(&hook), [false].into());
            json!({ "id": 9 })
        }
        "/sonarr/api/v3/notification/9" | "/chaptarr/api/v1/notification/9" => {
            assert_eq!(req.method(), axum::http::Method::PUT);
            assert_eq!(req.uri().query(), Some("forceSave=true"));
            let body = axum::body::to_bytes(req.into_body(), usize::MAX)
                .await
                .unwrap();
            let hook: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(hook["id"], 9);
            assert_eq!(events(&hook), [true].into());
            HOOKS.lock().unwrap().push((path.clone(), hook));
            json!({})
        }
        "/sonarr/api/v3/command" => {
            let body = axum::body::to_bytes(req.into_body(), usize::MAX)
                .await
                .unwrap();
            let command: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(command["name"], "RefreshMonitoredDownloads");
            REFRESHES.fetch_add(1, Ordering::SeqCst);
            json!({})
        }
        "/chaptarr/api/v1/downloadclient" => {
            let mut books = sab(1, "ebookCategory", "books", "sabkey");
            books["fields"]
                .as_array_mut()
                .unwrap()
                .push(json!({ "name": "audiobookCategory", "value": "audiobooks" }));
            json!([books, sab(2, "audiobookCategory", "other", "otherkey")])
        }
        "/sonarr/api/v3/queue" => {
            let query = req.uri().query().unwrap_or_default();
            let param = |key: &str| -> usize {
                let found = query.split('&').find_map(|p| p.strip_prefix(key));
                found.unwrap().parse().unwrap()
            };
            let (page, size) = (param("page="), param("pageSize="));
            let (total, records): (usize, Vec<Value>) = {
                let queue = QUEUE.lock().unwrap();
                let page = queue.iter().skip((page - 1) * size).take(size);
                (queue.len(), page.cloned().collect())
            };
            json!({ "totalRecords": total, "records": records })
        }
        "/chaptarr/api/v1/queue" => json!({ "records": [] }),
        removed if removed.starts_with("/sonarr/api/v3/queue/") => {
            assert_eq!(req.method(), axum::http::Method::DELETE);
            let query = req.uri().query().unwrap_or_default();
            REMOVED.lock().unwrap().push(format!("{removed}?{query}"));
            let id: i64 = removed.rsplit('/').next().unwrap().parse().unwrap();
            QUEUE.lock().unwrap().retain(|r| r["id"] != id);
            json!({})
        }
        other => panic!("unexpected call to {other}"),
    })
}

#[tokio::test]
async fn tests_an_arr_connection_before_and_after_saving() {
    let (addr, cancel, server, _) = start().await;
    let arr_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let arr = arr_listener.local_addr().unwrap();
    let fake = axum::Router::new().fallback(fake_arr).with_state(addr);
    tokio::spawn(async move { axum::serve(arr_listener, fake).await });
    let test = |body: Value| admin_request("POST", "/api/v1/arr/test", &body.to_string());
    let id = "0192f0a0-0000-7000-8000-000000000001";
    let url = format!("http://{arr}/sonarr");

    let (code, body) = send(
        addr,
        &test(json!({ "name": "", "profile": "sonarr", "url": url, "api_key": "k" })),
    )
    .await;
    assert_eq!(code, "HTTP/1.1 200 OK");
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap()["version"],
        "4.0.0"
    );
    let (_, body) = send(
        addr,
        &test(json!({ "name": "x", "profile": "radarr", "url": url, "api_key": "k" })),
    )
    .await;
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap()["error"],
        "it answers as Sonarr, not Radarr"
    );
    let masked =
        json!({ "id": id, "name": "x", "profile": "sonarr", "url": url, "api_key": "********" });
    assert_eq!(
        status(addr, &test(masked.clone())).await,
        "HTTP/1.1 400 Bad Request"
    );

    // Disabled, so discovery leaves it alone.
    let (_, body) = send(addr, &admin_request("GET", "/api/v1/settings", "")).await;
    let mut settings = serde_json::from_str::<Value>(&body).unwrap()["settings"].take();
    settings["arr_instances"] = json!([
        { "id": id, "name": "x", "profile": "sonarr", "url": url, "api_key": "k", "enabled": false },
    ]);
    let put = admin_request("PUT", "/api/v1/settings", &settings.to_string());
    assert_eq!(status(addr, &put).await, "HTTP/1.1 200 OK");
    let (_, body) = send(addr, &test(masked)).await;
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap()["version"],
        "4.0.0"
    );

    cancel.cancel();
    server.await.unwrap().unwrap();
}

#[tokio::test]
async fn discovers_which_arr_download_clients_are_this_installation() {
    let (addr, cancel, server, database_url) = start().await;
    let arr_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let arr = arr_listener.local_addr().unwrap();
    let fake = axum::Router::new().fallback(fake_arr).with_state(addr);
    tokio::spawn(async move { axum::serve(arr_listener, fake).await });

    let (_, body) = send(addr, &admin_request("GET", "/api/v1/settings", "")).await;
    let mut settings = serde_json::from_str::<Value>(&body).unwrap()["settings"].take();
    settings["arr_instances"] = json!([
        { "name": "series", "profile": "sonarr", "url": format!("http://{arr}/sonarr"), "api_key": "k" },
        { "name": "books", "profile": "chaptarr", "url": format!("http://{arr}/chaptarr"), "api_key": "k" },
        { "name": "mislabeled", "profile": "whisparr", "url": format!("http://{arr}/sonarr"), "api_key": "k" },
        { "name": "off", "profile": "radarr", "url": format!("http://{arr}/off"), "api_key": "k", "enabled": false },
    ]);
    let put = admin_request("PUT", "/api/v1/settings", &settings.to_string());
    assert_eq!(status(addr, &put).await, "HTTP/1.1 200 OK");

    let request = admin_request("GET", "/api/v1/arr/status", "");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let found = loop {
        let (code, body) = send(addr, &request).await;
        assert_eq!(code, "HTTP/1.1 200 OK");
        let found: Value = serde_json::from_str(&body).unwrap();
        let instances = found["instances"].as_array().unwrap();
        if instances.len() == 3
            && instances.iter().all(|i| i["checked_at_ms"].is_i64())
            && instances
                .iter()
                .filter(|i| i["webhook_url"].is_string())
                .count()
                == 2
        {
            break found;
        }
        assert!(std::time::Instant::now() < deadline, "{found}");
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    };
    let clients = |name: &str| -> Vec<(String, String)> {
        let instance = found["instances"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["name"] == name)
            .unwrap();
        instance["clients"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| {
                let categories: Vec<&str> = c["categories"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|c| c.as_str().unwrap())
                    .collect();
                (
                    categories.join(","),
                    c["binding"].as_str().unwrap().to_owned(),
                )
            })
            .collect()
    };
    let pairs = |list: &[(&str, &str)]| -> Vec<(String, String)> {
        list.iter()
            .map(|(a, b)| ((*a).to_owned(), (*b).to_owned()))
            .collect()
    };
    assert_eq!(
        clients("series"),
        pairs(&[("TV", "verified"), ("anime", "unverified")])
    );
    assert_eq!(
        clients("books"),
        pairs(&[("audiobooks,books", "verified"), ("other", "other")])
    );
    assert_eq!(clients("mislabeled"), pairs(&[]));
    let mislabeled = found["instances"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["name"] == "mislabeled")
        .unwrap();
    assert_eq!(mislabeled["error"], "it answers as Sonarr, not Whisparr");
    let categories: Vec<(String, Value)> = found["categories"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| {
            (
                c["category"].as_str().unwrap().to_owned(),
                c["media"].clone(),
            )
        })
        .collect();
    assert_eq!(
        categories,
        [
            ("audiobooks".to_owned(), json!(["audio"])),
            ("books".to_owned(), json!(["book"])),
            ("tv".to_owned(), json!(["video"])),
        ]
    );
    assert!(!found.to_string().contains("sabkey"));

    // A job finishing in an owned category (here an invalid NZB, failed at once) tells
    // the owning Arr after the coalescing window.
    let multipart = "--b\r\nContent-Disposition: form-data; name=\"nzbfile\"; filename=\"bad.nzb\"\r\n\r\nnot xml\r\n--b--\r\n";
    let add = format!(
        "POST /api?mode=addfile&cat=tv&apikey=sabkey HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\
         Content-Type: multipart/form-data; boundary=b\r\nContent-Length: {}\r\n\r\n{multipart}",
        multipart.len()
    );
    send(addr, &add).await;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    while REFRESHES.load(Ordering::SeqCst) == 0 {
        assert!(std::time::Instant::now() < deadline, "no refresh sent");
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }

    webhooks(addr, &found, &database_url).await;
    queue_management(addr, &database_url).await;

    cancel.cancel();
    server.await.unwrap().unwrap();
}

/// What the rclone RC server and the Arr of
/// [`rclone_forget_finishes_before_the_owning_arr_is_told`] saw.
#[derive(Default)]
struct RcOrder {
    forgets: AtomicUsize,
    /// Answer 401 from now on.
    fail: AtomicBool,
    /// Holds the next forget below `content/` until `release`.
    gate: AtomicBool,
    arrived: tokio::sync::Notify,
    release: tokio::sync::Notify,
    released: AtomicBool,
    /// For each Arr refresh: whether the held forget had been answered.
    told: Mutex<Vec<bool>>,
}

async fn rc_forget(
    State(order): State<Arc<RcOrder>>,
    Json(body): Json<serde_json::Map<String, Value>>,
) -> axum::response::Response {
    use axum::response::IntoResponse as _;
    order.forgets.fetch_add(1, Ordering::SeqCst);
    if order.fail.load(Ordering::SeqCst) {
        return axum::http::StatusCode::UNAUTHORIZED.into_response();
    }
    let dirs: Vec<Value> = body
        .iter()
        .filter(|(k, _)| k.starts_with("dir"))
        .map(|(_, v)| v.clone())
        .collect();
    let below_content = dirs
        .iter()
        .any(|d| d.as_str().is_some_and(|d| d.starts_with("content/")));
    if below_content && order.gate.swap(false, Ordering::SeqCst) {
        order.arrived.notify_one();
        order.release.notified().await;
        order.released.store(true, Ordering::SeqCst);
    }
    Json(json!({ "forgotten": dirs })).into_response()
}

/// A Sonarr whose one SAB client holds our key and owns `tv`.
async fn rc_arr(
    State((app, order)): State<(SocketAddr, Arc<RcOrder>)>,
    req: Request,
) -> Json<Value> {
    Json(match req.uri().path() {
        "/s/api" => json!({ "current": "v3", "deprecated": [] }),
        "/s/api/v3/system/status" => json!({ "appName": "Sonarr", "version": "4.0.0" }),
        "/s/api/v3/downloadclient" => json!([{
            "id": 1, "name": "sab", "enable": true, "implementation": "Sabnzbd",
            "fields": [
                { "name": "host", "value": "127.0.0.1" },
                { "name": "port", "value": app.port() },
                { "name": "useSsl", "value": false },
                { "name": "urlBase", "value": "/sab" },
                { "name": "apiKey", "value": "sabkey" },
                { "name": "tvCategory", "value": "tv" },
            ],
        }]),
        "/s/api/v3/notification" if req.method() == axum::http::Method::GET => json!([]),
        "/s/api/v3/notification" => json!({ "id": 9 }),
        "/s/api/v3/queue" => json!({ "records": [] }),
        "/s/api/v3/command" => {
            let released = order.released.load(Ordering::SeqCst);
            order.told.lock().unwrap().push(released);
            json!({})
        }
        _ => json!({}),
    })
}

/// A one-file NZB of a small MKV, with the articles that hold it.
fn clip_nzb(prefix: &str) -> (Vec<infinidysk_testkit::Article>, String) {
    use std::fmt::Write as _;

    let mut clip = vec![7u8; 4000];
    clip[..4].copy_from_slice(&[0x1A, 0x45, 0xDF, 0xA3]);
    let articles = infinidysk_testkit::post(prefix, "Clip.mkv", &clip, 1000);
    let mut segments = String::new();
    for (number, article) in articles.iter().enumerate() {
        let (number, id) = (number + 1, &article.message_id);
        write!(
            segments,
            "<segment bytes=\"1021\" number=\"{number}\">{id}</segment>"
        )
        .unwrap();
    }
    let nzb = format!(
        "<?xml version=\"1.0\"?><nzb><file poster=\"p\" date=\"0\" subject=\"Clip.mkv\">\
         <groups><group>a.b</group></groups><segments>{segments}</segments></file></nzb>"
    );
    (articles, nzb)
}

#[tokio::test]
async fn rclone_forget_finishes_before_the_owning_arr_is_told() {
    let (mut articles, first) = clip_nzb("first");
    let (more, second) = clip_nzb("second");
    articles.extend(more);
    let provider = infinidysk_testkit::LoopbackServer::start(articles)
        .await
        .unwrap();
    let order = Arc::new(RcOrder::default());
    let rc_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let rc = rc_listener.local_addr().unwrap();
    let recorder = axum::Router::new()
        .route("/rc/vfs/forget", axum::routing::post(rc_forget))
        .with_state(Arc::clone(&order));
    tokio::spawn(async move { axum::serve(rc_listener, recorder).await });
    let (addr, cancel, server, _) = start_with(
        None,
        [
            ("INFINIDYSK__RCLONE_RC__ENABLED", "true".to_owned()),
            ("INFINIDYSK__RCLONE_RC__URL", format!("http://{rc}/rc")),
        ],
    )
    .await;
    let arr_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let arr = arr_listener.local_addr().unwrap();
    let fake = axum::Router::new()
        .fallback(rc_arr)
        .with_state((addr, Arc::clone(&order)));
    tokio::spawn(async move { axum::serve(arr_listener, fake).await });

    let wait = |what: &'static str, done: Box<dyn Fn() -> bool + Send>| async move {
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while !done() {
            assert!(std::time::Instant::now() < deadline, "{what}");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    // Startup forgets every root once, whatever changed while we were down.
    wait("startup forget", {
        let order = Arc::clone(&order);
        Box::new(move || order.forgets.load(Ordering::SeqCst) > 0)
    })
    .await;

    let (_, body) = send(addr, &admin_request("GET", "/api/v1/settings", "")).await;
    let mut settings = serde_json::from_str::<Value>(&body).unwrap()["settings"].take();
    settings["arr_instances"] = json!([
        { "name": "series", "profile": "sonarr", "url": format!("http://{arr}/s"), "api_key": "k" },
    ]);
    settings["providers"] = json!([{
        "hostname": "127.0.0.1", "port": provider.addr().port(), "tls": false,
    }]);
    let put = admin_request("PUT", "/api/v1/settings", &settings.to_string());
    assert_eq!(status(addr, &put).await, "HTTP/1.1 200 OK");
    let request = admin_request("GET", "/api/v1/arr/status", "");
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let (_, body) = send(addr, &request).await;
        let found: Value = serde_json::from_str(&body).unwrap();
        if found["categories"]
            .as_array()
            .is_some_and(|c| c.iter().any(|c| c["category"] == "tv"))
        {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "{found}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let add = |name: &str, nzb: &str| {
        let multipart = format!(
            "--b\r\nContent-Disposition: form-data; name=\"nzbfile\"; filename=\"{name}.nzb\"\r\n\r\n{nzb}\r\n--b--\r\n"
        );
        format!(
            "POST /api?mode=addfile&cat=tv&apikey=sabkey HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\
             Content-Type: multipart/form-data; boundary=b\r\nContent-Length: {}\r\n\r\n{multipart}",
            multipart.len()
        )
    };

    // The forget for a finished job's files is answered before its Arr hears of it.
    order.gate.store(true, Ordering::SeqCst);
    send(addr, &add("first", &first)).await;
    tokio::time::timeout(Duration::from_secs(20), order.arrived.notified())
        .await
        .expect("the Arr-bound forget arrives");
    assert!(order.told.lock().unwrap().is_empty(), "Arr told too early");
    order.release.notify_one();
    wait("first refresh", {
        let order = Arc::clone(&order);
        Box::new(move || !order.told.lock().unwrap().is_empty())
    })
    .await;
    assert_eq!(*order.told.lock().unwrap(), [true]);

    // A job that made no files changes no listing, so nothing is forgotten for it.
    let before = order.forgets.load(Ordering::SeqCst);
    send(addr, &add("bad", "not xml")).await;
    wait("refused refresh", {
        let order = Arc::clone(&order);
        Box::new(move || order.told.lock().unwrap().len() == 2)
    })
    .await;
    assert_eq!(order.forgets.load(Ordering::SeqCst), before);

    // A failed forget never holds the Arr back.
    order.fail.store(true, Ordering::SeqCst);
    send(addr, &add("second", &second)).await;
    wait("second refresh", {
        let order = Arc::clone(&order);
        Box::new(move || order.told.lock().unwrap().len() == 3)
    })
    .await;
    assert!(order.forgets.load(Ordering::SeqCst) > before);

    // The next Arr refresh first retries the missed forget, also with no listing change.
    order.fail.store(false, Ordering::SeqCst);
    let before = order.forgets.load(Ordering::SeqCst);
    send(addr, &add("bad again", "still not xml")).await;
    wait("recovering refresh", {
        let order = Arc::clone(&order);
        Box::new(move || order.told.lock().unwrap().len() == 4)
    })
    .await;
    assert!(order.forgets.load(Ordering::SeqCst) > before);

    cancel.cancel();
    server.await.unwrap().unwrap();
}

/// A file plays from its playback metadata alone. The NZB it came from is optional, and
/// only its presence turns the export on.
#[tokio::test]
async fn a_file_without_its_nzb_still_plays_and_offers_no_export() {
    use infinidysk_core::{BlobId, FileMeta, NzbFile, Segment, Segments, blob};

    let scenario = async {
        let home = ShutdownTempDir::new("nzb-export");
        let path = home.0.join("app.sqlite");
        let db = infinidysk_db::Db::connect(&format!("sqlite:{}", path.display()))
            .await
            .unwrap();
        let content = db.item(ItemId::CONTENT).await.unwrap().unwrap();
        let (mut files, mut articles) = (Vec::new(), Vec::new());
        for (name, data, kept) in [
            ("bare.bin", "only playback metadata", false),
            ("kept.bin", "playback metadata and the NZB", true),
        ] {
            let post = infinidysk_testkit::post(name, name, data.as_bytes(), data.len()).remove(0);
            let meta = FileMeta::Nzb(NzbFile {
                segments: Segments {
                    items: vec![Segment {
                        id: post.message_id.clone(),
                        size: u32::try_from(data.len()).unwrap(),
                        fallbacks: Vec::new(),
                    }],
                    sizes_trusted: true,
                    ..Segments::default()
                },
                proof: None,
            });
            let mut item = Item::child(&content, name, ItemKind::NzbFile).unwrap();
            item.size = Some(meta.size());
            let (meta_id, nzb_id) = (BlobId::new(), BlobId::new());
            item.meta_blob = Some(meta_id);
            item.nzb_blob = kept.then_some(nzb_id);
            let blobs = [
                (meta_id, &*blob::encode_meta(&meta).unwrap()),
                (nzb_id, &*blob::encode_nzb(NZB.as_bytes()).unwrap()),
            ];
            let stored = if kept { &blobs[..] } else { &blobs[..1] };
            db.insert(std::slice::from_ref(&item), stored)
                .await
                .unwrap();
            files.push((item, data, kept));
            articles.push(post);
        }
        db.close().await;

        let provider = infinidysk_testkit::LoopbackServer::start(articles)
            .await
            .unwrap();
        let port = provider.addr().port();
        let providers = json!([{"hostname": "127.0.0.1", "port": port, "tls": false}]);
        let env = [
            ("INFINIDYSK__PROVIDERS", providers.to_string()),
            ("INFINIDYSK__MOUNT__FUSE", "false".to_owned()),
            ("INFINIDYSK__UPDATE__CHECK", "false".to_owned()),
            ("INFINIDYSK__HEALTH__ENABLED", "false".to_owned()),
        ];
        let (addr, cancel, server, _) = launch_at(path, None, env, false).await;
        for (item, data, kept) in files {
            let details = format!("/api/v1/files/{}", item.id);
            let (code, body) = send(addr, &admin_request("GET", &details, "")).await;
            assert_eq!(code, "HTTP/1.1 200 OK", "{body}");
            let view: Value = serde_json::from_str(&body).unwrap();
            assert_eq!(view["entry"]["size"], data.len(), "{body}");
            assert!(view["segments"]["segments"].as_u64() > Some(0), "{body}");
            assert_eq!(view["has_nzb"], kept, "{body}");
            assert_eq!(
                (&view["entry"]["source"], &view["entry"]["hosted"]),
                (&serde_json::json!("usenet"), &Value::Null)
            );
            assert_eq!(view["entry"]["state"], "unchecked", "{body}");

            let export = admin_request("GET", &format!("{details}/nzb"), "");
            let (code, body) = send(addr, &export).await;
            if kept {
                assert_eq!((code.as_str(), body.as_str()), ("HTTP/1.1 200 OK", NZB));
            } else {
                assert_eq!(code, "HTTP/1.1 404 Not Found", "{body}");
            }

            let read = format!(
                "GET {} HTTP/1.1\r\nHost: x\r\nAuthorization: Basic YWRtaW46cHc=\r\nConnection: close\r\n\r\n",
                item.path
            );
            let (head, body) = exchange(addr, &read).await;
            assert!(head.starts_with("http/1.1 200 ok"), "{head}");
            assert_eq!(body, data.as_bytes());
        }
        cancel.cancel();
        server.await.unwrap().unwrap();
    };
    tokio::time::timeout(Duration::from_secs(30), scenario)
        .await
        .expect("the requests and the shutdown finish in time");
}

/// A refused submission kept no NZB, so it has none to download.
#[tokio::test]
async fn history_says_which_jobs_still_have_their_nzb() {
    use infinidysk_core::{BlobId, blob};

    let (addr, cancel, server, database_url) = start().await;
    // Nothing answers on port 1, so the fetch fails and the submission is refused.
    let add = "GET /api?mode=addurl&name=http://127.0.0.1:1/job.nzb&nzbname=refused&apikey=sabkey \
               HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n";
    let (code, body) = send(addr, add).await;
    assert_eq!(code, "HTTP/1.1 200 OK", "{body}");

    let db = infinidysk_db::Db::connect(&database_url).await.unwrap();
    let nzb = blob::encode_nzb(NZB.as_bytes()).unwrap();
    let kept = |name: &str, status: JobStatus| HistoryEntry {
        id: JobId::new(),
        // Not older: the cleanup at startup removes jobs past the history retention.
        created_at: infinidysk_db::now_ms(),
        file_name: format!("{name}.nzb"),
        job_name: name.to_owned(),
        category: "tv".to_owned(),
        status,
        total_bytes: 1,
        download_seconds: 1,
        fail_message: (status == JobStatus::Failed).then(|| "articles are missing".to_owned()),
        download_dir: None,
        nzb_blob: Some(BlobId::new()),
        storage: None,
    };
    let failed = kept("failed", JobStatus::Failed);
    let done = kept("done", JobStatus::Completed);
    for job in [&failed, &done] {
        let blobs = [(job.nzb_blob.unwrap(), &*nzb)];
        db.add_history(job, &[], &blobs).await.unwrap();
    }
    db.close().await;

    let list = admin_request("GET", "/api/v1/history", "");
    let (code, body) = send(addr, &list).await;
    assert_eq!(code, "HTTP/1.1 200 OK", "{body}");
    let jobs: Vec<Value> = serde_json::from_str(&body).unwrap();
    let job = |name: &str| jobs.iter().find(|j| j["name"] == name).unwrap();
    let action = |name: &str, method: &str, action: &str| {
        let id = job(name)["id"].as_str().unwrap();
        admin_request(method, &format!("/api/v1/history/{id}{action}"), "")
    };
    for (name, has_nzb, download) in [
        ("refused", false, "HTTP/1.1 404 Not Found"),
        ("failed", true, "HTTP/1.1 200 OK"),
        ("done", true, "HTTP/1.1 200 OK"),
    ] {
        assert_eq!(job(name)["has_nzb"], has_nzb, "{name}");
        let code = status(addr, &action(name, "GET", "/nzb")).await;
        assert_eq!(code, download, "{name}");
    }

    // The list a browser holds can be older than the job: the download checks again.
    let code = status(addr, &action("failed", "DELETE", "")).await;
    assert_eq!(code, "HTTP/1.1 204 No Content");
    let code = status(addr, &action("failed", "GET", "/nzb")).await;
    assert_eq!(code, "HTTP/1.1 404 Not Found");
    cancel.cancel();
    server.await.unwrap().unwrap();
}

/// Downloads stuck in an Arr queue for a known reason are removed; others are shown.
async fn queue_management(addr: SocketAddr, database_url: &str) {
    let db = infinidysk_db::Db::connect(database_url).await.unwrap();
    let (sample, unknown, single, pack) = (JobId::new(), JobId::new(), JobId::new(), JobId::new());
    for job in [sample, unknown, single, pack] {
        let history = HistoryEntry {
            id: job,
            created_at: 1,
            file_name: "job.nzb".to_owned(),
            job_name: "job".to_owned(),
            category: "tv".to_owned(),
            status: JobStatus::Completed,
            total_bytes: 1,
            download_seconds: 1,
            fail_message: None,
            download_dir: None,
            nzb_blob: None,
            storage: None,
        };
        db.add_history(&history, &[], &[]).await.unwrap();
    }
    db.close().await;
    let record = |id: i64, job: JobId, client: &str, message: &str| {
        json!({
            "id": id, "title": "release", "downloadId": job.to_string(), "downloadClient": client,
            "status": "completed", "trackedDownloadState": "importBlocked", "episodeId": id,
            "statusMessages": [{ "title": "e.mkv", "messages": [message] }],
        })
    };
    *QUEUE.lock().unwrap() = vec![
        record(7, sample, "sab 1", "Sample"),
        record(8, unknown, "sab 1", "Unknown Series"),
        // A second episode of the same pack repeats the message; it is shown once.
        record(10, unknown, "sab 1", "Unknown Series"),
        // Not our verified client, so left alone.
        record(9, sample, "sab 2", "Sample"),
    ];
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(25);
    while REMOVED.lock().unwrap().is_empty() {
        assert!(std::time::Instant::now() < deadline, "nothing removed");
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert_eq!(
        *REMOVED.lock().unwrap(),
        ["/sonarr/api/v3/queue/7?removeFromClient=true&blocklist=true&skipRedownload=false"]
    );
    let issues = series_queue_issues(addr, deadline, |issues| *issues != json!([])).await;
    assert_eq!(
        issues,
        json!([{ "kind": "download", "title": "release", "messages": ["Unknown Series"] }])
    );

    // A queue longer than one poll reads shows as read in part until a poll reads all of
    // it. Meanwhile a download whose entries are all in view is still settled, and one
    // split at the end of the read is shown if it needs the user but otherwise waits.
    let other = |id: i64| {
        json!({
            "id": id, "title": "other", "downloadId": format!("other {id}"),
            "downloadClient": "sab 2", "status": "downloading",
            "trackedDownloadState": "downloading", "statusMessages": [],
        })
    };
    *QUEUE.lock().unwrap() = std::iter::once(record(20, single, "sab 1", "Sample"))
        .chain((100..10_098).map(other))
        .chain((30..33).map(|id| record(id, pack, "sab 1", "Sample")))
        .collect();
    let removed = |id: i64| {
        format!(
            "/sonarr/api/v3/queue/{id}?removeFromClient=true&blocklist=true&skipRedownload=false"
        )
    };
    // Each step waits for up to two polls of 50 pages each, 10 s apart.
    let step = || std::time::Instant::now() + std::time::Duration::from_secs(45);
    // The first poll removes the single download and reads one entry of the pack; the next
    // reads two entries of the pack and reports the 10,001 left.
    let partial = |total: usize| json!({ "kind": "partial_queue", "read": 10_000, "total": total });
    series_queue_issues(addr, step(), |issues| *issues == json!([partial(10_001)])).await;
    assert_eq!(*REMOVED.lock().unwrap(), [removed(7), removed(20)]);

    // A download split at the end that needs the user is shown.
    QUEUE.lock().unwrap().splice(
        9_998..9_998,
        (40..42).map(|id| record(id, unknown, "sab 1", "Unknown Series")),
    );
    let user = json!({ "kind": "download", "title": "release", "messages": ["Unknown Series"] });
    series_queue_issues(addr, step(), |issues| {
        *issues == json!([user, partial(10_003)])
    })
    .await;
    assert_eq!(*REMOVED.lock().unwrap(), [removed(7), removed(20)]);

    QUEUE.lock().unwrap().retain(|r| r["title"] != "other");
    let deadline = step();
    while !REMOVED.lock().unwrap().contains(&removed(30)) {
        assert!(
            std::time::Instant::now() < deadline,
            "the whole pack was not settled"
        );
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    series_queue_issues(addr, deadline, |issues| *issues == json!([user])).await;
}

/// The `queue_issues` of the Arr named `series` once `done` accepts them.
async fn series_queue_issues(
    addr: SocketAddr,
    deadline: std::time::Instant,
    done: impl Fn(&Value) -> bool,
) -> Value {
    loop {
        let (_, body) = send(addr, &admin_request("GET", "/api/v1/arr/status", "")).await;
        let found: Value = serde_json::from_str(&body).unwrap();
        let series = found["instances"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["name"] == "series")
            .unwrap()
            .clone();
        if done(&series["queue_issues"]) {
            break series["queue_issues"].clone();
        }
        assert!(
            std::time::Instant::now() < deadline,
            "queue issues stayed {}",
            series["queue_issues"]
        );
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
}

/// Our webhook is on each Arr using us, and its deliveries track which items it owns.
async fn webhooks(addr: SocketAddr, found: &Value, database_url: &str) {
    let series = found["instances"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["name"] == "series")
        .unwrap();
    let id = series["id"].as_str().unwrap();
    assert_eq!(
        series["webhook_url"],
        format!(
            "http://127.0.0.1:{}/sab/api/v1/arr/{id}/webhook",
            addr.port()
        )
    );
    let hooks = HOOKS.lock().unwrap().clone();
    let paths: Vec<&str> = hooks.iter().map(|(p, _)| p.as_str()).collect();
    assert_eq!(paths.len(), 2, "{paths:?}");
    let (_, hook) = hooks
        .iter()
        .find(|(p, _)| p.starts_with("/sonarr"))
        .unwrap();
    assert!(hook["name"].as_str().unwrap().starts_with("infinidysk-"));
    assert_eq!(
        hook["fields"][3],
        json!({ "name": "password", "value": "sabkey" })
    );

    // A finished job holding one file, written beside the running server.
    let db = infinidysk_db::Db::connect(database_url).await.unwrap();
    let tv = db.item_by_path("/content/tv").await.unwrap().unwrap();
    let dir = Item::child(&tv, "job", ItemKind::Directory).unwrap();
    let file = Item::child(&dir, "e.mkv", ItemKind::NzbFile).unwrap();
    let job = JobId::new();
    let history = HistoryEntry {
        id: job,
        created_at: 1,
        file_name: "job.nzb".to_owned(),
        job_name: "job".to_owned(),
        category: "tv".to_owned(),
        status: JobStatus::Completed,
        total_bytes: 1,
        download_seconds: 1,
        fail_message: None,
        download_dir: Some(dir.id),
        nzb_blob: None,
        storage: None,
    };
    db.add_history(&history, &[dir, file.clone()], &[])
        .await
        .unwrap();

    let deliver_to = |base: &str, auth: &str, body: Value| {
        let body = body.to_string();
        format!(
            "POST {base}/api/v1/arr/{id}/webhook HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\
             Authorization: Basic {auth}\r\nContent-Type: application/json\r\n\
             Content-Length: {}\r\n\r\n{body}",
            body.len()
        )
    };
    let deliver = |auth: &str, body: Value| deliver_to("", auth, body);
    // infinidysk:sabkey, infinidysk:wrong
    let (ok, wrong) = ("aW5maW5pZHlzazpzYWJrZXk=", "aW5maW5pZHlzazp3cm9uZw==");
    let test = json!({ "eventType": "Test" });
    // An Arr whose client has the URL base `/sabnzbd` sends below it.
    for base in ["", "/sabnzbd"] {
        assert_eq!(
            status(addr, &deliver_to(base, wrong, test.clone())).await,
            "HTTP/1.1 401 Unauthorized"
        );
        assert_eq!(
            status(addr, &deliver_to(base, ok, test.clone())).await,
            "HTTP/1.1 200 OK"
        );
    }
    let imported = json!({
        "eventType": "Download", "downloadId": job.to_string(),
        "episodeFile": { "id": 9, "path": "/lib/S/e.mkv", "sourcePath": "/mnt/tv/job/e.mkv" },
    });
    assert_eq!(
        status(addr, &deliver(ok, imported)).await,
        "HTTP/1.1 200 OK"
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while db.owner_instances(file.id).await.unwrap().is_empty() {
        assert!(std::time::Instant::now() < deadline, "owner not recorded");
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    // Reassigning an episode in place (manualOverride) keeps the item and clears the old
    // file id; a rename under the new id moves the path. A manual delete under that id takes
    // the item once a lookup gave its owner the id: a path alone can be another file's.
    let overridden = json!({
        "eventType": "EpisodeFileDelete", "deleteReason": "manualOverride",
        "episodeFile": { "id": 9, "path": "/lib/S/e.mkv" },
    });
    assert_eq!(
        status(addr, &deliver(ok, overridden)).await,
        "HTTP/1.1 200 OK"
    );
    let series_id = uuid::Uuid::parse_str(id).unwrap();
    while db.owner_file(series_id, file.id).await.unwrap().is_some() {
        assert!(std::time::Instant::now() < deadline, "file id not cleared");
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(
        db.item(file.id).await.unwrap().is_some(),
        "manualOverride must keep the item"
    );
    let renamed = json!({
        "eventType": "Rename",
        "renamedEpisodeFiles": [{
            "id": 12, "path": "/lib/S/e1-e2.mkv", "previousPath": "/lib/S/e.mkv",
        }],
    });
    assert_eq!(status(addr, &deliver(ok, renamed)).await, "HTTP/1.1 200 OK");
    while db.owners(series_id).await.unwrap()[0].path != "/lib/S/e1-e2.mkv" {
        assert!(std::time::Instant::now() < deadline, "rename did not move");
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(
        db.owner_file(series_id, file.id).await.unwrap(),
        None,
        "a rename gives a cleared owner no id without checking the import history"
    );
    let owner = db.owners(series_id).await.unwrap().remove(0);
    assert!(db.refile_owner(series_id, &owner, 12).await.unwrap());
    let deleted = json!({
        "eventType": "EpisodeFileDelete", "deleteReason": "manual",
        "episodeFile": { "id": 12, "path": "/lib/S/e1-e2.mkv" },
    });
    assert_eq!(status(addr, &deliver(ok, deleted)).await, "HTTP/1.1 200 OK");
    while db.item(file.id).await.unwrap().is_some() {
        assert!(std::time::Instant::now() < deadline, "item not deleted");
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }

    // A STRM handed off for a video maps back to it by stem.
    let dir = Item::child(&tv, "job2", ItemKind::Directory).unwrap();
    let file = Item::child(&dir, "f.mkv", ItemKind::NzbFile).unwrap();
    let job = JobId::new();
    let history = HistoryEntry {
        id: job,
        job_name: "job2".to_owned(),
        download_dir: Some(dir.id),
        storage: Some("/strm/tv/job2".to_owned()),
        ..history
    };
    db.add_history(&history, &[dir, file.clone()], &[])
        .await
        .unwrap();
    let imported = json!({
        "eventType": "Download", "downloadId": job.to_string(),
        "episodeFile": { "id": 10, "path": "/lib/S/f.strm", "sourcePath": "/data/tv/job2/f.strm" },
    });
    assert_eq!(
        status(addr, &deliver(ok, imported)).await,
        "HTTP/1.1 200 OK"
    );
    while db.owner_instances(file.id).await.unwrap().is_empty() {
        assert!(
            std::time::Instant::now() < deadline,
            "STRM owner not recorded"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    db.close().await;
}

/// A multipart `POST /api/v1/nzb/inspect` of `fields` (name, file name, value).
fn inspect_request(key: &str, fields: &[(&str, Option<&str>, &str)]) -> String {
    use std::fmt::Write as _;

    let mut form = String::new();
    for (name, file, value) in fields {
        let file = file.map_or_else(String::new, |f| format!("; filename=\"{f}\""));
        write!(
            form,
            "--b\r\nContent-Disposition: form-data; name=\"{name}\"{file}\r\n\r\n{value}\r\n"
        )
        .unwrap();
    }
    form.push_str("--b--\r\n");
    format!(
        "POST /api/v1/nzb/inspect HTTP/1.1\r\nHost: x\r\nConnection: close\r\n{key}\
         Content-Type: multipart/form-data; boundary=b\r\nContent-Length: {}\r\n\r\n{form}",
        form.len()
    )
}

const ADMIN_KEY: &str = "X-Api-Key: adminkey\r\n";

#[tokio::test]
async fn nzb_inspection_needs_the_admin_key_and_a_valid_nzb() {
    let (addr, cancel, server, _) = start().await;
    let nzb = [("nzb", Some("job.nzb"), NZB)];
    assert_eq!(
        status(addr, &inspect_request("", &nzb)).await,
        "HTTP/1.1 401 Unauthorized"
    );
    for request in [
        admin_request("POST", "/api/v1/nzb/inspect", "{}"),
        inspect_request(ADMIN_KEY, &[("name", None, "job.nzb")]),
        inspect_request(ADMIN_KEY, &[("nzb", Some("job.nzb"), "<nzb/>")]),
    ] {
        assert_eq!(status(addr, &request).await, "HTTP/1.1 400 Bad Request");
    }

    let spec = "GET /api/v1/openapi.json HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n";
    let (_, body) = send(addr, spec).await;
    let spec: Value = serde_json::from_str(&body).unwrap();
    let operation = &spec["paths"]["/api/v1/nzb/inspect"]["post"];
    assert_eq!(
        operation["requestBody"]["content"]["multipart/form-data"]["schema"]["$ref"],
        "#/components/schemas/InspectUpload"
    );
    assert_eq!(
        spec["components"]["schemas"]["InspectUpload"]["required"],
        json!(["nzb"])
    );
    assert_eq!(
        operation["responses"]["200"]["content"]["application/json"]["schema"]["$ref"],
        "#/components/schemas/NzbInspection"
    );
    assert!(operation["responses"]["409"].is_object());
    for name in [
        "InspectedFile",
        "InspectedArchive",
        "InspectDiagnostics",
        "InspectStages",
    ] {
        let schema = &spec["components"]["schemas"][name];
        let required = schema["required"].as_array().unwrap();
        for field in schema["properties"].as_object().unwrap().keys() {
            assert!(
                required.iter().any(|value| value == field),
                "{name}.{field} must be required even when nullable"
            );
        }
    }
    cancel.cancel();
    server.await.unwrap().unwrap();
}

#[tokio::test]
async fn an_nzb_inspection_reports_files_stores_nothing_and_runs_one_at_a_time() {
    use std::fmt::Write as _;

    use infinidysk_testkit::{LoopbackServer, post};

    let mut clip = vec![7u8; 4000];
    clip[..4].copy_from_slice(&[0x1A, 0x45, 0xDF, 0xA3]);
    let articles = post("c", "Clip.mkv", &clip, 1000);
    let first_id = articles[0].message_id.clone();
    let mut segments = String::new();
    for (number, article) in articles.iter().enumerate() {
        let (number, id) = (number + 1, &article.message_id);
        write!(
            segments,
            "<segment bytes=\"1021\" number=\"{number}\">{id}</segment>"
        )
        .unwrap();
    }
    let nzb = format!(
        "<?xml version=\"1.0\"?><nzb><file poster=\"p\" date=\"0\" subject=\"Clip.mkv\">\
         <groups><group>a.b</group></groups><segments>{segments}</segments></file></nzb>"
    );
    let provider = LoopbackServer::start(articles).await.unwrap();
    let (addr, cancel, server, _) = start().await;
    let (_, body) = send(addr, &admin_request("GET", "/api/v1/settings", "")).await;
    let mut settings = serde_json::from_str::<Value>(&body).unwrap()["settings"].take();
    settings["providers"] = json!([{
        "hostname": "127.0.0.1", "port": provider.addr().port(), "tls": false,
    }]);
    let put = admin_request("PUT", "/api/v1/settings", &settings.to_string());
    assert_eq!(status(addr, &put).await, "HTTP/1.1 200 OK");

    let request = inspect_request(ADMIN_KEY, &[("nzb", Some("job.nzb"), &nzb)]);
    let (code, body) = send(addr, &request).await;
    assert_eq!(code, "HTTP/1.1 200 OK", "{body}");
    let report: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(report["manifest_complete"], true);
    assert_eq!(
        report["files"],
        json!([{
            "raw_path": "Clip.mkv", "planned_name": "job.mkv", "size_bytes": 4000,
            "media_extension": "mkv", "name_source": "subject",
            "archive_set_id": null, "nesting_depth": 0,
        }])
    );
    assert_eq!(report["archives"], json!([]));
    let diagnostics = &report["diagnostics"];
    assert_eq!(diagnostics["failure"], Value::Null);
    assert_eq!(diagnostics["warnings"], json!([]));
    assert_eq!(diagnostics["missing_first_segments"], json!([]));
    assert_eq!(diagnostics["article_requests"], 2);
    assert_eq!(diagnostics["inner_nzbs"], 0);
    assert!(diagnostics["stages"]["archives_ms"].is_u64());

    // The slot is free again, and `name` gives the release name.
    let named = inspect_request(
        ADMIN_KEY,
        &[
            ("name", None, "Readable Release.nzb"),
            ("nzb", Some("job.nzb"), &nzb),
        ],
    );
    let (code, body) = send(addr, &named).await;
    assert_eq!(code, "HTTP/1.1 200 OK", "{body}");
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap()["files"][0]["planned_name"],
        "Readable Release.mkv"
    );

    let (arrived, release) = provider.hold_article(&first_id);
    let first = tokio::spawn({
        let request = request.clone();
        async move { send(addr, &request).await }
    });
    tokio::time::timeout(Duration::from_secs(10), arrived)
        .await
        .expect("the first inspection reached the provider")
        .unwrap();
    let (code, body) = tokio::time::timeout(Duration::from_secs(10), send(addr, &request))
        .await
        .expect("the second request is refused while the provider is held");
    assert_eq!(code, "HTTP/1.1 409 Conflict");
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap()["error"],
        "an inspection is already running"
    );

    release.send(()).unwrap();
    let (code, body) = tokio::time::timeout(Duration::from_secs(10), first)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(code, "HTTP/1.1 200 OK", "{body}");
    assert_eq!(status(addr, &named).await, "HTTP/1.1 200 OK");

    let (arrived, release) = provider.hold_article(&first_id);
    let first = tokio::spawn(async move { send(addr, &request).await });
    tokio::time::timeout(Duration::from_secs(10), arrived)
        .await
        .expect("the next inspection reached the provider")
        .unwrap();

    // The provider stays held while the disconnected request must free its slot.
    first.abort();
    assert!(first.await.unwrap_err().is_cancelled());
    let invalid = inspect_request(ADMIN_KEY, &[("nzb", Some("job.nzb"), "<nzb/>")]);
    tokio::time::timeout(Duration::from_secs(10), async {
        while status(addr, &invalid).await == "HTTP/1.1 409 Conflict" {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the slot came free");
    assert_eq!(status(addr, &invalid).await, "HTTP/1.1 400 Bad Request");
    release.send(()).unwrap();

    for path in ["/api/v1/queue", "/api/v1/history"] {
        let (_, body) = send(addr, &admin_request("GET", path, "")).await;
        assert_eq!(body, "[]", "{path}");
    }
    cancel.cancel();
    server.await.unwrap().unwrap();
}

#[tokio::test]
async fn a_saved_provider_proxy_carries_every_provider_connection() {
    use infinidysk_testkit::{LoopbackServer, SocksProxy, post};

    let articles = post("p", "Clip.mkv", &[7u8; 2000], 1000);
    let nzb = format!(
        "<?xml version=\"1.0\"?><nzb><file poster=\"p\" date=\"0\" subject=\"Clip.mkv\">\
         <groups><group>a.b</group></groups><segments>\
         <segment bytes=\"1021\" number=\"1\">{}</segment>\
         <segment bytes=\"1021\" number=\"2\">{}</segment></segments></file></nzb>",
        articles[0].message_id, articles[1].message_id
    );
    let provider = LoopbackServer::start(articles).await.unwrap();
    // Only the proxy knows this provider name.
    let socks = SocksProxy::routing("news.invalid", 119, provider.addr())
        .await
        .unwrap();
    let (addr, cancel, server, _) = start().await;
    let (_, body) = send(addr, &admin_request("GET", "/api/v1/settings", "")).await;
    let mut settings = serde_json::from_str::<Value>(&body).unwrap()["settings"].take();
    assert_eq!(settings["network"]["provider_proxy"]["enabled"], false);
    settings["providers"] = json!([{ "hostname": "news.invalid", "port": 119, "tls": false }]);
    let put = admin_request("PUT", "/api/v1/settings", &settings.to_string());
    assert_eq!(status(addr, &put).await, "HTTP/1.1 200 OK");

    // A draft proxy is tried without saving it, up to the provider's greeting.
    let draft = json!({ "enabled": false, "host": "127.0.0.1", "port": socks.addr().port() });
    let check = |proxy: &Value| {
        admin_request(
            "POST",
            "/api/v1/providers/proxy-check",
            &json!({ "proxy": proxy }).to_string(),
        )
    };
    let (code, body) = send(addr, &check(&draft)).await;
    assert_eq!(code, "HTTP/1.1 200 OK", "{body}");
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap()["error"],
        Value::Null
    );
    assert_eq!(socks.connects(), ["news.invalid:119"]);
    // Bound but not listening, so the port refuses connections and no one else can take it.
    let reserved = tokio::net::TcpSocket::new_v4().unwrap();
    reserved.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let closed = reserved.local_addr().unwrap();
    let (_, body) = send(
        addr,
        &check(&json!({ "host": "127.0.0.1", "port": closed.port() })),
    )
    .await;
    let error = serde_json::from_str::<Value>(&body).unwrap()["error"].take();
    assert!(error.as_str().unwrap().contains("SOCKS5 proxy"), "{error}");
    let (_, body) = send(addr, &admin_request("GET", "/api/v1/settings", "")).await;
    let saved = serde_json::from_str::<Value>(&body).unwrap();
    assert_eq!(saved["settings"]["network"]["provider_proxy"]["host"], "");

    // Saved and on, it takes every provider connection at once.
    let mut settings = saved["settings"].clone();
    settings["network"]["provider_proxy"] = json!({
        "enabled": true, "host": "127.0.0.1", "port": socks.addr().port(),
    });
    let put = admin_request("PUT", "/api/v1/settings", &settings.to_string());
    assert_eq!(status(addr, &put).await, "HTTP/1.1 200 OK");
    let request = inspect_request(ADMIN_KEY, &[("nzb", Some("job.nzb"), &nzb)]);
    let (code, body) = send(addr, &request).await;
    assert_eq!(code, "HTTP/1.1 200 OK", "{body}");
    let report: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(report["diagnostics"]["failure"], Value::Null, "{report}");
    assert_eq!(report["files"][0]["size_bytes"], 2000);
    let provider_check = admin_request(
        "POST",
        "/api/v1/providers/check",
        &settings["providers"][0].to_string(),
    );
    let (_, body) = send(addr, &provider_check).await;
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap()["error"],
        Value::Null,
        "{body}"
    );
    assert!(socks.connects().len() >= 3, "{:?}", socks.connects());
    assert!(socks.connects().iter().all(|c| c == "news.invalid:119"));

    cancel.cancel();
    server.await.unwrap().unwrap();
}

#[tokio::test]
async fn a_proxy_patch_changes_only_the_proxy_and_refuses_a_stale_revision() {
    let (addr, cancel, server, _) = start().await;
    let get = async || -> Value {
        let (code, body) = send(addr, &admin_request("GET", "/api/v1/settings", "")).await;
        assert_eq!(code, "HTTP/1.1 200 OK", "{body}");
        serde_json::from_str(&body).unwrap()
    };
    let patch = async |revision: &Value, proxy: Value| -> (String, Value) {
        let body = json!({"revision": revision, "changes": {"network": {"provider_proxy": proxy}}});
        let (code, body) = send(
            addr,
            &admin_request("PATCH", "/api/v1/settings", &body.to_string()),
        )
        .await;
        (code, serde_json::from_str(&body).unwrap_or(Value::Null))
    };
    let proxy = |password: &str| {
        json!({"enabled": true, "host": "socks.example.invalid", "port": 1080,
            "username": "proxy-user", "password": password})
    };

    let opened = get().await;
    let (code, body) = patch(&opened["revision"], proxy("proxy-secret")).await;
    assert_eq!(code, "HTTP/1.1 200 OK", "{body}");
    assert_eq!(
        body["settings"]["network"]["provider_proxy"]["password"],
        "********"
    );

    // The provider list saves on its own and leaves the proxy on.
    let list = json!({"providers": [{"id": "0190f6c4-0000-7000-8000-0000000000f1",
        "name": "p", "hostname": "news.example", "enabled": false}]});
    let (code, listed) = send(
        addr,
        &admin_request(
            "PATCH",
            "/api/v1/settings",
            &json!({"revision": body["revision"], "changes": list}).to_string(),
        ),
    )
    .await;
    assert_eq!(code, "HTTP/1.1 200 OK", "{listed}");
    let body: Value = serde_json::from_str(&listed).unwrap();
    assert_eq!(
        body["settings"]["network"]["provider_proxy"]["enabled"],
        true
    );

    // Another admin changes an unrelated setting; a save from the stale tab is refused.
    let (code, _) = send(
        addr,
        &admin_request(
            "PATCH",
            "/api/v1/settings",
            &json!({"revision": body["revision"], "changes": {"queue": {"concurrency": 3}}})
                .to_string(),
        ),
    )
    .await;
    assert_eq!(code, "HTTP/1.1 200 OK");
    let (code, _) = patch(&body["revision"], proxy("********")).await;
    assert_eq!(code, "HTTP/1.1 409 Conflict");

    // On the current revision a masked password keeps the saved one, and the other
    // change stays.
    let now = get().await;
    let mut off = proxy("********");
    off["enabled"] = false.into();
    let (code, body) = patch(&now["revision"], off).await;
    assert_eq!(code, "HTTP/1.1 200 OK", "{body}");
    assert_eq!(body["settings"]["queue"]["concurrency"], 3);
    assert_eq!(
        body["settings"]["network"]["provider_proxy"]["enabled"],
        false
    );
    assert_eq!(
        body["settings"]["network"]["provider_proxy"]["password"],
        "********"
    );

    cancel.cancel();
    server.await.unwrap().unwrap();
}

/// PAR2 is off on a fresh install, but queued jobs can still be cancelled, by file or by
/// job ID. A cancel stops only the chosen job, and a repeated cancel is accepted.
#[tokio::test]
async fn queued_par2_jobs_stay_cancellable_with_par2_off() {
    use infinidysk_core::BlobId;
    use infinidysk_db::{Db, repair::Owner};

    let home = ShutdownTempDir::new("par2-cancel");
    tokio::time::timeout(Duration::from_secs(30), async {
        let (addr, cancel, server, database_url) = launch_at(
            home.0.join("app.sqlite"),
            None,
            [
                ("INFINIDYSK__MOUNT__FUSE", "false".to_owned()),
                ("INFINIDYSK__HEALTH__ENABLED", "false".to_owned()),
                ("INFINIDYSK__UPDATE__CHECK", "false".to_owned()),
            ],
            false,
        )
        .await;
        // Answering means the server finished its migrations.
        let (code, body) = send(addr, &admin_request("GET", "/api/v1/health/par2", "")).await;
        assert_eq!(code, "HTTP/1.1 200 OK", "{body}");
        let par2: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(par2["enabled"], false);

        let db = Db::connect(&database_url).await.unwrap();
        let content = db.item(ItemId::CONTENT).await.unwrap().unwrap();
        for (name, verify, by_job) in [
            ("repair-by-file.bin", false, false),
            ("verify-by-file.bin", true, false),
            ("repair-by-job.bin", false, true),
            ("verify-by-job.bin", true, true),
        ] {
            let mut item = Item::child(&content, name, ItemKind::NzbFile).unwrap();
            let (nzb, meta) = (BlobId::new(), BlobId::new());
            item.nzb_blob = Some(nzb);
            item.meta_blob = Some(meta);
            let id = item.id;
            let owner = Owner::Item(id);
            db.insert(&[item], &[(nzb, b"nzb"), (meta, b"meta")])
                .await
                .unwrap();
            let target = db.request_par2(owner, verify, 10).await.unwrap().unwrap();
            let other = db.request_par2(owner, !verify, 10).await.unwrap().unwrap();
            let path = match (by_job, verify) {
                (true, _) => format!("/api/v1/health/par2-jobs/{target}"),
                (false, false) => format!("/api/v1/files/{id}/par2"),
                (false, true) => format!("/api/v1/files/{id}/verify"),
            };
            let delete = admin_request("DELETE", &path, "");

            // Before the cancel, after it, and after a repeat.
            for (state, reason) in [(0, ""), (6, "cancelled"), (6, "cancelled")] {
                if state == 6 {
                    let code = status(addr, &delete).await;
                    assert_eq!(code, "HTTP/1.1 204 No Content", "{name}");
                }
                let job = db.par2_result(owner, verify).await.unwrap().unwrap();
                assert_eq!((job.id, job.state), (target, state), "{name}");
                assert_eq!(job.reason, reason, "{name}");
                assert_eq!((job.attempts, job.started_at), (0, None), "{name}");
                let job = db.par2_result(owner, !verify).await.unwrap().unwrap();
                assert_eq!((job.id, job.state), (other, 0), "{name}");
                assert_eq!(job.updated_at, 10, "{name}");
                assert_eq!((job.attempts, job.started_at), (0, None), "{name}");
            }
        }

        db.close().await;
        cancel.cancel();
        server.await.unwrap().unwrap();
    })
    .await
    .unwrap();
}

/// Adds `n` files that need action in one download folder, oldest first.
async fn files_that_need_action(db: &infinidysk_db::Db, n: i64) -> Vec<ItemId> {
    use infinidysk_db::{HealthState, HealthStatus, Recheck};
    let content = db.item(ItemId::CONTENT).await.unwrap().unwrap();
    let dir = Item::child(&content, "needs-action", ItemKind::Directory).unwrap();
    let mut items = vec![dir.clone()];
    let mut blobs = Vec::new();
    for i in 0..n {
        let mut file = Item::child(&dir, &format!("f{i}.mkv"), ItemKind::NzbFile).unwrap();
        file.created_at = 1_000 + i;
        file.size = Some(2_000_000);
        let blob = infinidysk_core::BlobId::new();
        file.meta_blob = Some(blob);
        items.push(file);
        blobs.push((blob, b"meta".as_slice()));
    }
    db.insert(&items, &blobs).await.unwrap();
    let status = HealthStatus {
        state: HealthState::ActionNeeded,
        ..HealthStatus::default()
    };
    for file in &items[1..] {
        db.set_health(file.id, &status, Recheck::None)
            .await
            .unwrap();
    }
    items[1..].iter().map(|f| f.id).collect()
}

fn listed(page: &Value) -> Vec<String> {
    page["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["item_id"].as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test]
async fn lists_the_files_that_need_action_a_page_at_a_time() {
    let (addr, cancel, server, database_url) = start().await;
    // Answering means the server finished its migrations.
    let all = admin_request("GET", "/api/v1/health/action-needed", "");
    let (_, body) = send(addr, &all).await;
    let page: Value = serde_json::from_str(&body).unwrap();
    assert_eq!((page["total"].as_u64(), listed(&page).len()), (Some(0), 0));
    let db = infinidysk_db::Db::connect(&database_url).await.unwrap();
    let ids = files_that_need_action(&db, 3).await;

    let get = admin_request("GET", "/api/v1/health/action-needed?limit=2&offset=1", "");
    let (code, body) = send(addr, &get).await;
    assert_eq!(code, "HTTP/1.1 200 OK");
    let page: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(page["total"], 3);
    assert_eq!(listed(&page), [ids[1].to_string(), ids[0].to_string()]);
    let file = &page["files"][0];
    assert_eq!(file["name"], "f1.mkv");
    assert_eq!(file["category"], "needs-action");
    assert_eq!(file["size_bytes"], 2_000_000);
    assert_eq!(file["added"], 1_001);
    assert_eq!(file["reason"], Value::Null);
    assert_eq!(file["requested"], Value::Null);
    assert_eq!(page["in_progress"], 0);

    // Select all reads every id in one answer, in list order.
    let get = admin_request("GET", "/api/v1/health/action-needed/ids", "");
    let (code, body) = send(addr, &get).await;
    assert_eq!(code, "HTTP/1.1 200 OK");
    let all: Value = serde_json::from_str(&body).unwrap();
    let newest_first: Vec<_> = ids.iter().rev().map(ToString::to_string).collect();
    assert_eq!(all["ids"], serde_json::json!(newest_first));

    db.close().await;
    cancel.cancel();
    server.await.unwrap().unwrap();
}

async fn set_state(db: &infinidysk_db::Db, id: ItemId, state: infinidysk_db::HealthState) {
    use infinidysk_db::{HealthStatus, Recheck};
    // Built on the file's status, so its `repair_request` guard matches.
    let (_, current) = db.health(id).await.unwrap().unwrap();
    let status = HealthStatus { state, ..current };
    assert!(db.set_health(id, &status, Recheck::None).await.unwrap());
}

async fn act(addr: SocketAddr, action: &str, ids: &[ItemId]) -> (String, Value) {
    let body = json!({ "action": action, "ids": ids.iter().map(|id| id.0).collect::<Vec<_>>() });
    let request = admin_request("POST", "/api/v1/health/action-needed", &body.to_string());
    let (code, body) = send(addr, &request).await;
    (code, serde_json::from_str(&body).unwrap_or(Value::Null))
}

/// Remove acts on the files the user confirmed, never on files that joined the list since:
/// a swap that keeps the count the same cannot redirect it.
#[tokio::test]
async fn acts_only_on_confirmed_files_that_still_need_action() {
    use infinidysk_db::HealthState;
    let (addr, cancel, server, database_url) = start().await;
    let all = admin_request("GET", "/api/v1/health/action-needed", "");
    assert_eq!(status(addr, &all).await, "HTTP/1.1 200 OK");
    let db = infinidysk_db::Db::connect(&database_url).await.unwrap();
    let ids = files_that_need_action(&db, 94).await;
    let (confirmed, later) = (&ids[..93], ids[93]);
    set_state(&db, later, HealthState::Healthy).await;

    // While the dialog is open, one confirmed file recovers and another file joins.
    set_state(&db, confirmed[0], HealthState::Healthy).await;
    set_state(&db, later, HealthState::ActionNeeded).await;
    let (_, body) = send(addr, &all).await;
    assert_eq!(serde_json::from_str::<Value>(&body).unwrap()["total"], 93);

    let (code, result) = act(addr, "remove", confirmed).await;
    assert_eq!(code, "HTTP/1.1 200 OK");
    assert_eq!(
        result,
        json!({
            "applied": 92,
            "skipped": [{ "reason": "left_state", "files": 1 }],
            "unfinished": [],
            "error": null,
        })
    );
    assert!(
        db.item(confirmed[0]).await.unwrap().is_some(),
        "it recovered"
    );
    assert!(db.item(confirmed[1]).await.unwrap().is_none());
    assert!(
        db.item(later).await.unwrap().is_some(),
        "it was not confirmed"
    );
    let (_, body) = send(addr, &all).await;
    let page: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(listed(&page), [later.to_string()]);

    // Sending the same request again changes nothing.
    let (_, result) = act(addr, "remove", confirmed).await;
    assert_eq!(result["applied"], 0);
    assert_eq!(
        result["skipped"],
        json!([
            { "reason": "left_state", "files": 1 },
            { "reason": "not_found", "files": 92 },
        ])
    );

    // A re-check starts the file over; a repeated id counts once.
    let (_, result) = act(addr, "check", &[later, later]).await;
    assert_eq!(
        (
            result["applied"].as_u64(),
            result["skipped"].as_array().map(Vec::len)
        ),
        (Some(1), Some(0))
    );
    let (_, status) = db.health(later).await.unwrap().unwrap();
    assert_eq!(status.state, HealthState::Unchecked);
    let (_, body) = send(addr, &all).await;
    let page: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(
        (page["total"].as_u64(), page["in_progress"].as_u64()),
        (Some(0), Some(1))
    );
    // It needs action again: the list says what was asked, and nothing is in progress.
    set_state(&db, later, HealthState::ActionNeeded).await;
    let (_, body) = send(addr, &all).await;
    let page: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(page["in_progress"], 0);
    assert_eq!(page["files"][0]["requested"]["action"], "check");
    assert!(page["files"][0]["requested"]["at"].as_i64().unwrap() > 0);

    // 1 to 1000 ids.
    let (code, _) = act(addr, "remove", &[]).await;
    assert_eq!(code, "HTTP/1.1 400 Bad Request");
    let many = vec![later; 1001];
    let (code, _) = act(addr, "check", &many).await;
    assert_eq!(code, "HTTP/1.1 400 Bad Request");

    db.close().await;
    cancel.cancel();
    server.await.unwrap().unwrap();
}

/// A fresh install shows no notice. After an upgrade the notice lists the new releases
/// until the viewer marks them seen, and a seen version is never lowered.
#[tokio::test]
async fn whats_new_shows_once_after_an_upgrade() {
    let get = || admin_request("GET", "/api/v1/whats-new", "");
    let seen = |version: &str| {
        admin_request(
            "POST",
            "/api/v1/whats-new/seen",
            &json!({ "version": version }).to_string(),
        )
    };

    let (addr, cancel, server, database_url) = start().await;
    let (code, body) = send(addr, &get()).await;
    assert_eq!(code, "HTTP/1.1 200 OK", "{body}");
    let fresh: Value = serde_json::from_str(&body).unwrap();
    let running = fresh["version"].as_str().unwrap().to_owned();
    assert_eq!(
        fresh["releases"],
        json!([]),
        "a fresh install shows nothing"
    );
    assert_eq!(fresh["since"], running.as_str());
    for bad in ["99.0.0", "not-a-version", "0.0.1"] {
        assert_eq!(
            send(addr, &seen(bad)).await.0,
            "HTTP/1.1 400 Bad Request",
            "{bad}"
        );
    }
    cancel.cancel();
    server.await.unwrap().unwrap();

    // The database last ran an old version: the next start is an upgrade.
    let db = infinidysk_db::Db::connect(&database_url).await.unwrap();
    db.write_config(&[("whats_new.version", "\"0.0.1\"")], &[])
        .await
        .unwrap();
    db.close().await;
    let path = std::path::PathBuf::from(database_url.strip_prefix("sqlite:").unwrap());
    let (addr, cancel, server, _) = launch_at(path, None, [], false).await;
    let upgraded: Value = serde_json::from_str(&send(addr, &get()).await.1).unwrap();
    assert_eq!(upgraded["since"], "0.0.1");
    let releases = upgraded["releases"].as_array().unwrap();
    if option_env!("INFINIDYSK_BUILD").is_none_or(str::is_empty) {
        assert!(!releases.is_empty(), "the upgrade shows the new releases");
        let newest = releases[0]["version"].as_str().unwrap();
        assert_eq!(send(addr, &seen(newest)).await.0, "HTTP/1.1 204 No Content");
        let after: Value = serde_json::from_str(&send(addr, &get()).await.1).unwrap();
        assert_eq!(after["releases"], json!([]));
        assert_eq!(after["since"], newest);
        // An older version is accepted but does not bring the notice back.
        if let Some(older) = releases.last().and_then(|r| r["version"].as_str())
            && older != newest
        {
            assert_eq!(send(addr, &seen(older)).await.0, "HTTP/1.1 204 No Content");
            let again: Value = serde_json::from_str(&send(addr, &get()).await.1).unwrap();
            assert_eq!(again["releases"], json!([]));
        }
    } else {
        assert!(releases.is_empty(), "unreleased builds show nothing");
    }
    cancel.cancel();
    server.await.unwrap().unwrap();
}

/// Flagged altmount read compatibility works end-to-end through the full HTTP router:
/// off returns 404; on serves `/api/files/stream`, `WebDAV` `legacy_paths`, and preserved
/// `/.ids` links, survives live settings saves, and flushes usage counters at shutdown.
#[tokio::test]
async fn altmount_flagged_read_paths_and_strm_play_and_persist_usage_at_shutdown() {
    use std::fmt::Write as _;

    use base64::Engine as _;
    use infinidysk::upgrade::{
        ALTMOUNT_PATHS_KEY, ALTMOUNT_STRM_KEY, ALTMOUNT_STRM_VERSION, AltmountPaths, AltmountStrm,
    };
    use infinidysk_core::{BlobId, FileMeta, NzbFile, Segment, Segments, blob};
    use infinidysk_db::HealthStatus;
    use infinidysk_testkit::{Corpus, LoopbackServer, post};
    use sha2::{Digest as _, Sha256};

    const ARTICLE: usize = 4096;
    struct TempDir(std::path::PathBuf);
    impl TempDir {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("infinidysk-{tag}-{}", ItemId::new()));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let sha256_hex = |s: &str| {
        let mut h = String::with_capacity(64);
        for b in Sha256::digest(s.as_bytes()) {
            let _ = write!(h, "{b:02x}");
        }
        h
    };

    let data = Corpus::generate(1025, 2, ARTICLE).data;
    let articles = post("am", "1.mkv", &data, ARTICLE);
    let nntp = LoopbackServer::start(articles.clone()).await.unwrap();

    // First verify a fresh non-altmount install returns 404 for `/api/files/stream`.
    let fresh_home = TempDir::new("am-p3-fresh");
    let (addr, cancel, server, _) =
        launch_at(fresh_home.0.join("app.sqlite"), None, [], false).await;
    let (code, _) = send(
        addr,
        "GET /api/files/stream?path=/tv/1/1.mkv&download_key=abc HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(code, "HTTP/1.1 404 Not Found");
    cancel.cancel();
    server.await.unwrap().unwrap();
    drop(fresh_home);

    // Seed a migrated altmount DB with one file, `legacy_paths`, and both compatibility flags.
    let migrated_home = TempDir::new("am-p3-migrated");
    let db_path = migrated_home.0.join("app.sqlite");
    let db = infinidysk_db::Db::connect(&format!("sqlite:{}", db_path.display()))
        .await
        .unwrap();
    let content = db.item(ItemId::CONTENT).await.unwrap().unwrap();
    let tv = Item::child(&content, "tv", ItemKind::Directory).unwrap();
    let rel = Item::child(&tv, "1", ItemKind::Directory).unwrap();
    let meta = FileMeta::Nzb(NzbFile {
        segments: Segments {
            items: articles
                .iter()
                .enumerate()
                .map(|(i, a)| Segment {
                    id: a.message_id.clone(),
                    size: u32::try_from(ARTICLE.min(data.len() - i * ARTICLE)).unwrap(),
                    fallbacks: Vec::new(),
                })
                .collect(),
            sizes_trusted: true,
            ..Segments::default()
        },
        proof: None,
    });
    let blob_id = BlobId::new();
    let meta_bytes = blob::encode_meta(&meta).unwrap();
    let mut media = Item::child(&rel, "1.mkv", ItemKind::NzbFile).unwrap();
    let preserved: ItemId = "0190a6f2-0c3e-7d4b-8a1f-abcdef012345".parse().unwrap();
    media.id = preserved;
    media.size = Some(meta.size());
    media.meta_blob = Some(blob_id);

    let download_key = sha256_hex("altmount-secret");
    let key_verifier = sha256_hex(&download_key);
    let paths_flag = serde_json::to_string(&AltmountPaths {
        mount_dir: "/mnt/altmount".to_owned(),
        uses: 0,
        last_used_ms: None,
        ..AltmountPaths::default()
    })
    .unwrap();
    let strm_flag = serde_json::to_string(&AltmountStrm {
        version: ALTMOUNT_STRM_VERSION,
        origin: "http://altmount:8080".to_owned(),
        decypharr_export: None,
        key_hashes: vec![key_verifier],
        uses: 0,
        last_used_ms: None,
    })
    .unwrap();
    db.import_items_with_legacy_paths(
        &[
            (tv, HealthStatus::default()),
            (rel, HealthStatus::default()),
            (media, HealthStatus::default()),
        ],
        &[(blob_id, meta_bytes.as_slice())],
        &[("tv/1/1.mkv".to_owned(), preserved)],
    )
    .await
    .unwrap();
    db.write_config(
        &[
            (ALTMOUNT_PATHS_KEY, &paths_flag),
            (ALTMOUNT_STRM_KEY, &strm_flag),
        ],
        &[],
    )
    .await
    .unwrap();
    db.close().await;

    let providers = json!([{
        "id": uuid::Uuid::now_v7(),
        "name": "loopback",
        "hostname": "127.0.0.1",
        "port": nntp.addr().port(),
        "tls": false,
        "username": "",
        "password": "",
        "max_connections": 2,
        "pipeline_depth": 2,
        "priority": 0,
        "enabled": true
    }])
    .to_string();
    let (addr, cancel, server, database_url) =
        launch_at(db_path, None, [("INFINIDYSK__PROVIDERS", providers)], false).await;

    // 1. Altmount STRM URL plays through `/api/files/stream` (wrong key fails with 401).
    let (head, _) = exchange(
        addr,
        "GET /api/files/stream?path=/tv/1/1.mkv&download_key=wrong HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(head.starts_with("http/1.1 401 "), "{head}");
    let (head, body) = exchange(
        addr,
        &format!(
            "GET /api/files/stream?path=/tv/1/1.mkv&download_key={download_key} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n"
        ),
    )
    .await;
    assert!(head.starts_with("http/1.1 200 "), "{head}");
    assert_eq!(body, data);

    // 2. Live settings patch must keep `altmount_strm` active in WebDAV Access.
    let (code, body) = send(addr, &admin_request("GET", "/api/v1/settings", "")).await;
    assert_eq!(code, "HTTP/1.1 200 OK", "{body}");
    let rev = serde_json::from_str::<Value>(&body).unwrap()["revision"].clone();
    let (code, body) = send(
        addr,
        &admin_request(
            "PATCH",
            "/api/v1/settings",
            &json!({"revision": rev, "changes": {"health": {"enabled": false}}}).to_string(),
        ),
    )
    .await;
    assert_eq!(code, "HTTP/1.1 200 OK", "{body}");
    let (head, body) = exchange(
        addr,
        &format!(
            "HEAD /api/files/stream?path=/tv/1/1.mkv&download_key={download_key} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n"
        ),
    )
    .await;
    assert!(head.starts_with("http/1.1 200 "), "{head}");
    assert_eq!(body, b"");

    // 3. Old path-based symlink path plays via WebDAV Basic auth past `ui::serve`, and
    //    preserved `/.ids` path plays natively.
    let basic = base64::engine::general_purpose::STANDARD.encode("admin:pw");
    let (head, body) = exchange(
        addr,
        &format!(
            "GET /tv/1/1.mkv HTTP/1.1\r\nHost: x\r\nAuthorization: Basic {basic}\r\nConnection: close\r\n\r\n"
        ),
    )
    .await;
    assert!(head.starts_with("http/1.1 200 "), "{head}");
    assert_eq!(body, data);

    let (head, body) = exchange(
        addr,
        &format!(
            "GET /{} HTTP/1.1\r\nHost: x\r\nAuthorization: Basic {basic}\r\nConnection: close\r\n\r\n",
            preserved.ids_path()
        ),
    )
    .await;
    assert!(head.starts_with("http/1.1 200 "), "{head}");
    assert_eq!(body, data);

    // 4. Graceful shutdown flushes both altmount usage counters into `config`.
    cancel.cancel();
    server.await.unwrap().unwrap();

    let db = infinidysk_db::Db::connect(&database_url).await.unwrap();
    let cfg: std::collections::HashMap<String, String> =
        db.config().await.unwrap().into_iter().collect();
    let saved_paths: AltmountPaths = serde_json::from_str(&cfg[ALTMOUNT_PATHS_KEY]).unwrap();
    let saved_strm: AltmountStrm = serde_json::from_str(&cfg[ALTMOUNT_STRM_KEY]).unwrap();
    assert_eq!(saved_paths.uses, 1);
    assert!(saved_paths.last_used_ms.is_some());
    assert_eq!(saved_strm.uses, 2);
    assert!(saved_strm.last_used_ms.is_some());
    db.close().await;
    drop(migrated_home);
}

#[tokio::test]
async fn sab_server_stats_reads_the_wired_metrics_store() {
    let path = std::env::temp_dir().join(format!("infinidysk-app-{}.sqlite", ItemId::new()));
    let metrics_path = path.with_extension("metrics.sqlite");
    let store = infinidysk_db::metrics::Metrics::open(&metrics_path)
        .await
        .unwrap();
    let now = infinidysk_db::now_ms();
    let provider_id = uuid::Uuid::now_v7();
    store
        .write(
            now,
            &[
                (format!("p.{provider_id}.stream.bytes"), 4096),
                (format!("p.{provider_id}.stream.retrieved"), 3),
            ],
            &[],
            &[],
        )
        .await
        .unwrap();
    store.close().await;

    let (addr, cancel, server, _db_url) = launch_at(path, None, [], false).await;

    // `Metrics::open` runs asynchronously in the metrics task; wait up to 5 s for it to open.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let body: Value = loop {
        let (head, raw) = send(
            addr,
            "GET /api?mode=server_stats&apikey=sabkey HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert_eq!(head, "HTTP/1.1 200 OK", "{raw}");
        let parsed: Value = serde_json::from_str(&raw).unwrap();
        if parsed["total"] == 4096 {
            break parsed;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "metrics store did not surface in server_stats before timeout: {parsed}"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    };
    assert_eq!(body["total"], 4096);
    assert!(body["servers"].is_object());

    cancel.cancel();
    server.await.unwrap().unwrap();
}

/// PAR2 repair is off by default, but a start still settles the claims a crash left open.
#[tokio::test]
async fn startup_settles_interrupted_repair_claims_with_par2_off() {
    use infinidysk_core::BlobId;
    use infinidysk_db::{Db, repair::Owner};

    let root = ShutdownTempDir::new("par2-interrupted");
    let path = root.0.join("app.sqlite");
    let db = Db::connect(&format!("sqlite:{}", path.display()))
        .await
        .unwrap();
    let parent = db.item(ItemId::CONTENT).await.unwrap().unwrap();
    let mut item = Item::child(&parent, "source.bin", ItemKind::NzbFile).unwrap();
    let (nzb, meta) = (BlobId::new(), BlobId::new());
    item.nzb_blob = Some(nzb);
    item.meta_blob = Some(meta);
    db.insert(&[item.clone()], &[(nzb, b"nzb"), (meta, b"meta")])
        .await
        .unwrap();
    let mut claims = Vec::new();
    for verify in [false, true] {
        db.request_par2(Owner::Item(item.id), verify, 10)
            .await
            .unwrap()
            .unwrap();
        claims.push(
            db.claim_par2_lane(10, verify, false)
                .await
                .unwrap()
                .unwrap(),
        );
    }
    db.close().await;

    let (addr, cancel, server, url) = launch_at(
        path,
        None,
        [
            ("INFINIDYSK__MOUNT__FUSE", "false".to_owned()),
            ("INFINIDYSK__HEALTH__ENABLED", "false".to_owned()),
        ],
        false,
    )
    .await;
    let request = admin_request("GET", "/api/v1/status", "");
    let code = tokio::time::timeout(Duration::from_secs(30), status(addr, &request))
        .await
        .unwrap();
    assert_eq!(code, "HTTP/1.1 200 OK");
    let db = Db::connect(&url).await.unwrap();
    let jobs = db.par2_jobs().await.unwrap();
    assert_eq!(jobs.len(), claims.len(), "startup queues no new work");
    for claim in claims {
        let job = jobs.iter().find(|job| job.id == claim.id).unwrap();
        assert_eq!((job.state, job.attempts, job.started_at), (4, 1, None));
        // One step closes the old claim; a second would be a new one.
        assert_eq!(job.claim_generation, claim.claim_generation + 1);
    }
    db.close().await;
    cancel.cancel();
    tokio::time::timeout(Duration::from_secs(30), server)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

struct ShutdownTempDir(std::path::PathBuf);

impl ShutdownTempDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("infinidysk-{tag}-{}", ItemId::new()));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for ShutdownTempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A graceful restart (`POST /api/v1/restart`) while both an active and a stalled `WebDAV`
/// playback connection are open still returns 202, drains playback cleanly, persists the
/// qualifying read time, clears the unread recording marker and preserves the observation
/// window across the next start.
#[tokio::test]
async fn graceful_restart_during_webdav_playback_keeps_unread_observation_window() {
    use infinidysk_core::{BlobId, FileMeta, NzbFile, Segment, Segments, blob};
    use infinidysk_testkit::{Corpus, LoopbackServer, post};

    const FLOOR_KEY: &str = "maintenance.unread_observed_since_ms";
    const RECORDING_KEY: &str = "maintenance.unread_recording";
    const FLOOR: &str = "1000";
    // 8 MiB: exceeds loopback TCP buffers for a stalled reader and streams many 256 KiB chunks.
    const ARTICLE: usize = 32 * 1024;
    const SEGMENTS: usize = 256;
    // `admin:pw`
    const BASIC: &str = "Basic YWRtaW46cHc=";

    let data = Corpus::generate(1025, SEGMENTS, ARTICLE).data;
    let articles = post("shut", "clip.mkv", &data, ARTICLE);
    let nntp = LoopbackServer::start(articles.clone()).await.unwrap();

    let home = ShutdownTempDir::new("unread-restart-playback");
    let db_path = home.0.join("app.sqlite");
    let db = infinidysk_db::Db::connect(&format!("sqlite:{}", db_path.display()))
        .await
        .unwrap();
    let content = db.item(ItemId::CONTENT).await.unwrap().unwrap();
    let tv = Item::child(&content, "tv", ItemKind::Directory).unwrap();
    let job = Item::child(&tv, "job", ItemKind::Directory).unwrap();
    let meta = FileMeta::Nzb(NzbFile {
        segments: Segments {
            items: articles
                .iter()
                .enumerate()
                .map(|(i, a)| Segment {
                    id: a.message_id.clone(),
                    size: u32::try_from(ARTICLE.min(data.len() - i * ARTICLE)).unwrap(),
                    fallbacks: Vec::new(),
                })
                .collect(),
            sizes_trusted: true,
            ..Segments::default()
        },
        proof: None,
    });
    let blob_id = BlobId::new();
    let meta_bytes = blob::encode_meta(&meta).unwrap();
    let mut media = Item::child(&job, "clip.mkv", ItemKind::NzbFile).unwrap();
    media.size = Some(meta.size());
    media.meta_blob = Some(blob_id);
    db.insert(&[tv], &[]).await.unwrap();
    let history = HistoryEntry {
        id: JobId::new(),
        created_at: 1,
        file_name: "job.nzb".into(),
        job_name: "job".into(),
        category: "tv".into(),
        status: JobStatus::Completed,
        total_bytes: meta.size(),
        download_seconds: 1,
        fail_message: None,
        download_dir: Some(job.id),
        nzb_blob: None,
        storage: None,
    };
    db.add_history(&history, &[job, media.clone()], &[(blob_id, &meta_bytes)])
        .await
        .unwrap();
    db.write_config(&[(FLOOR_KEY, FLOOR)], &[RECORDING_KEY])
        .await
        .unwrap();
    db.close().await;

    let providers = json!([{
        "id": uuid::Uuid::now_v7(),
        "name": "loopback",
        "hostname": "127.0.0.1",
        "port": nntp.addr().port(),
        "tls": false,
        "username": "",
        "password": "",
        "max_connections": 4,
        "pipeline_depth": 4,
        "priority": 0,
        "enabled": true
    }])
    .to_string();
    let (addr, _cancel, server, database_url) = launch_at(
        db_path.clone(),
        None,
        [
            ("INFINIDYSK__PROVIDERS", providers.clone()),
            ("INFINIDYSK__MOUNT__FUSE", "false".to_owned()),
        ],
        false,
    )
    .await;

    let req = format!(
        "GET /content/tv/job/clip.mkv HTTP/1.1\r\nHost: x\r\nAuthorization: {BASIC}\r\nConnection: close\r\n\r\n"
    );

    // 1. Active playback: read headers + >1% of the 8 MiB file (qualifying read), then trickle.
    let mut active = TcpStream::connect(addr).await.unwrap();
    active.write_all(req.as_bytes()).await.unwrap();
    let mut initial = vec![0_u8; 128 * 1024];
    let mut got = 0;
    while got < initial.len() {
        let n = tokio::time::timeout(Duration::from_secs(5), active.read(&mut initial[got..]))
            .await
            .expect("active stream delivers initial bytes")
            .unwrap();
        assert!(n > 0, "active stream closed before initial read");
        got += n;
    }
    assert!(initial.starts_with(b"HTTP/1.1 200 OK\r\n"));
    let draining = Arc::new(AtomicBool::new(false));
    let active_task = tokio::spawn({
        let draining = Arc::clone(&draining);
        async move {
            let mut total = got;
            let mut buf = [0_u8; 16 * 1024];
            loop {
                if !draining.load(Ordering::Acquire) {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                match active.read(&mut buf).await {
                    Ok(0) | Err(_) => return total,
                    Ok(n) => total += n,
                }
            }
        }
    });

    // 2. Stalled playback: read only the status line, then stop draining the socket.
    let mut stalled = TcpStream::connect(addr).await.unwrap();
    stalled.write_all(req.as_bytes()).await.unwrap();
    let mut status_line = [0_u8; 15];
    tokio::time::timeout(Duration::from_secs(5), stalled.read_exact(&mut status_line))
        .await
        .expect("stalled stream receives status line")
        .unwrap();
    assert_eq!(&status_line, b"HTTP/1.1 200 OK");

    // Wait until both WebDAV reads are registered before restarting.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let (code, body) = tokio::time::timeout_at(
            deadline.into(),
            send(addr, &admin_request("GET", "/api/v1/reads", "")),
        )
        .await
        .expect("reads request answered before the deadline");
        assert_eq!(code, "HTTP/1.1 200 OK");
        let reads: Vec<Value> = serde_json::from_str(&body).unwrap();
        if reads.len() == 2 {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "expected 2 open reads, got {}",
            reads.len()
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    // Trigger graceful restart; acknowledgement must still succeed with 202.
    let (code, _) = tokio::time::timeout(
        Duration::from_secs(10),
        send(addr, &admin_request("POST", "/api/v1/restart", "")),
    )
    .await
    .expect("restart request answered");
    assert_eq!(code, "HTTP/1.1 202 Accepted");

    let exit = tokio::time::timeout(Duration::from_secs(15), server)
        .await
        .expect("server stopped promptly during playback")
        .unwrap()
        .unwrap();
    assert_eq!(exit, Exit::Restart);

    // Drain bytes already buffered in the kernel loopback socket without the 50 ms trickle
    // sleep; we still assert EOF arrives and the stream was cut short before all 8 MiB.
    draining.store(true, Ordering::Release);
    let active_bytes = tokio::time::timeout(Duration::from_secs(5), active_task)
        .await
        .expect("active playback connection ended")
        .unwrap();
    assert!(
        active_bytes < data.len(),
        "active stream should be interrupted before finishing all {} bytes (got {active_bytes})",
        data.len()
    );
    drop(stalled);

    // Check database state: marker cleared, floor preserved, qualifying read persisted.
    let db = infinidysk_db::Db::connect(&database_url).await.unwrap();
    let config: std::collections::HashMap<String, String> =
        db.config().await.unwrap().into_iter().collect();
    assert_eq!(
        config.get(FLOOR_KEY).map(String::as_str),
        Some(FLOOR),
        "observation floor must survive graceful restart during playback"
    );
    assert!(
        !config.contains_key(RECORDING_KEY),
        "recording marker must be cleared after clean shutdown"
    );
    let saved_read = db.note_external_read(media.id, 1).await.unwrap();
    assert!(
        saved_read.is_some_and(|t| t > 1),
        "qualifying WebDAV read time must be saved before shutdown: {saved_read:?}"
    );
    db.close().await;

    // A subsequent start keeps the stored floor instead of restarting the window.
    let (addr2, cancel2, server2, _) = launch_at(
        db_path,
        None,
        [
            ("INFINIDYSK__PROVIDERS", providers),
            ("INFINIDYSK__MOUNT__FUSE", "false".to_owned()),
        ],
        false,
    )
    .await;
    // Wait until the second start has completed startup (including `Unread::load` and
    // `Unread::record`) and is serving HTTP before stopping it.
    let (ready_code, _) = tokio::time::timeout(
        Duration::from_secs(10),
        send(addr2, &admin_request("GET", "/api/v1/status", "")),
    )
    .await
    .expect("second start became ready");
    assert_eq!(ready_code, "HTTP/1.1 200 OK");
    cancel2.cancel();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(10), server2)
            .await
            .expect("second start stopped")
            .unwrap()
            .unwrap(),
        Exit::Stopped
    );
    let db = infinidysk_db::Db::connect(&database_url).await.unwrap();
    let config: std::collections::HashMap<String, String> =
        db.config().await.unwrap().into_iter().collect();
    assert_eq!(config.get(FLOOR_KEY).map(String::as_str), Some(FLOOR));
    assert!(!config.contains_key(RECORDING_KEY));
    db.close().await;
}

/// An unrelated slow HTTP request that outlives the 5 s HTTP drain does not reset the
/// remove-unread observation window when no tracked media read remains open.
#[tokio::test]
async fn unrelated_slow_http_request_past_drain_still_keeps_unread_window() {
    const FLOOR_KEY: &str = "maintenance.unread_observed_since_ms";
    const RECORDING_KEY: &str = "maintenance.unread_recording";
    const FLOOR: &str = "1000";
    // `admin:pw`
    const BASIC: &str = "Basic YWRtaW46cHc=";

    let home = ShutdownTempDir::new("unread-unrelated-http");
    let db_path = home.0.join("app.sqlite");
    let db = infinidysk_db::Db::connect(&format!("sqlite:{}", db_path.display()))
        .await
        .unwrap();
    db.write_config(&[(FLOOR_KEY, FLOOR)], &[RECORDING_KEY])
        .await
        .unwrap();
    db.close().await;

    let (addr, cancel, server, database_url) = launch_at(
        db_path,
        None,
        [("INFINIDYSK__MOUNT__FUSE", "false".to_owned())],
        false,
    )
    .await;

    // Hold open an unrelated PUT request body that never completes, forcing the 5 s HTTP
    // drain to time out without opening any VFS read session.
    let mut slow_upload = TcpStream::connect(addr).await.unwrap();
    slow_upload
        .write_all(
            format!(
                "PUT /nzbs/tv/slow.nzb HTTP/1.1\r\nHost: x\r\nAuthorization: {BASIC}\r\n\
                 Content-Length: 1000\r\n\r\n"
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    // Confirm the server is accepting requests before triggering shutdown.
    let (ready_code, _) = tokio::time::timeout(
        Duration::from_secs(10),
        send(addr, &admin_request("GET", "/api/v1/status", "")),
    )
    .await
    .expect("status request answered");
    assert_eq!(ready_code, "HTTP/1.1 200 OK");

    let stopping = std::time::Instant::now();
    cancel.cancel();
    let exit = tokio::time::timeout(Duration::from_secs(15), server)
        .await
        .expect("server stopped after HTTP drain timeout")
        .unwrap()
        .unwrap();
    assert_eq!(exit, Exit::Stopped);
    // Only an in-flight request holds graceful shutdown for the whole 5 s drain; an idle or
    // undispatched connection closes at once. So this proves the drain deadline fired.
    assert!(
        stopping.elapsed() >= Duration::from_millis(4_500),
        "the slow PUT must hold shutdown until the HTTP drain deadline, stopped after {:?}",
        stopping.elapsed()
    );
    drop(slow_upload);

    let db = infinidysk_db::Db::connect(&database_url).await.unwrap();
    let config: std::collections::HashMap<String, String> =
        db.config().await.unwrap().into_iter().collect();
    assert_eq!(
        config.get(FLOOR_KEY).map(String::as_str),
        Some(FLOOR),
        "unrelated slow HTTP must not reset the observation window"
    );
    assert!(
        !config.contains_key(RECORDING_KEY),
        "recording marker must be cleared when no tracked reads remained open"
    );
    db.close().await;
}

#[tokio::test]
async fn cache_pin_serves_offline_after_restart_and_releases_only_the_last_source() {
    use infinidysk_core::{BlobId, FileMeta, NzbFile, Segment, Segments, blob};
    use infinidysk_testkit::{LoopbackServer, post};
    async fn wait_ready(addr: SocketAddr, path: &str) {
        tokio::time::timeout(Duration::from_secs(10), async {
            let mut poll = tokio::time::interval(Duration::from_millis(50));
            loop {
                poll.tick().await;
                let (code, body) = send(addr, &admin_request("GET", path, "")).await;
                assert_eq!(code, "HTTP/1.1 200 OK", "{body}");
                let view: Value = serde_json::from_str(&body).unwrap();
                match view["state"].as_str() {
                    Some("pinned") => {
                        assert_eq!(view["segments_ready"], 3);
                        break;
                    }
                    Some("queued" | "pinning") => (),
                    Some("failed") => assert_eq!(
                        view["reason"],
                        "The disk cache or file metadata is unavailable."
                    ),
                    _ => panic!("{body}"),
                }
            }
        })
        .await
        .expect("pin should finish");
    }
    let root = std::env::temp_dir().join(format!("pin-api-{}", ItemId::new()));
    std::fs::create_dir_all(&root).unwrap();
    let path = root.join("test.sqlite");
    let data: Vec<u8> = (0..3072).map(|i| u8::try_from(i % 251).unwrap()).collect();
    let posts = post("test-pin", "item.bin", &data, 1024);
    // The file ends one byte before the end of its final posted article.
    let data = &data[..3071];
    let meta = FileMeta::Nzb(NzbFile {
        segments: Segments {
            items: posts
                .iter()
                .enumerate()
                .map(|(i, p)| Segment {
                    id: p.message_id.clone(),
                    size: if i == 2 { 1023 } else { 1024 },
                    fallbacks: Vec::new(),
                })
                .collect(),
            sizes_trusted: false,
            ..Segments::default()
        },
        proof: None,
    });
    let provider = LoopbackServer::start(posts.clone()).await.unwrap();
    let (first, start) = provider.hold_article(&posts[0].message_id);
    let (last, finish) = provider.hold_article(&posts[2].message_id);
    let (addr, cancel, server, url) = launch_at(path.clone(), None, [], false).await;
    let (_, body) = send(addr, &admin_request("GET", "/api/v1/settings", "")).await;
    let mut settings = serde_json::from_str::<Value>(&body).unwrap()["settings"].take();
    settings["providers"] =
        json!([{"hostname":"127.0.0.1","port":provider.addr().port(),"tls":false}]);
    settings["performance"]["disk_cache_enabled"] = json!(true);
    settings["performance"]["memory_cache_enabled"] = json!(false);
    settings["performance"]["disk_cache_dir"] = json!(root.join("cache"));
    settings["health"]["enabled"] = json!(false);
    let (code, body) = send(
        addr,
        &admin_request("PUT", "/api/v1/settings", &settings.to_string()),
    )
    .await;
    assert_eq!(code, "HTTP/1.1 200 OK", "{body}");
    let db = infinidysk_db::Db::connect(&url).await.unwrap();
    let parent = db.item(ItemId::CONTENT).await.unwrap().unwrap();
    let mut item = Item::child(&parent, "item.bin", ItemKind::NzbFile).unwrap();
    let blob = BlobId::new();
    item.meta_blob = Some(blob);
    item.size = Some(data.len() as u64);
    let mut exact = Item::child(&parent, "exact.bin", ItemKind::NzbFile).unwrap();
    exact.id = ItemId(uuid::Uuid::from_u128(42));
    assert!(
        exact.id < item.id,
        "the failed job must sort first on restart"
    );
    let exact_blob = BlobId::new();
    exact.meta_blob = Some(exact_blob);
    exact.size = item.size;
    let exact_id = exact.id;
    let strict = format!("/api/v1/files/{exact_id}/pin?source=manual");
    let mut strict_meta = meta.clone();
    strict_meta.segment_lists_mut()[0].sizes_trusted = true;
    db.insert(
        &[item.clone(), exact],
        &[
            (blob, &blob::encode_meta(&meta).unwrap()),
            (exact_blob, &blob::encode_meta(&strict_meta).unwrap()),
        ],
    )
    .await
    .unwrap();
    let (_, body) = send(
        addr,
        &admin_request(
            "GET",
            "/api/v1/files/resolve?path=%2Fcontent%2Fitem.bin",
            "",
        ),
    )
    .await;
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap()["item_id"],
        json!(item.id)
    );
    let pin = format!("/api/v1/files/{}/pin", item.id);
    let app = format!("{pin}?source=next-up");
    let manual = format!("{pin}?source=manual");
    assert_eq!(
        status(addr, &admin_request("PUT", &pin, "{}")).await,
        "HTTP/1.1 400 Bad Request"
    );
    assert_eq!(
        status(addr, &admin_request("PUT", &app, r#"{"ttl_seconds":0}"#)).await,
        "HTTP/1.1 400 Bad Request"
    );
    let (code, body) = send(
        addr,
        &admin_request("PUT", &app, r#"{"ttl_seconds":604800}"#),
    )
    .await;
    assert_eq!(code, "HTTP/1.1 202 Accepted", "{body}");
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap()["state"],
        "queued"
    );
    // Join before the final fetch, then release the stricter pin while
    // its length check is in flight. The remaining pin can use the body.
    tokio::time::timeout(Duration::from_secs(10), async {
        first.await.unwrap();
        assert_eq!(
            status(addr, &admin_request("PUT", &strict, "{}")).await,
            "HTTP/1.1 202 Accepted"
        );
        start.send(()).unwrap();
        last.await.unwrap();
        assert_eq!(
            status(addr, &admin_request("DELETE", &strict, "")).await,
            "HTTP/1.1 204 No Content"
        );
        finish.send(()).unwrap();
    })
    .await
    .unwrap();
    wait_ready(addr, &pin).await;
    let (code, body) = send(addr, &admin_request("PUT", &app, r#"{"ttl_seconds":3600}"#)).await;
    assert_eq!(code, "HTTP/1.1 200 OK", "{body}");
    let renewed: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(renewed["sources"].as_array().unwrap().len(), 1);
    assert!(renewed["expires_at"].as_i64().unwrap() > infinidysk_db::now_ms());
    let (_, body) = send(
        addr,
        &admin_request("GET", "/api/v1/files?path=%2Fcontent", ""),
    )
    .await;
    let listing: Value = serde_json::from_str(&body).unwrap();
    let entry = listing["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["item_id"] == json!(item.id))
        .expect("the pinned file appears alongside the category directories");
    assert_eq!(entry["pin_state"], "pinned");
    assert_eq!(provider.body_commands(), 4);
    assert_eq!(
        status(addr, &admin_request("PUT", &manual, "{}")).await,
        "HTTP/1.1 200 OK"
    );
    assert_eq!(
        status(addr, &admin_request("DELETE", &app, "")).await,
        "HTTP/1.1 204 No Content"
    );
    let (_, body) = send(
        addr,
        &admin_request("GET", "/api/v1/pins?source=manual", ""),
    )
    .await;
    let page: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(page["total"], 1);
    assert_eq!(
        page["entries"][0]["sources"],
        json!([{"name":"manual","expires_at":null}])
    );
    settings["performance"]["disk_cache_enabled"] = json!(false);
    assert_eq!(
        status(
            addr,
            &admin_request("PUT", "/api/v1/settings", &settings.to_string())
        )
        .await,
        "HTTP/1.1 409 Conflict"
    );
    cancel.cancel();
    server.await.unwrap().unwrap();
    drop(provider);
    // A failed request can share the first two copies, but its shorter
    // final length must not disqualify the ready file during restoration.
    strict_meta.segment_lists_mut()[0].items[2].size -= 1;
    db.update_blob(exact_blob, &blob::encode_meta(&strict_meta).unwrap())
        .await
        .unwrap();
    let revision = db.item_meta_generation(exact_id).await.unwrap().unwrap();
    assert!(
        db.save_cache_pin(exact_id, "manual", None, revision)
            .await
            .unwrap()
            .is_some()
    );
    db.fail_cache_pin(exact_id, revision).await.unwrap();
    drop(db);
    // Keep the cache path unavailable at startup, then restore the volume.
    let dir = root.join("cache");
    let saved = root.join("offline");
    std::fs::rename(&dir, &saved).unwrap();
    std::fs::write(&dir, b"blocked").unwrap();
    let (addr, cancel, server, _) = launch_at(path, None, [], false).await;
    let (_, body) = send(addr, &admin_request("GET", &pin, "")).await;
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap()["state"],
        "failed"
    );
    let restored = root.join("restored");
    std::os::unix::fs::symlink(&saved, &restored).unwrap();
    std::fs::rename(&restored, &dir).unwrap();
    wait_ready(addr, &pin).await;
    for (range, expected) in [("", data), ("Range: bytes=932-1111\r\n", &data[932..1112])] {
        let request = format!(
            "GET /content/item.bin HTTP/1.1\r\nHost: x\r\nAuthorization: Basic YWRtaW46cHc=\r\n{range}Connection: close\r\n\r\n"
        );
        let (head, body) = exchange(addr, &request).await;
        assert_eq!(body, expected, "{head}");
    }
    assert_eq!(
        status(addr, &admin_request("DELETE", &manual, "")).await,
        "HTTP/1.1 204 No Content"
    );
    let (_, body) = send(addr, &admin_request("GET", "/api/v1/status", "")).await;
    let view: Value = serde_json::from_str(&body).unwrap();
    let retained = view["disk_cache"]["committed_bytes"].as_u64().unwrap();
    // All three articles have equal length and equal-length IDs.
    let used = view["disk_cache"]["used_bytes"].as_u64().unwrap();
    assert_eq!(retained * 3, used * 2);
    assert_eq!(
        status(addr, &admin_request("DELETE", &strict, "")).await,
        "HTTP/1.1 204 No Content"
    );
    let (_, body) = send(addr, &admin_request("GET", "/api/v1/status", "")).await;
    let view: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(view["disk_cache"]["committed_bytes"], 0);
    assert!(view["disk_cache"]["used_bytes"].as_u64().unwrap() > 0);
    cancel.cancel();
    server.await.unwrap().unwrap();
    std::fs::remove_dir_all(root).unwrap();
}

/// Adds `/content/read.bin`, whose segments are the articles of `corpus`.
async fn seed_read_file(url: &str, corpus: &infinidysk_testkit::Corpus, part_size: usize) {
    use infinidysk_core::{BlobId, FileMeta, NzbFile, Segment, Segments, blob};

    let db = infinidysk_db::Db::connect(url).await.unwrap();
    let parent = db.item(ItemId::CONTENT).await.unwrap().unwrap();
    let mut item = Item::child(&parent, "read.bin", ItemKind::NzbFile).unwrap();
    let blob_id = BlobId::new();
    let meta = FileMeta::Nzb(NzbFile {
        segments: Segments {
            items: corpus
                .articles
                .iter()
                .map(|a| Segment {
                    id: a.message_id.clone(),
                    size: u32::try_from(part_size).unwrap(),
                    fallbacks: Vec::new(),
                })
                .collect(),
            sizes_trusted: true,
            ..Segments::default()
        },
        proof: None,
    });
    item.meta_blob = Some(blob_id);
    item.size = Some(corpus.data.len() as u64);
    db.insert(&[item], &[(blob_id, &blob::encode_meta(&meta).unwrap())])
        .await
        .unwrap();
}

#[tokio::test]
async fn saving_provider_settings_during_a_read_does_not_exceed_its_connection_limit() {
    use infinidysk_testkit::{Corpus, LoopbackServer};

    const PART_SIZE: usize = 16 * 1024;
    let corpus = Corpus::generate(1025, 3, PART_SIZE);
    let provider = LoopbackServer::start_limited(corpus.articles.clone(), 2)
        .await
        .unwrap();
    let (a0, r0) = provider.hold_article(&corpus.articles[0].message_id);
    let (a1, r1) = provider.hold_article(&corpus.articles[1].message_id);

    let (addr, cancel, server, url) = start().await;
    let (code, body) = tokio::time::timeout(
        Duration::from_secs(5),
        send(addr, &admin_request("GET", "/api/v1/settings", "")),
    )
    .await
    .unwrap();
    assert_eq!(code, "HTTP/1.1 200 OK", "{body}");
    let opened: Value = serde_json::from_str(&body).unwrap();
    let provider_id = "0190f6c4-0000-7000-8000-0000000000a1";
    let patch_provider = |revision: &Value, max_connections: u16| {
        let changes = json!({
            "providers": [{
                "id": provider_id,
                "name": "limited",
                "hostname": "127.0.0.1",
                "port": provider.addr().port(),
                "tls": false,
                "max_connections": max_connections,
                "pipeline_depth": 1,
                "priority": 0,
                "enabled": true,
            }]
        });
        admin_request(
            "PATCH",
            "/api/v1/settings",
            &json!({"revision": revision, "changes": changes}).to_string(),
        )
    };
    let (code, body) = tokio::time::timeout(
        Duration::from_secs(5),
        send(addr, &patch_provider(&opened["revision"], 2)),
    )
    .await
    .unwrap();
    assert_eq!(code, "HTTP/1.1 200 OK", "{body}");
    let saved: Value = serde_json::from_str(&body).unwrap();

    seed_read_file(&url, &corpus, PART_SIZE).await;

    let read_req = "GET /content/read.bin HTTP/1.1\r\nHost: x\r\nAuthorization: Basic YWRtaW46cHc=\r\nConnection: close\r\n\r\n";
    let read_task = tokio::spawn(async move { exchange(addr, read_req).await });
    tokio::time::timeout(Duration::from_secs(5), a0)
        .await
        .unwrap()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), a1)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(provider.open_connections(), 2);

    // Lower max_connections from 2 to 1 while both connections are busy; Live::apply
    // retires the old pool and spawns warm(), which must not open a 3rd connection.
    let (code, body) = tokio::time::timeout(
        Duration::from_secs(5),
        send(addr, &patch_provider(&saved["revision"], 1)),
    )
    .await
    .unwrap();
    assert_eq!(code, "HTTP/1.1 200 OK", "{body}");

    // Keep article 0 held so the old snapshot stays pinned if Live::apply used `replace`.
    // Releasing article 1 must immediately QUIT that retired socket (leaving 1 open)
    // without the lowered new pool (cap 1) opening a replacement beside article 0.
    r1.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while provider.quit_commands() < 1 || provider.open_connections() != 1 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("retired socket for article 1 closed with QUIT while article 0 stayed held");
    assert_eq!(provider.peak_connections(), 2);

    r0.send(()).unwrap();
    let (head, bytes) = tokio::time::timeout(Duration::from_secs(5), read_task)
        .await
        .unwrap()
        .unwrap();
    assert!(head.starts_with("http/1.1 200 ok"), "{head}");
    assert_eq!(bytes, corpus.data);
    assert_eq!(provider.peak_connections(), 2);

    let (code, status_body) = tokio::time::timeout(
        Duration::from_secs(5),
        send(addr, &admin_request("GET", "/api/v1/providers/status", "")),
    )
    .await
    .unwrap();
    assert_eq!(code, "HTTP/1.1 200 OK", "{status_body}");
    let providers: Value = serde_json::from_str(&status_body).unwrap();
    let stats = &providers[0];
    assert_eq!(stats["id"], provider_id, "{providers}");
    assert_eq!(stats["state"], "connected", "{providers}");
    assert_eq!(stats["error"], Value::Null, "{providers}");
    assert_eq!(stats["retry_in_ms"], Value::Null, "{providers}");

    cancel.cancel();
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

/// An unrelated save sends every provider back through the masked password, so this covers
/// the whole path from the request to the pools, not only their comparison.
#[tokio::test]
async fn saving_an_unrelated_setting_during_a_read_keeps_the_provider_connections() {
    use infinidysk_testkit::{Corpus, LoopbackServer};

    const PART_SIZE: usize = 16 * 1024;
    let corpus = Corpus::generate(1025, 3, PART_SIZE);
    let provider = LoopbackServer::start_limited(corpus.articles.clone(), 2)
        .await
        .unwrap();
    let (a0, r0) = provider.hold_article(&corpus.articles[0].message_id);
    let (a1, r1) = provider.hold_article(&corpus.articles[1].message_id);

    let (addr, cancel, server, url) = start().await;
    let patch = async |revision: &Value, changes: Value| -> Value {
        let request = admin_request(
            "PATCH",
            "/api/v1/settings",
            &json!({"revision": revision, "changes": changes}).to_string(),
        );
        let (code, body) = tokio::time::timeout(Duration::from_secs(5), send(addr, &request))
            .await
            .unwrap();
        assert_eq!(code, "HTTP/1.1 200 OK", "{body}");
        serde_json::from_str(&body).unwrap()
    };
    let (code, body) = tokio::time::timeout(
        Duration::from_secs(5),
        send(addr, &admin_request("GET", "/api/v1/settings", "")),
    )
    .await
    .unwrap();
    assert_eq!(code, "HTTP/1.1 200 OK", "{body}");
    let opened: Value = serde_json::from_str(&body).unwrap();
    let saved = patch(
        &opened["revision"],
        json!({"providers": [{
            "id": "0190f6c4-0000-7000-8000-0000000000a2",
            "hostname": "127.0.0.1",
            "port": provider.addr().port(),
            "tls": false,
            "username": "user",
            "password": "placeholder-provider",
            "max_connections": 2,
            "pipeline_depth": 1,
        }]}),
    )
    .await;

    seed_read_file(&url, &corpus, PART_SIZE).await;

    let read = tokio::spawn(async move {
        exchange(addr, "GET /content/read.bin HTTP/1.1\r\nHost: x\r\nAuthorization: Basic YWRtaW46cHc=\r\nConnection: close\r\n\r\n").await
    });
    for arrived in [a0, a1] {
        tokio::time::timeout(Duration::from_secs(5), arrived)
            .await
            .unwrap()
            .unwrap();
    }
    assert_eq!(provider.logins(), 2, "both connections carry the read");

    let view = patch(&saved["revision"], json!({"queue": {"concurrency": 3}})).await;
    assert_eq!(view["settings"]["queue"]["concurrency"], 3);

    // Both connections are busy, so the last article is requested after the save. Pools
    // replaced by it would log in again for that article.
    r0.send(()).unwrap();
    r1.send(()).unwrap();
    let (head, bytes) = tokio::time::timeout(Duration::from_secs(5), read)
        .await
        .unwrap()
        .unwrap();
    assert!(head.starts_with("http/1.1 200 ok"), "{head}");
    assert_eq!(bytes, corpus.data);
    assert_eq!(provider.logins(), 2, "the save kept both connections");

    cancel.cancel();
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}
