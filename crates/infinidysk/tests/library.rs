//! Library conversion end to end: a library folder switches between symlinks and STRM
//! files, the fake Sonarr rescans, and our owner rows follow its new file ids.
#![allow(clippy::unwrap_used)] // Test helpers outside `#[test]` fns; panics are the assertions.

use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use axum::Json;
use axum::extract::{Request, State};
use infinidysk::app::{Boot, serve};
use infinidysk_core::{ItemId, ItemKind, JobId};
use infinidysk_db::{Conversion, Db, HistoryEntry, Item, JobStatus};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

/// Calls the fake Sonarr received that change something: (path, body).
static CALLS: Mutex<Vec<(String, Value)>> = Mutex::new(Vec::new());

/// A write path the fake Sonarr rejects with a server error.
static REJECT: Mutex<Option<&str>> = Mutex::new(None);

/// Paths of the calls the fake Sonarr rejected.
static REJECTED: Mutex<Vec<String>> = Mutex::new(Vec::new());

async fn admin(addr: SocketAddr, method: &str, path: &str, body: &str) -> (String, Value) {
    let request = format!(
        "{method} {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\nX-Api-Key: adminkey\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    // A stalled response must fail the test instead of hanging it.
    let response = tokio::time::timeout(Duration::from_secs(30), async {
        let mut stream = TcpStream::connect(addr).await.unwrap();
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).await.unwrap();
        response
    })
    .await
    .unwrap();
    let (head, body) = response.split_once("\r\n\r\n").unwrap();
    let status = head.lines().next().unwrap().to_owned();
    (status, serde_json::from_str(body).unwrap_or(Value::Null))
}

