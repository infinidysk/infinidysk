//! Optional `WebDAV` deletes in categories no Arr uses. Clients can delete only what
//! they name, and never what an Arr imported.
#![allow(clippy::unwrap_used)] // Test helpers outside `#[test]` fns; panics are the assertions.

use std::net::SocketAddr;
use std::path::Path;
use std::time::{Duration, Instant};

use axum::Json;
use axum::extract::{Request, State};
use infinidysk::app::{Boot, serve};
use infinidysk_core::{ItemId, ItemKind, JobId};
use infinidysk_db::{Db, HistoryEntry, Item, JobStatus};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// `admin:pw`.
const DAV_LOGIN: &str = "YWRtaW46cHc=";

/// Sends one raw HTTP/1.1 request; returns the response head and body.
async fn send(addr: SocketAddr, request: &str) -> (String, String) {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).await.unwrap();
    let (head, body) = response.split_once("\r\n\r\n").unwrap();
    (head.to_owned(), body.to_owned())
}

/// The status line and head of a `WebDAV` `DELETE` of `path`.
async fn delete(addr: SocketAddr, path: &str) -> (String, String) {
    let request = format!(
        "DELETE {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\
         Authorization: Basic {DAV_LOGIN}\r\n\r\n"
    );
    let (head, _) = send(addr, &request).await;
    (head.lines().next().unwrap().to_owned(), head)
}

