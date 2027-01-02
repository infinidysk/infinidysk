//! End-to-end Phase 4 tests: live altmount sweep, "stop accepting now" API endpoints,
//! stale `/api/arrs/webhook` Arr warning appearing and clearing, and Arr adoption with no
//! deletions.
#![allow(clippy::unwrap_used)] // Test helpers outside `#[test]` fns; panics are the assertions.

use std::fmt::Write as _;
use std::fs;
use std::net::SocketAddr;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use axum::Json;
use axum::extract::{Request, State};
use infinidysk::app::{Boot, serve};
use infinidysk::config::{ArrInstance, ArrProfile, LibraryDir, Secret, Settings};
use infinidysk::upgrade::{
    ALTMOUNT_PATHS_KEY, ALTMOUNT_STRM_KEY, ALTMOUNT_STRM_VERSION, AltmountPaths, AltmountStrm,
};
use infinidysk_core::{ItemId, ItemKind};
use infinidysk_db::{Db, HealthStatus, Item};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("infinidysk-{prefix}-{}", ItemId::new()));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn sha256_hex(s: &str) -> String {
    let digest = Sha256::digest(s.as_bytes());
    let mut hex = String::with_capacity(64);
    for b in digest {
        let _ = write!(hex, "{b:02x}");
    }
    hex
}

async fn http_req(addr: SocketAddr, method: &str, path: &str, body: &str) -> (String, Value) {
    let request = format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nX-Api-Key: adminkey\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    let mut stream = TcpStream::connect(addr).await.unwrap();
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).await.unwrap();
    let (head, body) = response.split_once("\r\n\r\n").unwrap();
    let status = head.lines().next().unwrap().to_owned();
    (status, serde_json::from_str(body).unwrap_or(Value::Null))
}