/// Polls the library state until `done` holds.
async fn until(addr: SocketAddr, what: &str, done: impl Fn(&Value) -> bool) -> Value {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let (_, view) = admin(addr, "GET", "/api/v1/library", "").await;
        if done(&view) {
            return view;
        }
        assert!(Instant::now() < deadline, "{what}: {view}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Polls until `done` holds, then reads the library again. The view reads the keys
/// and pending remaps before the job state, so the polled view can predate them.
async fn settled(addr: SocketAddr, what: &str, done: impl Fn(&Value) -> bool) -> Value {
    until(addr, what, done).await;
    admin(addr, "GET", "/api/v1/library", "").await.1
}

/// Starts **Check library** and fails unless the server accepted the request, so a
/// later `settled` cannot read the state of an earlier pass.
async fn check(addr: SocketAddr) {
    let (code, body) = admin(addr, "POST", "/api/v1/library/check", "").await;
    assert_eq!(code, "HTTP/1.1 200 OK", "{body}");
}

/// The STRM the converter writes for `item` now: signed with the current key.
async fn signed(addr: SocketAddr, item: &Item) -> String {
    let (_, key) = admin(addr, "GET", "/api/v1/settings/keys/imports.strm_key", "").await;
    let ids = item.id.ids_path();
    let key = infinidysk_webdav::strm_key(key["value"].as_str().unwrap(), &ids);
    format!("http://media.example/view/{ids}?downloadKey={key}&extension=mkv")
}

/// Removes a test's workspace when it ends, also when an assertion panics.
struct Workspace(PathBuf);

impl Drop for Workspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

async fn convert(addr: SocketAddr, preview: Value) -> Value {
    convert_leaving(addr, preview, 0).await
}

/// Converts and waits until `pending` owners still wait for their remap.
async fn convert_leaving(addr: SocketAddr, preview: Value, pending: u64) -> Value {
    let (code, _) = admin(
        addr,
        "POST",
        "/api/v1/library/preview",
        &preview.to_string(),
    )
    .await;
    assert_eq!(code, "HTTP/1.1 200 OK");
    let view = until(addr, "preview", |v| v["preview_state"] == "ready").await;
    let (code, _) = admin(addr, "POST", "/api/v1/library/confirm", "").await;
    assert_eq!(code, "HTTP/1.1 200 OK");
    let done = settled(addr, "conversion", |v| v["state"] == "idle").await;
    assert_eq!(done["pending_remaps"], pending, "{done}");
    assert_eq!(done["form_current"], true, "{done}");
    view["preview"].clone()
}

/// A Sonarr whose one episode file is whichever of `e.mkv` or `e.strm` is in the
/// library folder (`/tv` on its side), with id 9 or 19.
async fn fake_sonarr(
    State((lib, mut ready)): State<(PathBuf, watch::Receiver<bool>)>,
    req: Request,
) -> axum::response::Response {
    use axum::response::IntoResponse as _;

    let path = req.uri().path().to_owned();
    let method = req.method().clone();
    if *REJECT.lock().unwrap() == Some(path.as_str()) {
        REJECTED.lock().unwrap().push(path);
        return axum::http::StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    let body: Value = serde_json::from_slice(
        &axum::body::to_bytes(req.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap_or(Value::Null);
    let season = lib.join("Show/Season 1");
    let file = if fs::symlink_metadata(season.join("e.mkv")).is_ok() {
        json!({ "id": 9, "path": "/tv/Show/Season 1/e.mkv", "seriesId": 5,
                "quality": { "quality": { "name": "WEBDL-1080p" } }, "releaseGroup": "GRP" })
    } else {
        json!({ "id": 19, "path": "/tv/Show/Season 1/e.strm", "seriesId": 5,
                "quality": { "quality": { "name": "SDTV" } } })
    };
    let file_id = file["id"].clone();
    Json(match (method.as_str(), path.as_str()) {
        ("GET", "/api/v3/system/status") => {
            ready
                .wait_for(|ok| *ok)
                .await
                .expect("the test releases Sonarr's identity response");
            json!({ "appName": "Sonarr", "version": "4.0.0" })
        }
        ("GET", "/api/v3/series") => json!([{ "id": 5 }]),
        ("GET", "/api/v3/episodefile") if file_id == 19 && lib.join(".skip-strm").exists() => {
            json!([])
        }
        ("GET", "/api/v3/episodefile") => json!([file]),
        ("GET", "/api/v3/episode") => {
            json!([{ "id": 101, "episodeFileId": file_id, "monitored": true }])
        }
        ("GET", "/api/v3/rootfolder") => json!([{ "path": "/tv" }]),
        ("GET", "/api/v3/command/77") => json!({ "id": 77, "status": "completed" }),
        ("POST", "/api/v3/command") if body["name"] == "RescanSeries" => {
            CALLS.lock().unwrap().push((path, body));
            json!({ "id": 77 })
        }
        ("PUT", "/api/v3/episodefile/bulk" | "/api/v3/episode/monitor") => {
            CALLS.lock().unwrap().push((path, body));
            json!({})
        }
        ("GET", _) => json!([]),
        _ => json!({}),
    })
    .into_response()
}

fn link(path: &Path, target: &str) {
    std::os::unix::fs::symlink(target, path).unwrap();
}

type Server = tokio::task::JoinHandle<anyhow::Result<infinidysk::app::Exit>>;

/// Waits for a cancelled server to stop, but not forever.
async fn join(server: Server) {
    tokio::time::timeout(Duration::from_secs(30), server)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

/// Serves the app on `root/infinidysk.sqlite`, its mount at `mount`, admin key `adminkey`.
/// The built-in FUSE mount stays off: the test owns `mount` as a plain folder, and
/// cleanup never walks a live mount that only the test's runtime thread can serve.
async fn boot(root: &Path, mount: &Path) -> (SocketAddr, CancellationToken, Server) {
    boot_with(root, mount, false).await
}

/// `boot`, with the built-in FUSE mount served at `mount` when `fuse` is set.
async fn boot_with(
    root: &Path,
    mount: &Path,
    fuse: bool,
) -> (SocketAddr, CancellationToken, Server) {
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
        (
            "INFINIDYSK__AUTH__API_KEY".to_owned(),
            "adminkey".to_owned(),
        ),
        (
            "INFINIDYSK__MOUNT__DIR".to_owned(),
            mount.display().to_string(),
        ),
        ("INFINIDYSK__MOUNT__FUSE".to_owned(), fuse.to_string()),
    ];
    let cancel = CancellationToken::new();
    let server = tokio::spawn({
        let cancel = cancel.clone();
        async move { serve(listener, &boot, vars, cancel).await }
    });
    (addr, cancel, server)
}

#[tokio::test]
async fn a_strm_folder_that_fails_its_check_keeps_the_preview() {
    let root = std::env::temp_dir().join(format!("infinidysk-library-{}", ItemId::new()));
    let _workspace = Workspace(root.clone());
    let mount = root.join("mnt");
    fs::create_dir_all(mount.join(".ids")).unwrap();
    fs::write(root.join("file"), "").unwrap();
    let (addr, cancel, server) = boot(&root, &mount).await;

    let (_, view) = admin(addr, "GET", "/api/v1/settings", "").await;
    let mut settings = view["settings"].clone();
    settings["imports"]["strm_dir"] = json!(root.join("file/strm"));
    settings["network"]["public_url"] = json!("http://media.example");
    let (code, _) = admin(addr, "PUT", "/api/v1/settings", &settings.to_string()).await;
    assert_eq!(code, "HTTP/1.1 200 OK");
    let body = json!({ "strategy": "strm" }).to_string();
    let (code, error) = admin(addr, "POST", "/api/v1/library/preview", &body).await;
    assert_eq!(code, "HTTP/1.1 200 OK", "{error}");
    until(addr, "preview", |v| v["preview_state"] == "ready").await;

    let (code, error) = admin(addr, "POST", "/api/v1/library/confirm", "").await;
    assert_eq!(code, "HTTP/1.1 400 Bad Request", "{error}");
    let (_, view) = admin(addr, "GET", "/api/v1/library", "").await;
    assert_eq!(
        view["preview_state"], "ready",
        "fixing the folder needs no new preview"
    );

    cancel.cancel();
    join(server).await;
}

#[cfg(target_os = "linux")]
const FREEZE_CHILD: &str = "INFINIDYSK_TEST_FREEZE_ROOT";

/// One runtime thread serves FUSE, HTTP and the library task. A blocking lookup on
/// our mount would also stop Tokio's timers, so watch the app from another process.
#[cfg(target_os = "linux")]
#[test]
#[ignore = "needs FUSE: Linux, root and /dev/fuse"]
fn a_library_check_does_not_freeze_the_mount_it_checks() {
    use std::io::{BufRead, BufReader};
    use std::process::{Command, Stdio};

    if let Some(root) = std::env::var_os(FREEZE_CHILD) {
        return freeze_child(Path::new(&root));
    }
    let root = std::env::temp_dir().join(format!("infinidysk-freeze-{}", ItemId::new()));
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "a_library_check_does_not_freeze_the_mount_it_checks",
            "--ignored",
            "--nocapture",
        ])
        .env(FREEZE_CHILD, &root)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let stdout = child.stdout.take().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            let _ = tx.send(line);
        }
    });
    let deadline = Instant::now() + Duration::from_secs(60);
    let (mut mounted, mut checked) = (false, false);
    while !checked {
        let Ok(line) = rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) else {
            break;
        };
        mounted |= line == "MOUNTED";
        checked = line == "CHECKED";
    }
    let _ = child.kill();
    let _ = child.wait();
    let _ = Command::new("fusermount3")
        .arg("-uz")
        .arg(root.join("mnt"))
        .status();
    let _ = fs::remove_dir_all(&root);
    assert!(mounted, "the mount never came up");
    assert!(checked, "the app froze checking its own mount");
}