async fn admin(addr: SocketAddr, method: &str, path: &str, body: &str) -> (String, Value) {
    let request = format!(
        "{method} {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\nX-Api-Key: adminkey\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    let (head, body) = send(addr, &request).await;
    let status = head.lines().next().unwrap().to_owned();
    (status, serde_json::from_str(&body).unwrap_or(Value::Null))
}

/// Saves `arr_instances` and turns health checks off, so nothing else touches the files.
async fn save_arrs(addr: SocketAddr, instances: Value) {
    let (_, view) = admin(addr, "GET", "/api/v1/settings", "").await;
    let mut settings = view["settings"].clone();
    settings["arr_instances"] = instances;
    settings["health"]["enabled"] = json!(false);
    let (code, saved) = admin(addr, "PUT", "/api/v1/settings", &settings.to_string()).await;
    assert_eq!(code, "HTTP/1.1 200 OK", "{saved}");
}

/// A Radarr whose SAB client is this installation, downloading into `category`.
async fn fake_radarr(
    State((app, category)): State<(SocketAddr, &'static str)>,
    req: Request,
) -> Json<Value> {
    Json(match req.uri().path() {
        "/api/v3/system/status" => json!({ "appName": "Radarr", "version": "5.0.0" }),
        "/api/v3/downloadclient" => json!([{
            "id": 1, "name": "sab", "enable": true, "implementation": "Sabnzbd",
            "fields": [
                { "name": "host", "value": "127.0.0.1" },
                { "name": "port", "value": app.port() },
                { "name": "useSsl", "value": false },
                { "name": "urlBase", "value": "" },
                { "name": "apiKey", "value": "sabkey" },
                { "name": "movieCategory", "value": category },
            ],
        }]),
        _ if req.method() == axum::http::Method::GET => json!([]),
        _ => json!({}),
    })
}

/// A finished download `/content/<cat>/<folder>` holding `names`, with its history row.
async fn download(db: &Db, cat: &str, folder: &str, names: &[&str]) -> (JobId, Item, Vec<Item>) {
    download_as(db, cat, cat, folder, names).await
}

/// Like [`download`], with `sent_as` as the category its history row names.
async fn download_as(
    db: &Db,
    cat: &str,
    sent_as: &str,
    folder: &str,
    names: &[&str],
) -> (JobId, Item, Vec<Item>) {
    let path = format!("/content/{cat}");
    let category = if let Some(found) = db.item_by_path(&path).await.unwrap() {
        found
    } else {
        let content = db.item_by_path("/content").await.unwrap().unwrap();
        let category = Item::child(&content, cat, ItemKind::Directory).unwrap();
        db.insert(std::slice::from_ref(&category), &[])
            .await
            .unwrap();
        category
    };
    let dir = Item::child(&category, folder, ItemKind::Directory).unwrap();
    let files: Vec<Item> = names
        .iter()
        .map(|name| {
            let mut file = Item::child(&dir, name, ItemKind::NzbFile).unwrap();
            file.size = Some(1_000);
            file
        })
        .collect();
    let job = JobId::new();
    let history = HistoryEntry {
        id: job,
        created_at: infinidysk_db::now_ms(),
        file_name: format!("{folder}.nzb"),
        job_name: folder.to_owned(),
        category: sent_as.to_owned(),
        status: JobStatus::Completed,
        total_bytes: 1,
        download_seconds: 1,
        fail_message: None,
        download_dir: Some(dir.id),
        nzb_blob: None,
        storage: None,
    };
    let items: Vec<Item> = std::iter::once(dir.clone()).chain(files.clone()).collect();
    db.add_history(&history, &items, &[]).await.unwrap();
    (job, dir, files)
}

async fn start(
    root: &Path,
) -> (
    SocketAddr,
    tokio::task::JoinHandle<anyhow::Result<infinidysk::app::Exit>>,
    tokio_util::sync::CancellationToken,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let boot = Boot {
        listen: addr,
        database_url: format!("sqlite:{}", root.join("infinidysk.sqlite").display()),
        database_source: infinidysk::database::Source::Env,
        uid: 0,
        gid: 0,
        trace_minutes: 0,
        metrics_path: root.join("metrics.sqlite"),
        log_dir: root.join("logs"),
        home: root.join("config"),
        config_dir: root.join("config"),
        ffprobe: "ffprobe".to_owned(),
        api_docs: false,
    };
    let vars = [
        ("INFINIDYSK__AUTH__API_KEY", "adminkey".to_owned()),
        ("INFINIDYSK__SAB__API_KEY", "sabkey".to_owned()),
        ("INFINIDYSK__WEBDAV__PASSWORD", "pw".to_owned()),
        (
            "INFINIDYSK__MOUNT__DIR",
            root.join("mnt").display().to_string(),
        ),
    ]
    .map(|(k, v)| (k.to_owned(), v));
    let cancel = tokio_util::sync::CancellationToken::new();
    let server = tokio::spawn({
        let cancel = cancel.clone();
        async move { serve(listener, &boot, vars, cancel).await }
    });
    (addr, server, cancel)
}

#[tokio::test]
async fn deletes_only_downloads_no_arr_uses_and_only_what_is_named() {
    let root = std::env::temp_dir().join(format!("infinidysk-client-delete-{}", ItemId::new()));
    std::fs::create_dir_all(root.join("mnt")).unwrap();
    let db = Db::connect(&format!(
        "sqlite:{}",
        root.join("infinidysk.sqlite").display()
    ))
    .await
    .unwrap();
    let exists = async |item: &Item| db.item(item.id).await.unwrap().is_some();
    let in_history = async |job: JobId| db.history_entry(job).await.unwrap().is_some();

    let (whole_job, whole, _) = download(&db, "backlog", "whole", &["a.mkv"]).await;
    let (several_job, several, files) =
        download(&db, "backlog", "several", &["a.mkv", "b.mkv"]).await;
    let (_, owned_dir, owned) = download(&db, "backlog", "owned", &["a.mkv"]).await;
    let (_, arr_dir, _) = download(&db, "movies", "arr", &["a.mkv"]).await;
    // Sent with the Arr's category but stored under another folder.
    let (_, moved_dir, _) = download_as(&db, "renamed", "movies", "moved", &["a.mkv"]).await;
    // Submitted while `manual_category` was `old_manual`, before it was renamed.
    let (_, wildcard_dir, _) = download(&db, "old_manual", "wildcard", &["a.mkv"]).await;

    let (addr, server, cancel) = start(&root).await;
    let (_, view) = admin(addr, "GET", "/api/v1/settings", "").await;
    assert_eq!(view["settings"]["webdav"]["client_delete"], false);
    assert_eq!(view["advanced_defaults"]["client_delete"], false);
    assert!(
        !view["experiments"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["name"] == "client-delete")
    );
    // Saving the switch does not change the permissions of the running mount.
    let patch =
        json!({"revision": view["revision"], "changes": {"webdav": {"client_delete": true}}});
    let (code, saved) = admin(addr, "PATCH", "/api/v1/settings", &patch.to_string()).await;
    assert_eq!(code, "HTTP/1.1 200 OK", "{saved}");
    assert_eq!(saved["restart_required"], true);
    assert_eq!(
        delete(addr, "/content/backlog/whole").await.0,
        "HTTP/1.1 403 Forbidden"
    );
    cancel.cancel();
    server.await.unwrap().unwrap();

    let (addr, server, cancel) = start(&root).await;
    let (_, view) = admin(addr, "GET", "/api/v1/settings", "").await;
    assert_eq!(view["settings"]["webdav"]["client_delete"], true);
    assert_eq!(view["restart_required"], false);

    // While an Arr has not answered, which categories it uses is unknown.
    let closed = TcpListener::bind("127.0.0.1:0")
        .await
        .unwrap()
        .local_addr()
        .unwrap();
    save_arrs(
        addr,
        json!([{
            "id": ItemId::new().0, "name": "gone", "profile": "radarr",
            "url": format!("http://{closed}"), "api_key": "k",
        }]),
    )
    .await;
    let (code, head) = delete(addr, "/content/backlog/whole").await;
    assert_eq!(code, "HTTP/1.1 503 Service Unavailable", "{head}");
    assert!(head.to_lowercase().contains("retry-after: 60"), "{head}");
    assert!(exists(&whole).await);

    let radarr_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let radarr = radarr_listener.local_addr().unwrap();
    let fake = axum::Router::new()
        .fallback(fake_radarr)
        .with_state((addr, "movies"));
    tokio::spawn(async move { axum::serve(radarr_listener, fake).await });
    let instance = ItemId::new().0;
    save_arrs(
        addr,
        json!([{
            "id": instance, "name": "movies", "profile": "radarr",
            "url": format!("http://{radarr}"), "api_key": "k",
        }]),
    )
    .await;

    // Once the Radarr's check names its category, its downloads stay.
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let (code, head) = delete(addr, "/content/movies/arr").await;
        if code != "HTTP/1.1 503 Service Unavailable" {
            assert_eq!(code, "HTTP/1.1 403 Forbidden", "{head}");
            break;
        }
        assert!(Instant::now() < deadline, "the Radarr was never checked");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(exists(&arr_dir).await);
    let (code, _) = delete(addr, "/content/renamed/moved").await;
    assert_eq!(code, "HTTP/1.1 403 Forbidden");
    assert!(exists(&moved_dir).await);

    // Categories and what an Arr imported stay.
    let (code, _) = delete(addr, "/content/backlog").await;
    assert_eq!(code, "HTTP/1.1 403 Forbidden");
    db.record_owner(instance, owned[0].id, Some(1), "/movies/M/a.mkv", None)
        .await
        .unwrap();
    let (code, _) = delete(addr, "/content/backlog/owned").await;
    assert_eq!(code, "HTTP/1.1 403 Forbidden");
    assert!(exists(&owned_dir).await && exists(&owned[0]).await);

    // A whole download goes with its history row.
    let (code, head) = delete(addr, "/content/backlog/whole").await;
    assert_eq!(code, "HTTP/1.1 204 No Content", "{head}");
    assert!(!exists(&whole).await);
    assert!(!in_history(whole_job).await);
    let (code, _) = delete(addr, "/content/backlog/whole").await;
    assert_eq!(code, "HTTP/1.1 404 Not Found");

    // A client deleting file by file finds the folder for its last call.
    for file in &files {
        let (code, _) = delete(addr, &file.path).await;
        assert_eq!(code, "HTTP/1.1 204 No Content", "{}", file.path);
        assert!(!exists(file).await);
        assert!(exists(&several).await, "the job folder stays");
        assert!(in_history(several_job).await, "with its history row");
    }
    let (code, _) = delete(addr, "/content/backlog/several").await;
    assert_eq!(code, "HTTP/1.1 204 No Content");
    assert!(!exists(&several).await);
    assert!(!in_history(several_job).await);

    // An Arr using `*` (default category) blocks client deletes even after `manual_category`
    // is renamed, because older submissions keep the old folder and history category.
    let wild_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let wild_addr = wild_listener.local_addr().unwrap();
    let wild_fake = axum::Router::new()
        .fallback(fake_radarr)
        .with_state((addr, "*"));
    tokio::spawn(async move { axum::serve(wild_listener, wild_fake).await });
    let (_, view) = admin(addr, "GET", "/api/v1/settings", "").await;
    let mut settings = view["settings"].clone();
    settings["sab"]["manual_category"] = json!("new_manual");
    settings["arr_instances"] = json!([{
        "id": ItemId::new().0, "name": "wild", "profile": "radarr",
        "url": format!("http://{wild_addr}"), "api_key": "k",
    }]);
    let (code, saved) = admin(addr, "PUT", "/api/v1/settings", &settings.to_string()).await;
    assert_eq!(code, "HTTP/1.1 200 OK", "{saved}");
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let (code, head) = delete(addr, "/content/old_manual/wildcard").await;
        if code != "HTTP/1.1 503 Service Unavailable" {
            assert_eq!(code, "HTTP/1.1 403 Forbidden", "{head}");
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the wildcard Radarr was never checked"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(exists(&wildcard_dir).await);

    // With no Arr left to block this delete, turning off the setting must protect it.
    let (_, view) = admin(addr, "GET", "/api/v1/settings", "").await;
    let patch = json!({
        "revision": view["revision"],
        "changes": {"arr_instances": [], "webdav": {"client_delete": false}}
    });
    let (code, saved) = admin(addr, "PATCH", "/api/v1/settings", &patch.to_string()).await;
    assert_eq!(code, "HTTP/1.1 200 OK", "{saved}");
    assert_eq!(saved["restart_required"], true);
    cancel.cancel();
    server.await.unwrap().unwrap();

    let (addr, server, cancel) = start(&root).await;
    let (_, view) = admin(addr, "GET", "/api/v1/settings", "").await;
    assert_eq!(view["settings"]["arr_instances"], json!([]));
    assert_eq!(view["settings"]["webdav"]["client_delete"], false);
    assert_eq!(view["restart_required"], false);
    let (code, _) = delete(addr, "/content/old_manual/wildcard").await;
    assert_eq!(code, "HTTP/1.1 403 Forbidden");
    assert!(exists(&wildcard_dir).await);

    db.close().await;
    cancel.cancel();
    server.await.unwrap().unwrap();
    let _ = std::fs::remove_dir_all(root);
}