async fn until(addr: SocketAddr, path: &str, what: &str, done: impl Fn(&Value) -> bool) -> Value {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let (_, view) = http_req(addr, "GET", path, "").await;
        if done(&view) {
            return view;
        }
        assert!(Instant::now() < deadline, "{what}: {view}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[derive(Clone)]
struct FakeSonarr {
    stale_webhook_enabled: Arc<AtomicBool>,
    deleted: Arc<AtomicBool>,
}

async fn fake_sonarr(State(state): State<FakeSonarr>, req: Request) -> Json<Value> {
    let path = req.uri().path().to_owned();
    let method = req.method().clone();
    if method == axum::http::Method::DELETE {
        state.deleted.store(true, Ordering::Relaxed);
    }
    let stale_on = state.stale_webhook_enabled.load(Ordering::Relaxed);
    Json(match (method.as_str(), path.as_str()) {
        ("GET", "/api/v3/system/status") => json!({ "appName": "Sonarr", "version": "4.0.0" }),
        ("GET", "/api/v3/downloadclient") => json!([{
            "id": 1,
            "name": "infinidysk",
            "implementation": "Sabnzbd",
            "enable": true,
            "fields": [
                { "name": "host", "value": "127.0.0.1" },
                { "name": "port", "value": 3000 },
                { "name": "useSsl", "value": false },
                { "name": "urlBase", "value": "/sabnzbd" },
                { "name": "apiKey", "value": "sab-test-key" },
                { "name": "tvCategory", "value": "tv" },
            ],
        }]),
        ("GET", "/api/v3/notification") => {
            if stale_on {
                json!([{
                    "id": 10,
                    "name": "AltMount",
                    "implementation": "Webhook",
                    "onDownload": true,
                    "onUpgrade": true,
                    "fields": [
                        { "name": "url", "value": "http://altmount:8080/api/arrs/webhook" },
                        { "name": "method", "value": 1 },
                    ],
                }])
            } else {
                json!([])
            }
        }
        ("POST", "/api/v3/notification") => json!({ "id": 11 }),
        ("GET", "/api/v3/series") => json!([{ "id": 5 }]),
        ("GET", "/api/v3/episodefile") => json!([{
            "id": 91,
            "seriesId": 5,
            "path": "/tv/1001/1001.mkv",
        }]),
        ("GET", "/api/v3/history") => json!({ "records": [], "totalRecords": 0 }),
        ("GET", "/api/v3/rootfolder") => json!([{ "path": "/tv" }]),
        ("GET", _) => json!([]),
        _ => json!({}),
    })
}

#[tokio::test]
async fn sweep_stop_endpoints_stale_webhook_warning_and_arr_adoption_work_end_to_end() {
    let tmp = TempDir::new("altmount-e2e");
    let mount = tmp.path().join("mnt");
    let old_mount = tmp.path().join("altmount-mnt");
    let lib = tmp.path().join("library");
    let strm_dir = tmp.path().join("strm");
    fs::create_dir_all(mount.join(".ids")).unwrap();
    fs::create_dir_all(&old_mount).unwrap();
    fs::create_dir_all(lib.join("1001")).unwrap();
    fs::create_dir_all(&strm_dir).unwrap();

    // Start fake Sonarr with an enabled /api/arrs/webhook notification.
    let sonarr_state = FakeSonarr {
        stale_webhook_enabled: Arc::new(AtomicBool::new(true)),
        deleted: Arc::new(AtomicBool::new(false)),
    };
    let sonarr_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let sonarr_addr = sonarr_listener.local_addr().unwrap();
    let sonarr_app = axum::Router::new()
        .fallback(fake_sonarr)
        .with_state(sonarr_state.clone());
    let sonarr_task = tokio::spawn(async move {
        axum::serve(sonarr_listener, sonarr_app).await.unwrap();
    });

    // Seed the infinidysk DB as if Phase 2 altmount import just completed.
    let db_path = tmp.path().join("infinidysk.sqlite");
    let db_url = format!("sqlite:{}", db_path.display());
    let db = Db::connect(&db_url).await.unwrap();
    let content = db.item(ItemId::CONTENT).await.unwrap().unwrap();
    let link_item = Item::child(&content, "1001.mkv", ItemKind::NzbFile).unwrap();
    let strm_item = Item::child(&content, "1002.mkv", ItemKind::NzbFile).unwrap();
    db.import_items_with_legacy_paths(
        &[
            (link_item.clone(), HealthStatus::default()),
            (strm_item.clone(), HealthStatus::default()),
        ],
        &[],
        &[
            ("complete/tv/1001/1001.mkv".to_owned(), link_item.id),
            ("complete/tv/1002/1002.mkv".to_owned(), strm_item.id),
        ],
    )
    .await
    .unwrap();

    let api_key = "altmount-e2e-secret";
    let download_key = sha256_hex(api_key);
    let verifier = infinidysk_webdav::altmount_download_key_verifier(&download_key);

    let mut store = infinidysk::config::ConfigStore::load(db.clone(), std::iter::empty())
        .await
        .unwrap();
    let mut settings = Settings::default();
    settings.mount.dir = mount.display().to_string();
    settings.sab.api_key = Secret("sab-test-key".to_owned());
    settings.network.public_url = "http://127.0.0.1:3000".to_owned();
    settings.imports.strm_key = Secret("native-e2e-strm-key".to_owned());
    settings.imports.strm_dir = strm_dir.display().to_string();
    settings.imports.library_dirs = vec![LibraryDir {
        path: lib.display().to_string(),
        arr_path: "/tv".to_owned(),
    }];
    settings.arr_instances = vec![ArrInstance {
        id: Uuid::now_v7(),
        name: "Sonarr".to_owned(),
        profile: ArrProfile::Sonarr,
        url: format!("http://{sonarr_addr}"),
        api_key: Secret("sonarr-key".to_owned()),
        enabled: true,
    }];
    store.save(settings).await.unwrap();

    let paths_json = serde_json::to_string(&AltmountPaths {
        mount_dir: old_mount.display().to_string(),
        uses: 0,
        last_used_ms: None,
        ..AltmountPaths::default()
    })
    .unwrap();
    let strm_json = serde_json::to_string(&AltmountStrm {
        decypharr_export: None,
        version: ALTMOUNT_STRM_VERSION,
        origin: "http://altmount:8080".to_owned(),
        key_hashes: vec![verifier],
        uses: 0,
        last_used_ms: None,
    })
    .unwrap();
    db.write_config(
        &[
            (ALTMOUNT_PATHS_KEY, &paths_json),
            (ALTMOUNT_STRM_KEY, &strm_json),
        ],
        &[],
    )
    .await
    .unwrap();
    db.close().await;

    // Create altmount symlink and altmount STRM in the library before boot.
    let link_path = lib.join("1001/1001.mkv");
    symlink(
        format!("{}/complete/tv/1001/1001.mkv", old_mount.display()),
        &link_path,
    )
    .unwrap();
    let strm_path = lib.join("1001/1002.strm");
    fs::write(
        &strm_path,
        format!(
            "http://altmount:8080/api/files/stream?path=/complete/tv/1002/1002.mkv&download_key={download_key}"
        ),
    )
    .unwrap();

    // Boot infinidysk.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let boot = Boot {
        listen: addr,
        database_url: db_url.clone(),
        database_source: infinidysk::database::Source::Env,
        uid: 0,
        gid: 0,
        trace_minutes: 0,
        metrics_path: tmp.path().join("metrics.sqlite"),
        log_dir: tmp.path().join("logs"),
        home: tmp.path().join("config"),
        config_dir: tmp.path().join("config"),
        ffprobe: "ffprobe".to_owned(),
        api_docs: false,
    };
    let vars = [
        (
            "INFINIDYSK__AUTH__API_KEY".to_owned(),
            "adminkey".to_owned(),
        ),
        (
            "INFINIDYSK__MOUNT__DIR".to_owned(),
            mount.display().to_string(),
        ),
    ];
    let cancel = CancellationToken::new();
    let server = tokio::spawn({
        let cancel = cancel.clone();
        async move { serve(listener, &boot, vars, cancel).await }
    });

    // 1. Live sweep rewrites both pointers in place and reports rewritten counts via API.
    let lib_view = until(addr, "/api/v1/library", "altmount sweep", |v| {
        v["altmount_paths"]["rewritten"] == 1 && v["altmount_strm"]["rewritten"] == 1
    })
    .await;
    assert_eq!(lib_view["altmount_paths"]["rewritten"], 1);
    assert_eq!(lib_view["altmount_strm"]["rewritten"], 1);
    assert_eq!(
        fs::read_link(&link_path).unwrap().to_string_lossy(),
        format!("{}/{}", mount.display(), link_item.id.ids_path())
    );
    assert!(
        fs::read_to_string(&strm_path)
            .unwrap()
            .contains(&strm_item.id.ids_path())
    );

    // 2. Arr discovery detects the stale /api/arrs/webhook notification and surfaces warning.
    let arr_status = until(addr, "/api/v1/arr/status", "stale webhook warning", |v| {
        v["instances"].as_array().is_some_and(|list| {
            list.first()
                .and_then(|i| i["warnings"].as_array())
                .is_some_and(|w| {
                    w.iter()
                        .any(|s| s.as_str().is_some_and(|t| t.contains("/api/arrs/webhook")))
                })
        })
    })
    .await;
    assert_eq!(arr_status["instances"][0]["name"], "Sonarr");

    // Disable/delete the stale webhook on fake Sonarr and rediscover -> warning clears!
    sonarr_state
        .stale_webhook_enabled
        .store(false, Ordering::Relaxed);
    let (code, _) = http_req(addr, "POST", "/api/v1/arr/discover", "").await;
    assert_eq!(code, "HTTP/1.1 202 Accepted");
    until(addr, "/api/v1/arr/status", "stale webhook cleared", |v| {
        v["instances"].as_array().is_some_and(|list| {
            list.first()
                .and_then(|i| i["warnings"].as_array())
                .is_some_and(Vec::is_empty)
        })
    })
    .await;
    assert!(
        !sonarr_state.deleted.load(Ordering::Relaxed),
        "no Arr deletes may occur"
    );

    // 3. Before stopping altmount_strm, /api/files/stream returns 401 on bad key (route active).
    let (code, _) = http_req(
        addr,
        "HEAD",
        "/api/files/stream?path=/complete/tv/1002/1002.mkv&download_key=wrong",
        "",
    )
    .await;
    assert_eq!(code, "HTTP/1.1 401 Unauthorized");

    // Stop altmount_paths first: altmount_paths disappears, altmount_strm remains active.
    let (code, view) = http_req(addr, "POST", "/api/v1/library/altmount/paths/stop", "").await;
    assert_eq!(code, "HTTP/1.1 200 OK");
    assert!(view["altmount_paths"].is_null());
    assert!(view["altmount_strm"].is_object());

    // Stop altmount_strm next: route immediately returns 404 and legacy_paths is cleared!
    let (code, view) = http_req(addr, "POST", "/api/v1/library/altmount/strm/stop", "").await;
    assert_eq!(code, "HTTP/1.1 200 OK");
    assert!(view["altmount_strm"].is_null());

    let (code, _) = http_req(
        addr,
        "HEAD",
        &format!("/api/files/stream?path=/complete/tv/1002/1002.mkv&download_key={download_key}"),
        "",
    )
    .await;
    assert_eq!(code, "HTTP/1.1 404 Not Found");

    cancel.cancel();
    server.await.unwrap().unwrap();
    sonarr_task.abort();

    // Verify legacy_paths was cleared once both flags were stopped.
    let db = Db::connect(&db_url).await.unwrap();
    assert!(!db.has_legacy_paths().await.unwrap());
    db.close().await;
}