#[cfg(target_os = "linux")]
fn freeze_child(root: &Path) {
    use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let mount = root.join("mnt");
        fs::create_dir_all(&mount).unwrap();
        let (addr, cancel, server) = boot_with(root, &mount, true).await;
        // Read the mount table: a look at the mount itself would cache its entries.
        let target = mount.display().to_string();
        tokio::task::spawn_blocking(move || {
            let deadline = Instant::now() + Duration::from_secs(30);
            while !fs::read_to_string("/proc/self/mountinfo")
                .unwrap()
                .lines()
                .any(|l| l.split(' ').nth(4) == Some(target.as_str()))
            {
                assert!(Instant::now() < deadline, "no mount at {target}");
                std::thread::sleep(Duration::from_millis(50));
            }
        })
        .await
        .unwrap();
        println!("MOUNTED");
        // Keep both lookups cold. The direct path is skipped. The alias needs a
        // FUSE lookup and then statfs on its parent, which reports zero free bytes.
        let alias = root.join("alias");
        tokio::fs::symlink(&mount, &alias).await.unwrap();
        for (dir, expected) in [
            (mount.join("missing-direct"), Value::Null),
            (alias.join("missing-alias"), json!(0)),
        ] {
            let dir = utf8_percent_encode(dir.to_str().unwrap(), NON_ALPHANUMERIC);
            let path = format!("/api/v1/performance?dir={dir}");
            let (code, body) = admin(addr, "GET", &path, "").await;
            assert_eq!(code, "HTTP/1.1 200 OK");
            assert_eq!(body.get("free_bytes"), Some(&expected));
        }
        check(addr).await;
        tokio::time::sleep(Duration::from_secs(1)).await;
        let (code, _) = admin(addr, "GET", "/api/v1/library", "").await;
        assert_eq!(code, "HTTP/1.1 200 OK");
        println!("CHECKED");
        cancel.cancel();
        join(server).await;
    });
}

#[tokio::test]
#[allow(clippy::many_single_char_names)] // Items are named after their files.
async fn converts_a_library_both_ways_and_rewrites_on_key_rotation() {
    let root = std::env::temp_dir().join(format!("infinidysk-library-{}", ItemId::new()));
    let _workspace = Workspace(root.clone());
    let (lib, strm, mount) = (root.join("lib"), root.join("strm"), root.join("mnt"));
    let season = lib.join("Show/Season 1");
    fs::create_dir_all(&season).unwrap();
    fs::create_dir_all(mount.join(".ids")).unwrap();
    fs::create_dir_all(&strm).unwrap();

    let sonarr_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let sonarr = sonarr_listener.local_addr().unwrap();
    let (ready, status) = watch::channel(false);
    let fake = axum::Router::new()
        .fallback(fake_sonarr)
        .with_state((lib.clone(), status));
    tokio::spawn(async move { axum::serve(sonarr_listener, fake).await });

    let db_path = root.join("infinidysk.sqlite");
    let (addr, cancel, server) = boot(&root, &mount).await;

    let (_, view) = admin(addr, "GET", "/api/v1/settings", "").await;
    let mut settings = view["settings"].clone();
    let sonarr_id = ItemId::new().0;
    let chaptarr_id = ItemId::new().0;
    settings["arr_instances"] = json!([{
        "id": sonarr_id, "name": "series", "profile": "sonarr",
        "url": format!("http://{sonarr}"), "api_key": "k",
    }, {
        "id": chaptarr_id, "name": "books", "profile": "chaptarr",
        "url": "http://127.0.0.1:9", "api_key": "k",
    }]);
    settings["imports"]["library_dirs"] = json!([{ "path": lib, "arr_path": "/tv" }]);
    settings["imports"]["strm_dir"] = json!(strm);
    settings["network"]["public_url"] = json!("http://media.example");
    // The items have no metadata to check.
    settings["health"]["enabled"] = json!(false);
    let (code, _) = admin(addr, "PUT", "/api/v1/settings", &settings.to_string()).await;
    assert_eq!(code, "HTTP/1.1 200 OK");

    // Hold back Sonarr's identity until the conversion waits. Discovery must
    // resume the same run without another user request or the one-minute tick.
    check(addr).await;
    let waiting = until(addr, "identity check", |v| v["state"] == "waiting").await;
    assert_eq!(
        waiting["reason"],
        "waiting for series to confirm its identity"
    );
    ready.send_replace(true);
    until(addr, "identity confirmed", |v| v["state"] == "idle").await;

    // Items: an episode Sonarr owns, a video nobody owns, one whose STRM name is taken,
    // one a crash left half converted, and an audiobook Chaptarr owns.
    let db = Db::connect(&format!("sqlite:{}", db_path.display()))
        .await
        .unwrap();
    let tv = db.item_by_path("/content/tv").await.unwrap().unwrap();
    let dir = Item::child(&tv, "job", ItemKind::Directory).unwrap();
    let [e, f, g, h, k, b] = ["e.mkv", "f.mkv", "g.mkv", "h.mkv", "k.mkv", "b.mp4"]
        .map(|name| Item::child(&dir, name, ItemKind::NzbFile).unwrap());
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
    let items = [
        dir,
        e.clone(),
        f.clone(),
        g.clone(),
        h.clone(),
        k.clone(),
        b.clone(),
    ];
    db.add_history(&history, &items, &[]).await.unwrap();
    let pointer = |item: &Item| format!("{}/{}", mount.display(), item.id.ids_path());
    // `boot` keeps FUSE off, so provide the mounted files the converter checks before
    // unlinking.
    for item in [&e, &f, &g, &h] {
        let path = mount.join(item.id.ids_path());
        tokio::fs::create_dir_all(path.parent().unwrap())
            .await
            .unwrap();
        tokio::fs::write(path, b"").await.unwrap();
    }
    for item in [&e, &f, &g, &h] {
        link(&season.join(&item.name), &pointer(item));
    }
    // Written by hand, relative to the mount.
    link(
        &season.join(&b.name),
        &format!("../../../mnt/{}", b.id.ids_path()),
    );
    fs::write(lib.join("x.mkv"), "a real file").unwrap();
    fs::write(season.join("g.strm"), "not ours").unwrap();

    db.record_owner(
        sonarr_id,
        e.id,
        Some(9),
        "/tv/Show/Season 1/e.mkv",
        Some(job),
    )
    .await
    .unwrap();
    db.record_owner(
        chaptarr_id,
        b.id,
        Some(4),
        "/tv/Show/Season 1/b.mp4",
        Some(job),
    )
    .await
    .unwrap();
    // What the converter writes: signed with the current key, which `/view` accepts.
    let (_, key) = admin(addr, "GET", "/api/v1/settings/keys/imports.strm_key", "").await;
    let key = key["value"].as_str().unwrap().to_owned();
    let written = |item: &Item| {
        let ids = item.id.ids_path();
        let signed = infinidysk_webdav::strm_key(&key, &ids);
        format!("http://media.example/view/{ids}?downloadKey={signed}&extension=mkv")
    };
    // A crash after writing h's STRM and before moving on.
    let h_strm = season.join("h.strm");
    fs::write(&h_strm, written(&h)).unwrap();
    db.put_conversion(&Conversion {
        source: season.join("h.mkv").display().to_string(),
        target: h_strm.display().to_string(),
        item: h.id,
        state: 2,
        from_link: true,
        to_link: false,
        original: pointer(&h),
        written: written(&h),
        owners: "[]".to_owned(),
        reason: None,
    })
    .await
    .unwrap();
    // A crash after removing k's source, in a folder no longer configured.
    let gone = root.join("gone");
    fs::create_dir_all(&gone).unwrap();
    let k_strm = gone.join("k.strm");
    fs::write(&k_strm, written(&k)).unwrap();
    db.record_owner(sonarr_id, k.id, None, "/gone/k.strm", Some(job))
        .await
        .unwrap();
    let owned = json!([{
        "instance": sonarr_id, "from": "/gone/k.mkv", "to": "/gone/k.strm",
        "file_id": null, "media": null, "details": null, "monitor": [], "settled": false,
    }]);
    db.put_conversion(&Conversion {
        source: gone.join("k.mkv").display().to_string(),
        target: k_strm.display().to_string(),
        item: k.id,
        state: 3,
        from_link: true,
        to_link: false,
        original: pointer(&k),
        written: written(&k),
        owners: owned.to_string(),
        reason: None,
    })
    .await
    .unwrap();

    // Symlinks to STRM files.
    let preview = convert(
        addr,
        json!({ "strategy": "strm", "public_url": "http://media.example/" }),
    )
    .await;
    assert_eq!(preview["public_url"], "http://media.example");
    assert_eq!(preview["folders"][0]["ok"], true, "{preview}");
    assert_eq!(preview["folders"][0]["arr_roots"], json!(["series: /tv"]));
    assert_eq!(preview["arrs"], json!([{ "name": "series", "files": 1 }]));
    assert_eq!(preview["warnings"][0], "Plex cannot play STRM files.");
    let strm_of = |name: &str| fs::read_to_string(season.join(name)).unwrap();
    assert!(
        strm_of("e.strm").starts_with(&format!(
            "http://media.example/view/{}?downloadKey=",
            e.id.ids_path()
        )),
        "{}",
        strm_of("e.strm")
    );
    assert!(strm_of("f.strm").ends_with("&extension=mkv"));
    assert!(fs::symlink_metadata(season.join("e.mkv")).is_err());
    assert_eq!(
        strm_of("g.strm"),
        "not ours",
        "a foreign file is never replaced"
    );
    assert!(fs::symlink_metadata(season.join("g.mkv")).is_ok());
    assert_eq!(
        fs::read_link(season.join("b.mp4"))
            .unwrap()
            .display()
            .to_string(),
        pointer(&b),
        "Chaptarr's file stays a symlink, pointed at the mount"
    );
    assert!(fs::symlink_metadata(season.join("b.strm")).is_err());
    assert_eq!(strm_of("h.strm"), written(&h));
    assert!(
        fs::symlink_metadata(season.join("h.mkv")).is_err(),
        "the interrupted conversion finished"
    );
    assert_eq!(
        fs::read_to_string(lib.join("x.mkv")).unwrap(),
        "a real file"
    );
    let owners = db.item_owners(e.id).await.unwrap();
    assert_eq!(owners[0].1.path, "/tv/Show/Season 1/e.strm");
    assert_eq!(owners[0].1.file_id, Some(19));
    let calls = std::mem::take(&mut *CALLS.lock().unwrap());
    assert_eq!(
        calls,
        [
            (
                "/api/v3/command".to_owned(),
                json!({ "name": "RescanSeries", "seriesId": 5 })
            ),
            (
                "/api/v3/episodefile/bulk".to_owned(),
                json!([{ "id": 19, "quality": { "quality": { "name": "WEBDL-1080p" } },
                         "releaseGroup": "GRP" }])
            ),
            (
                "/api/v3/episode/monitor".to_owned(),
                json!({ "episodeIds": [101], "monitored": true })
            ),
        ]
    );
    let (_, view) = admin(addr, "GET", "/api/v1/library", "").await;
    let problems = view["progress"]["problems"].to_string();
    assert!(problems.contains("g.strm already exists"), "{problems}");
    assert!(
        problems.contains("outside the library folders"),
        "{problems}"
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    let (_, later) = admin(addr, "GET", "/api/v1/library", "").await;
    assert_eq!(
        later["progress"]["problems_total"], view["progress"]["problems_total"],
        "a kept row is not retried at once"
    );
    assert_eq!(
        later["progress"]["problems"]
            .to_string()
            .matches("outside the library folders")
            .count(),
        1,
        "and is listed once"
    );
    assert_eq!(fs::read_to_string(&k_strm).unwrap(), written(&k));
    assert_eq!(
        db.item_owners(k.id).await.unwrap()[0].1.path,
        "/gone/k.strm",
        "an unreachable conversion keeps its owner"
    );
    assert!(
        db.conversions()
            .await
            .unwrap()
            .iter()
            .any(|c| c.item == k.id && c.state == 3),
        "and its journal entry"
    );

    // A new key rewrites every STRM in place; the old one keeps working meanwhile.
    let before = strm_of("e.strm");
    convert(addr, json!({ "new_key": true })).await;
    assert_ne!(strm_of("e.strm"), before);
    assert_eq!(strm_of("e.strm").len(), before.len());
    let (_, view) = admin(addr, "GET", "/api/v1/library", "").await;
    assert_eq!(view["previous_keys"].as_array().unwrap().len(), 1);
    assert!(view["previous_keys"][0]["retires_ms"].is_i64());
    let (_, view) = admin(addr, "POST", "/api/v1/library/keys/revoke", "").await;
    assert_eq!(view["previous_keys"], json!([]));

    // And back to symlinks. An Arr that rejects the quality details or the
    // monitoring keeps the owner pending until Check library retries both.
    *REJECT.lock().unwrap() = Some("/api/v3/episodefile/bulk");
    REJECTED.lock().unwrap().clear();
    convert_leaving(addr, json!({ "strategy": "symlinks" }), 1).await;
    assert!(
        REJECTED
            .lock()
            .unwrap()
            .contains(&"/api/v3/episodefile/bulk".to_owned()),
        "Sonarr rejected the quality details"
    );
    let target = fs::read_link(season.join("e.mkv")).unwrap();
    assert_eq!(target.display().to_string(), pointer(&e));
    assert!(fs::symlink_metadata(season.join("e.strm")).is_err());
    assert_eq!(db.item_owners(e.id).await.unwrap()[0].1.file_id, Some(19));
    // A replacement at the same path before its webhook must not get the
    // saved details, monitoring or ownership on the retry.
    *REJECT.lock().unwrap() = None;
    CALLS.lock().unwrap().clear();
    fs::remove_file(season.join("e.mkv")).unwrap();
    link(&season.join("e.mkv"), &pointer(&f));
    check(addr).await;
    let view = settled(addr, "replaced", |v| {
        v["state"] == "idle" && !CALLS.lock().unwrap().is_empty()
    })
    .await;
    assert_eq!(view["pending_remaps"], 1);
    assert_eq!(CALLS.lock().unwrap().len(), 1, "only the rescan");
    assert_eq!(db.item_owners(e.id).await.unwrap()[0].1.file_id, Some(19));
    fs::remove_file(season.join("e.mkv")).unwrap();
    link(&season.join("e.mkv"), &pointer(&e));
    // Sonarr can still see the file through a symlinked folder. Our confined
    // read fails, so the row must remain eligible for an automatic retry.
    let parked = root.join("parked");
    fs::rename(&season, &parked).unwrap();
    std::os::unix::fs::symlink(&parked, &season).unwrap();
    check(addr).await;
    until(addr, "waiting for folder", |v| v["state"] == "waiting").await;
    let rows = db.conversions().await.unwrap();
    assert!(rows.iter().any(|c| c.item == e.id && c.reason.is_none()));
    fs::remove_file(&season).unwrap();
    fs::rename(&parked, &season).unwrap();
    *REJECT.lock().unwrap() = Some("/api/v3/episode/monitor");
    CALLS.lock().unwrap().clear();
    REJECTED.lock().unwrap().clear();
    check(addr).await;
    let view = settled(addr, "monitor rejected", |v| {
        v["state"] == "idle"
            && CALLS
                .lock()
                .unwrap()
                .iter()
                .any(|(path, _)| path == "/api/v3/episodefile/bulk")
            && REJECTED
                .lock()
                .unwrap()
                .iter()
                .any(|path| path == "/api/v3/episode/monitor")
    })
    .await;
    assert_eq!(view["pending_remaps"], 1);
    assert_eq!(db.item_owners(e.id).await.unwrap()[0].1.file_id, Some(19));
    *REJECT.lock().unwrap() = None;
    CALLS.lock().unwrap().clear();
    check(addr).await;
    until(addr, "retried", |v| {
        v["state"] == "idle" && v["pending_remaps"] == 0
    })
    .await;
    assert!(
        CALLS.lock().unwrap().contains(&(
            "/api/v3/episode/monitor".to_owned(),
            json!({ "episodeIds": [101], "monitored": true })
        )),
        "the final pass sent the monitoring Sonarr accepted"
    );
    // The fake Sonarr keeps no update, so the details saved when this move
    // started are those of its STRM file: SDTV and no release group.
    let bulk = (
        "/api/v3/episodefile/bulk".to_owned(),
        json!([{ "id": 9, "quality": { "quality": { "name": "SDTV" } } }]),
    );
    assert!(
        CALLS.lock().unwrap().contains(&bulk),
        "and the saved quality details again: {:?}",
        CALLS.lock().unwrap()
    );
    let owners = db.item_owners(e.id).await.unwrap();
    assert_eq!(owners[0].1.path, "/tv/Show/Season 1/e.mkv");
    assert_eq!(owners[0].1.file_id, Some(9));

    let save = async |settings: &Value| {
        let (code, _) = admin(addr, "PUT", "/api/v1/settings", &settings.to_string()).await;
        assert_eq!(code, "HTTP/1.1 200 OK");
    };
    // Reverse while Sonarr still has default quality, then with no inventory
    // entry at all. Both moves must use the original journaled details.
    for missing in [false, true] {
        if missing {
            fs::write(lib.join(".skip-strm"), "").unwrap();
        } else {
            *REJECT.lock().unwrap() = Some("/api/v3/episodefile/bulk");
        }
        CALLS.lock().unwrap().clear();
        REJECTED.lock().unwrap().clear();
        convert_leaving(addr, json!({ "strategy": "strm" }), 1).await;
        let bulk = "/api/v3/episodefile/bulk".to_owned();
        if missing {
            let monitor = "/api/v3/episode/monitor";
            assert!(
                !CALLS
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|(path, _)| *path == bulk || path == monitor),
                "no quality or monitoring writes for a file Sonarr does not list: {:?}",
                CALLS.lock().unwrap()
            );
        } else {
            assert!(
                REJECTED.lock().unwrap().contains(&bulk),
                "Sonarr rejected the quality details"
            );
        }
        if !missing {
            // Removing the folder is a settings conflict. Check library must finish.
            let (_, current) = admin(addr, "GET", "/api/v1/settings", "").await;
            let mut detached = current["settings"].clone();
            detached["imports"]["library_dirs"] = json!([]);
            save(&detached).await;
            REJECTED.lock().unwrap().clear();
            *REJECT.lock().unwrap() = Some("/api/v3/command");
            check(addr).await;
            let view = settled(addr, "unmapped folder", |v| v["state"] != "running").await;
            assert_eq!(view["state"], "idle");
            assert_eq!(view["progress"]["rescans_total"], 0);
            assert_eq!(view["pending_remaps"], 1);
            assert!(
                view["progress"]["problems"]
                    .to_string()
                    .contains("no longer maps")
            );
            // A detached STRM cannot be rewritten. Its key must stay accepted.
            let before = strm_of("e.strm");
            convert_leaving(addr, json!({ "new_key": true }), 1).await;
            assert!(
                REJECTED.lock().unwrap().is_empty(),
                "no rescan while detached"
            );
            *REJECT.lock().unwrap() = None;
            let (_, view) = admin(addr, "GET", "/api/v1/library", "").await;
            assert_eq!(view["previous_keys"].as_array().unwrap().len(), 1);
            assert!(view["previous_keys"][0]["retires_ms"].is_null());
            assert_eq!(strm_of("e.strm"), before);

            // The local walk can rewrite the STRM even with a stale Sonarr path.
            let mut moved = current["settings"].clone();
            moved["imports"]["library_dirs"][0]["arr_path"] = json!("/other");
            save(&moved).await;
            check(addr).await;
            let view = settled(addr, "local rewrite", |v| v["state"] == "idle").await;
            assert_eq!(view["pending_remaps"], 1);
            assert_eq!(strm_of("e.strm"), signed(addr, &e).await);
            assert!(view["previous_keys"][0]["retires_ms"].is_i64());
            save(&current["settings"]).await;

            // Restoring the old signature behind a symlink during the grace
            // period must cancel the deadline already saved for that key.
            let path = season.join("e.strm");
            fs::write(&parked, &before).unwrap();
            fs::remove_file(&path).unwrap();
            std::os::unix::fs::symlink(&parked, &path).unwrap();
            check(addr).await;
            let view = settled(addr, "restored STRM", |v| v["state"] == "idle").await;
            assert_eq!(view["pending_remaps"], 1);
            assert!(view["previous_keys"][0]["retires_ms"].is_null());
            fs::remove_file(&path).unwrap();
            fs::rename(&parked, path).unwrap();
        }
        CALLS.lock().unwrap().clear();
        convert(addr, json!({ "strategy": "symlinks" })).await;
        let restored = std::mem::take(&mut *CALLS.lock().unwrap());
        assert_eq!(
            restored[1],
            (
                "/api/v3/episodefile/bulk".to_owned(),
                json!([{ "id": 9, "quality": { "quality": { "name": "WEBDL-1080p" } },
                         "releaseGroup": "GRP" }])
            ),
            "missing: {missing}"
        );
        assert_eq!(restored[2], calls[2]);
    }

    // With the file still absent from inventory, disable Sonarr and detach the
    // folder. Settling the owner must not lose the STRM before the next rotation.
    convert_leaving(addr, json!({ "strategy": "strm" }), 1).await;
    let before = strm_of("e.strm");
    let (_, current) = admin(addr, "GET", "/api/v1/settings", "").await;
    let mut detached = current["settings"].clone();
    detached["imports"]["library_dirs"] = json!([]);
    detached["arr_instances"][0]["enabled"] = json!(false);
    save(&detached).await;
    check(addr).await;
    let view = settled(addr, "disabled Sonarr", |v| v["state"] == "idle").await;
    assert_eq!(view["pending_remaps"], 0);
    assert!(
        db.conversions()
            .await
            .unwrap()
            .iter()
            .any(|c| c.item == e.id)
    );
    convert(addr, json!({ "new_key": true })).await;
    let (_, view) = admin(addr, "GET", "/api/v1/library", "").await;
    assert_eq!(strm_of("e.strm"), before);
    assert_eq!(view["previous_keys"].as_array().unwrap().len(), 2);
    assert!(view["previous_keys"][1]["retires_ms"].is_null());

    // A symlink at the folder or file can lead to the same playable STRM.
    // A walk cannot follow either one to verify that it was rewritten.
    save(&current["settings"]).await;
    for path in [&season, &season.join("e.strm")] {
        fs::rename(path, &parked).unwrap();
        std::os::unix::fs::symlink(&parked, path).unwrap();
        check(addr).await;
        let view = settled(addr, "skipped STRM", |v| v["state"] == "idle").await;
        assert_eq!(strm_of("e.strm"), before);
        // A pointer the walk cannot read keeps every key it may still use.
        let keys = view["previous_keys"].as_array().unwrap();
        assert_eq!(keys.len(), 2, "{view}");
        assert!(keys.iter().all(|k| k["retires_ms"].is_null()), "{view}");
        assert!(
            db.conversions()
                .await
                .unwrap()
                .iter()
                .any(|c| c.item == e.id)
        );
        fs::remove_file(path).unwrap();
        fs::rename(&parked, path).unwrap();
    }
    check(addr).await;
    let view = settled(addr, "folder restored", |v| v["state"] == "idle").await;
    assert_eq!(strm_of("e.strm"), signed(addr, &e).await);
    assert!(view["previous_keys"][1]["retires_ms"].is_i64());
    assert!(
        !db.conversions()
            .await
            .unwrap()
            .iter()
            .any(|c| c.item == e.id)
    );

    db.close().await;
    cancel.cancel();
    join(server).await;
}

/// Both a saved run and a cancelled one replay interrupted moves on startup.
/// Only the saved run should also walk the rest of the library.
#[tokio::test]
async fn restart_keeps_a_replacement_until_check_can_retry_the_move() {
    for cancelled in [false, true] {
        let root = std::env::temp_dir().join(format!("infinidysk-replay-{}", ItemId::new()));
        let _workspace = Workspace(root.clone());
        let (lib, mount) = (root.join("lib"), root.join("mnt"));
        fs::create_dir_all(&lib).unwrap();
        fs::create_dir_all(mount.join(".ids")).unwrap();
        let (addr, shutdown, server) = boot(&root, &mount).await;
        let (_, view) = admin(addr, "GET", "/api/v1/settings", "").await;
        let mut settings = view["settings"].clone();
        settings["imports"]["library_dirs"] = json!([{ "path": lib, "arr_path": "/tv" }]);
        settings["imports"]["strm_dir"] = json!(root.join("strm"));
        settings["network"]["public_url"] = json!("http://media.example");
        settings["health"]["enabled"] = json!(false);
        let (code, _) = admin(addr, "PUT", "/api/v1/settings", &settings.to_string()).await;
        assert_eq!(code, "HTTP/1.1 200 OK");
        let db = Db::connect(&format!(
            "sqlite:{}",
            root.join("infinidysk.sqlite").display()
        ))
        .await
        .unwrap();
        let parent = db.item(ItemId::CONTENT).await.unwrap().unwrap();
        let items = [
            "a.mkv",
            "b.mkv",
            "c.mkv",
            "z.mkv",
            "d.mkv",
            "replacement.mkv",
            "other.mkv",
        ]
        .map(|name| Item::child(&parent, name, ItemKind::NzbFile).unwrap());
        db.insert(&items, &[]).await.unwrap();
        let [
            published,
            written,
            removed,
            original,
            lost,
            replacement,
            other,
        ] = &items;
        let pointer = |item: &Item| format!("{}/{}", mount.display(), item.id.ids_path());
        for item in &items[..5] {
            link(&lib.join(&item.name), &pointer(item));
        }
        convert(addr, json!({ "strategy": "strm" })).await;

        // Keep the saved walk waiting until cancellation or shutdown.
        let parked = root.join("parked");
        fs::rename(&lib, &parked).unwrap();
        check(addr).await;
        until(addr, "missing folder", |v| v["state"] == "waiting").await;
        if cancelled {
            let (_, view) = admin(addr, "POST", "/api/v1/library/cancel", "").await;
            assert_eq!(view["state"], "cancelled");
        }
        shutdown.cancel();
        join(server).await;
        fs::rename(parked, &lib).unwrap();

        let instance = ItemId::new().0;
        // Arr reported an import at the source after WRITTEN. In one run
        // this owner is new, in the other it has a different file ID.
        db.record_owner(instance, written.id, Some(12), "/tv/b.mkv", None)
            .await
            .unwrap();
        // After unlink, a late import at the old name must not move the
        // other Arr's owner back to a source that is gone.
        let late = ItemId::new().0;
        db.record_owner(instance, removed.id, Some(14), "/tv/c.strm", None)
            .await
            .unwrap();
        db.record_owner(late, removed.id, Some(16), "/tv/c.mkv", None)
            .await
            .unwrap();
        db.record_owner(instance, original.id, Some(7), "/tv/z.mkv", None)
            .await
            .unwrap();
        db.move_owner(
            instance,
            original.id,
            Some(7),
            "/tv/z.mkv",
            "/tv/z.strm",
            false,
        )
        .await
        .unwrap();
        let owner = |instance, stem: &str, file_id| {
            json!({
                "instance": instance, "from": format!("/tv/{stem}.mkv"), "to": format!("/tv/{stem}.strm"),
                "file_id": file_id, "media": null, "details": null, "monitor": [], "settled": false,
            })
        };
        // Interrupt at publication, WRITTEN, just after unlink, and after
        // the owner move with a different item now at the source path.
        for (item, state) in [(published, 1), (written, 2), (removed, 3), (original, 3)] {
            let source = lib.join(&item.name);
            let target = source.with_extension("strm");
            let mut saved = fs::read_to_string(&target).unwrap();
            if item == published && !cancelled {
                // The address changed before publication. Replan from the link.
                fs::remove_file(&target).unwrap();
                saved = saved.replace("media.example", "old.example");
            }
            if item != removed {
                link(
                    &source,
                    &pointer(if item == original { replacement } else { item }),
                );
            }
            db.put_conversion(&Conversion {
                source: source.display().to_string(),
                target: target.display().to_string(),
                item: item.id,
                state,
                from_link: true,
                to_link: false,
                original: pointer(item),
                written: saved,
                owners: if item == original {
                    json!([owner(instance, "z", 7)]).to_string()
                } else if item == written && !cancelled {
                    json!([owner(instance, "b", 11)]).to_string()
                } else if item == removed {
                    json!([owner(instance, "c", 14), owner(late, "c", 15)]).to_string()
                } else {
                    "[]".into()
                },
                reason: None,
            })
            .await
            .unwrap();
        }
        // The source was unlinked, then the target went missing. The row and its
        // owner wait for the target instead of rolling back to a missing source.
        let lost_target = lib.join("d.strm");
        db.record_owner(instance, lost.id, Some(18), "/tv/d.strm", None)
            .await
            .unwrap();
        db.put_conversion(&Conversion {
            source: lib.join(&lost.name).display().to_string(),
            target: lost_target.display().to_string(),
            item: lost.id,
            state: 3,
            from_link: true,
            to_link: false,
            original: pointer(lost),
            written: fs::read_to_string(&lost_target).unwrap(),
            owners: json!([owner(instance, "d", 18)]).to_string(),
            reason: None,
        })
        .await
        .unwrap();
        let lost_bytes = fs::read(&lost_target).unwrap();
        fs::rename(&lost_target, root.join("lost.strm")).unwrap();
        let old = fs::read(lib.join("z.strm")).unwrap();
        link(&lib.join(&other.name), &pointer(other));
        let (addr, shutdown, server) = boot(&root, &mount).await;
        let expected = if cancelled { "cancelled" } else { "idle" };
        let view = until(addr, "recovered", |v| {
            v["state"] == expected
                && v["progress"]["problems_total"] == 3
                && v["pending_remaps"] == 0
        })
        .await;
        assert_eq!(view["progress"]["rescans_total"], 0);
        let mut owners: Vec<_> = db
            .item_owners(removed.id)
            .await
            .unwrap()
            .into_iter()
            .map(|(id, file)| (id, file.path, file.file_id))
            .collect();
        owners.sort();
        let mut expected = vec![
            (instance, "/tv/c.strm".to_owned(), Some(14)),
            (late, "/tv/c.mkv".to_owned(), Some(16)),
        ];
        expected.sort();
        assert_eq!(owners, expected, "the late import keeps its own file");
        let owners_of = async |item: &Item| {
            db.item_owners(item.id)
                .await
                .unwrap()
                .into_iter()
                .map(|(id, file)| (id, file.path, file.file_id))
                .collect::<Vec<_>>()
        };
        let gone = |name: &str| {
            fs::symlink_metadata(lib.join(name)).unwrap_err().kind() == std::io::ErrorKind::NotFound
        };
        assert_eq!(
            owners_of(original).await,
            [(instance, "/tv/z.strm".to_owned(), Some(7))]
        );
        assert_eq!(
            fs::read_link(lib.join("z.mkv")).unwrap(),
            PathBuf::from(pointer(replacement))
        );
        assert_eq!(fs::read(lib.join("z.strm")).unwrap(), old);
        assert_eq!(lib.join("other.strm").exists(), !cancelled);
        // The live import keeps its own file ID, not the journaled one.
        assert_eq!(
            owners_of(written).await,
            [(instance, "/tv/b.mkv".to_owned(), Some(12))]
        );
        for item in [published, removed] {
            assert!(gone(&item.name), "{} is removed", item.name);
            assert_eq!(
                fs::read_to_string(lib.join(&item.name).with_extension("strm")).unwrap(),
                signed(addr, item).await
            );
        }
        assert_eq!(
            fs::read_link(lib.join("b.mkv")).unwrap(),
            PathBuf::from(pointer(written))
        );
        assert!(lib.join("b.strm").exists());
        let held = db.conversions().await.unwrap();
        assert_eq!(held.len(), 2);
        assert!(held.iter().any(|c| c.item == lost.id));
        assert!(held.iter().any(|c| c.item == original.id));
        let lost_owner = |owners: Vec<(_, infinidysk_db::ArrOwner)>| {
            owners
                .into_iter()
                .map(|(id, file)| (id, file.path, file.file_id))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            lost_owner(db.item_owners(lost.id).await.unwrap()),
            [(instance, "/tv/d.strm".to_owned(), Some(18))]
        );

        fs::rename(root.join("lost.strm"), &lost_target).unwrap();
        fs::rename(lib.join("z.mkv"), lib.join(&replacement.name)).unwrap();
        check(addr).await;
        let view = until(addr, "retried", |v| v["state"] == "idle").await;
        assert_eq!(view["progress"]["problems_total"], 0);
        assert_eq!(
            owners_of(written).await,
            [(instance, "/tv/b.strm".to_owned(), Some(12))]
        );
        for item in [written, replacement, other] {
            assert!(gone(&item.name), "{} is removed", item.name);
            assert_eq!(
                fs::read_to_string(lib.join(&item.name).with_extension("strm")).unwrap(),
                signed(addr, item).await
            );
        }
        assert_eq!(fs::read(lib.join("z.strm")).unwrap(), old);
        assert_eq!(
            owners_of(original).await,
            [(instance, "/tv/z.strm".to_owned(), Some(7))]
        );
        assert_eq!(fs::read(&lost_target).unwrap(), lost_bytes);
        assert_eq!(db.conversions().await.unwrap().len(), 0);
        assert_eq!(
            lost_owner(db.item_owners(lost.id).await.unwrap()),
            [(instance, "/tv/d.strm".to_owned(), Some(18))]
        );
        shutdown.cancel();
        join(server).await;
        db.close().await;
    }
}
