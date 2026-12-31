//! Maintenance jobs end to end. Remove unlinked files: a dry run lists only files
//! outside the download history that no library symlink points to, and a file goes only
//! once two real runs 20 hours apart saw it unlinked. Remove dead links:
//! only our links to deleted items go, and the fake Sonarr that lists one drops it and
//! searches.
#![allow(clippy::unwrap_used)] // Test helpers outside `#[test]` fns; panics are the assertions.

use std::fs;
use std::net::SocketAddr;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use axum::Json;
use axum::extract::Request;
use infinidysk::app::{Boot, serve};
use infinidysk_core::{BlobId, ItemId, ItemKind, JobId};
use infinidysk_db::{Db, HistoryEntry, Item, JobStatus, QueueEntry};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

const JOB: &str = "/api/v1/maintenance/remove-unlinked";
const DEAD: &str = "/api/v1/maintenance/remove-dead-links";
const UNREAD: &str = "/api/v1/maintenance/remove-unread-downloads";
const HOUR_MS: i64 = 60 * 60 * 1000;

/// Calls the fake Sonarr received that change something: (method and path, body).
static CALLS: Mutex<Vec<(String, Value)>> = Mutex::new(Vec::new());

async fn admin(addr: SocketAddr, method: &str, path: &str, body: &str) -> (String, Value) {
    let request = format!(
        "{method} {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\nX-Api-Key: adminkey\r\n\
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

/// Starts a run and returns its report once it ends.
async fn run(addr: SocketAddr, path: &str, body: Value) -> Value {
    let job = path.split('/').nth(4).unwrap();
    let (code, started) = admin(addr, "POST", path, &body.to_string()).await;
    assert_eq!(code, "HTTP/1.1 200 OK", "{started}");
    ended(addr, job).await
}

/// The report of `job`'s run once it ends.
async fn ended(addr: SocketAddr, job: &str) -> Value {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let (_, view) = admin(addr, "GET", "/api/v1/maintenance", "").await;
        let report = &view["jobs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|j| j["job"] == job)
            .unwrap()["report"];
        if view["running"].is_null() && !report.is_null() {
            return report.clone();
        }
        assert!(Instant::now() < deadline, "job did not end: {view}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// A one-minute maintenance window half a day away, so a scheduled job never holds the slot.
fn closed_window() -> [(String, String); 2] {
    let start = jiff::ZonedDateTime::now()
        .time()
        .wrapping_add(jiff::Span::new().hours(12));
    let end = start.wrapping_add(jiff::Span::new().minutes(1));
    [
        (
            "INFINIDYSK__MAINTENANCE__WINDOW__START".to_owned(),
            start.strftime("%H:%M").to_string(),
        ),
        (
            "INFINIDYSK__MAINTENANCE__WINDOW__END".to_owned(),
            end.strftime("%H:%M").to_string(),
        ),
    ]
}

/// Serves an install whose database is `root/infinidysk.sqlite` and mount `root/mnt`.
async fn start(
    root: &Path,
    extra: &[(&str, &str)],
) -> (
    SocketAddr,
    JoinHandle<anyhow::Result<infinidysk::app::Exit>>,
    CancellationToken,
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
    let mut vars = vec![
        (
            "INFINIDYSK__AUTH__API_KEY".to_owned(),
            "adminkey".to_owned(),
        ),
        (
            "INFINIDYSK__MOUNT__DIR".to_owned(),
            root.join("mnt").display().to_string(),
        ),
    ];
    vars.extend(closed_window());
    vars.extend(
        extra
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned())),
    );
    let cancel = CancellationToken::new();
    let server = tokio::spawn({
        let cancel = cancel.clone();
        async move { serve(listener, &boot, vars, cancel).await }
    });
    (addr, server, cancel)
}

#[tokio::test]
async fn recovery_cannot_spend_quota_without_an_active_bucket() {
    let root = std::env::temp_dir().join(format!("infinidysk-recovery-{}", ItemId::new()));
    fs::create_dir_all(&root).unwrap();
    let (addr, server, cancel) = start(&root, &[("INFINIDYSK__MOUNT__FUSE", "false")]).await;
    let (code, view) = admin(addr, "GET", "/api/v1/maintenance", "").await;
    assert_eq!(code, "HTTP/1.1 200 OK");
    let job = view["jobs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|job| job["job"] == "fetch-recovery-data");
    assert_eq!(job.is_some(), infinidysk_core::experiment("par2-bucket"));
    if let Some(job) = job {
        assert_eq!(job["scheduled"], false);
        assert!(job["unavailable_reason"].is_string());
    }
    let (code, _) = admin(
        addr,
        "POST",
        "/api/v1/maintenance/fetch-recovery-data/run",
        "{}",
    )
    .await;
    assert_eq!(code, "HTTP/1.1 400 Bad Request");
    cancel.cancel();
    server.await.unwrap().unwrap();
    let _ = fs::remove_dir_all(root);
}

/// A finished download with `names` in its folder under `/content/tv`.
async fn download(db: &Db, folder: &str, names: &[&str]) -> (JobId, Vec<Item>) {
    download_in(db, "tv", folder, names, 1).await
}

/// A finished download with `names` in its folder under category folder `/content/<cat>`,
/// made if missing, finished at `at`.
async fn download_in(
    db: &Db,
    cat: &str,
    folder: &str,
    names: &[&str],
    at: i64,
) -> (JobId, Vec<Item>) {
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
    let mut dir = Item::child(&category, folder, ItemKind::Directory).unwrap();
    // Older than any run, so the cleanup may consider them.
    dir.created_at = at;
    let mut items = vec![dir.clone()];
    for name in names {
        let mut file = Item::child(&dir, name, ItemKind::NzbFile).unwrap();
        file.created_at = at;
        file.size = Some(1_000);
        items.push(file);
    }
    let job = JobId::new();
    let history = HistoryEntry {
        id: job,
        created_at: at,
        file_name: format!("{folder}.nzb"),
        job_name: folder.to_owned(),
        category: cat.to_owned(),
        status: JobStatus::Completed,
        total_bytes: 1,
        download_seconds: 1,
        fail_message: None,
        download_dir: Some(dir.id),
        nzb_blob: None,
        storage: None,
    };
    db.add_history(&history, &items, &[]).await.unwrap();
    (job, items.split_off(1))
}

async fn wait_for_discovery(addr: SocketAddr) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let (_, status) = admin(addr, "GET", "/api/v1/arr/status", "").await;
        if status["instances"][0]["checked_at_ms"].is_i64() {
            break;
        }
        assert!(Instant::now() < deadline, "discovery did not finish");
    }
}

#[tokio::test]
async fn unlinked_cleanup_keeps_claims_below_dangling_links_but_not_at_them() {
    use std::os::unix::fs::symlink;

    let root = tempfile::tempdir().unwrap();
    let lib = root.path().join("lib");
    let mount = root.path().join("mnt");
    fs::create_dir_all(lib.join("empty")).unwrap();
    fs::create_dir_all(mount.join(".ids")).unwrap();
    symlink(root.path().join("offline"), lib.join("dir")).unwrap();
    symlink(root.path().join("missing"), lib.join("file.mkv")).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/sonarr", listener.local_addr().unwrap());
    let fake = axum::Router::new().fallback(|req: Request| async move {
        Json(match req.uri().path() {
            "/sonarr/api/v3/system/status" => json!({"appName":"Sonarr","version":"4.0",
                "instanceName":"HolyArrs","packageAuthor":"HolyArrs"}),
            "/sonarr/api/v3/rootfolder" => json!([{"path":"/tv","accessible":true}]),
            _ => json!([]),
        })
    });
    tokio::spawn(async move { axum::serve(listener, fake).await.unwrap() });
    let (addr, server, cancel) = start(root.path(), &[]).await;
    let (_, view) = admin(addr, "GET", "/api/v1/settings", "").await;
    let mut settings = view["settings"].clone();
    let instance = ItemId::new().0;
    settings["imports"]["library_dirs"] = json!([{ "path": lib, "arr_path": "/tv" }]);
    settings["health"]["enabled"] = json!(false);
    settings["arr_instances"] = json!([{
        "id": instance, "name": "shows", "profile": "holyarrs",
        "url": url, "api_key": "placeholder-shows"
    }]);
    let (code, _) = admin(addr, "PUT", "/api/v1/settings", &settings.to_string()).await;
    assert_eq!(code, "HTTP/1.1 200 OK");
    let db = Db::connect(&format!(
        "sqlite:{}",
        root.path().join("infinidysk.sqlite").display()
    ))
    .await
    .unwrap();
    let (job, files) = download(
        &db,
        "old",
        &[
            "a.mkv", "b.mkv", "c.mkv", "d.mkv", "e.mkv", "f.mkv", "g.mkv", "h.mkv", "i.mkv",
        ],
    )
    .await;
    db.delete_history(&[job]).await.unwrap();
    for item in &files[..5] {
        symlink(mount.join(item.id.ids_path()), lib.join(&item.name)).unwrap();
    }
    // The first two claims are hidden by the same link. One instance was removed.
    for (item, owner, path) in [
        (&files[5], instance, "/tv/dir/sub/f.mkv"),
        (&files[6], ItemId::new().0, "/tv/dir/g.mkv"),
        (&files[7], instance, "/tv/file.mkv"),
        (&files[8], instance, "/tv/empty/i.mkv"),
    ] {
        db.record_owner(owner, item.id, None, path, None)
            .await
            .unwrap();
    }
    let due: Vec<_> = files[5..].iter().map(|f| f.id).collect();
    db.note_unlinked(&due, &due, infinidysk_db::now_ms() - 21 * HOUR_MS, 0)
        .await
        .unwrap();
    wait_for_discovery(addr).await;
    let report = run(addr, &format!("{JOB}/run"), json!({})).await;
    assert_eq!(report["outcome"], "finished", "{report}");
    for item in &files[5..7] {
        assert!(
            db.item(item.id).await.unwrap().is_some(),
            "hidden claim: {report}"
        );
    }
    for item in &files[7..] {
        assert!(
            db.item(item.id).await.unwrap().is_none(),
            "visible parent: {report}"
        );
    }
    assert_eq!(db.unlinked_records().await.unwrap(), []);
    cancel.cancel();
    server.await.unwrap().unwrap();
}

#[tokio::test]
async fn removes_only_files_no_library_link_points_to() {
    let root = std::env::temp_dir().join(format!("infinidysk-maintenance-{}", ItemId::new()));
    let (lib, mount) = (root.join("lib"), root.join("mnt"));
    fs::create_dir_all(&lib).unwrap();
    fs::create_dir_all(mount.join(".ids")).unwrap();

    let db_path = root.join("infinidysk.sqlite");
    let (addr, server, cancel) = start(&root, &[]).await;

    let (code, refused) = admin(addr, "POST", &format!("{JOB}/run"), "{}").await;
    assert_eq!(
        code, "HTTP/1.1 400 Bad Request",
        "no library folders: {refused}"
    );

    let (_, view) = admin(addr, "GET", "/api/v1/settings", "").await;
    let mut settings = view["settings"].clone();
    settings["imports"]["library_dirs"] = json!([{ "path": lib, "arr_path": "/tv" }]);
    settings["health"]["enabled"] = json!(false);
    let (code, _) = admin(addr, "PUT", "/api/v1/settings", &settings.to_string()).await;
    assert_eq!(code, "HTTP/1.1 200 OK");

    // `kept` stays in the history; `old` and `gone` were cleared from it. Six of old's
    // files are in the library, one is not, and nothing links to gone's file.
    let db = Db::connect(&format!("sqlite:{}", db_path.display()))
        .await
        .unwrap();
    let (_, kept) = download(&db, "kept", &["k.mkv"]).await;
    let names = [
        "a.mkv", "b.mkv", "c.mkv", "d.mkv", "e.mkv", "f.mkv", "u.mkv",
    ];
    let (old_job, old) = download(&db, "old", &names).await;
    let (gone_job, gone) = download(&db, "gone", &["g.mkv"]).await;
    db.delete_history(&[old_job, gone_job]).await.unwrap();
    let pointer = |item: &Item| format!("{}/{}", mount.display(), item.id.ids_path());
    for (index, item) in old[..6].iter().enumerate() {
        let target = if index == 0 {
            format!("{}.mkv", pointer(item))
        } else {
            pointer(item)
        };
        std::os::unix::fs::symlink(target, lib.join(&item.name)).unwrap();
    }
    let exists = async |item: &Item| db.item_by_path(&item.path).await.unwrap().is_some();
    // Stands in for the 20 hours a file waits: forgets every sighting, then records `items`
    // as first and last seen unlinked 21 hours ago.
    let age = async |items: &[&Item]| {
        let ids: Vec<ItemId> = items.iter().map(|i| i.id).collect();
        db.note_unlinked(&[], &[], 0, 0).await.unwrap();
        let earlier = infinidysk_db::now_ms() - 21 * HOUR_MS;
        db.note_unlinked(&ids, &ids, earlier, 0).await.unwrap();
    };
    let listed = async || -> Vec<(String, Value)> {
        let (_, page) = admin(addr, "GET", &format!("{JOB}/report"), "").await;
        page["files"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| {
                (
                    f["path"].as_str().unwrap().to_owned(),
                    f["removable_ms"].clone(),
                )
            })
            .collect()
    };

    let report = run(addr, &format!("{JOB}/run"), json!({ "dry_run": true })).await;
    assert_eq!(report["outcome"], "finished", "{report}");
    assert_eq!(report["checked"], 8);
    assert_eq!(report["unlinked"], 2);
    assert_eq!(report["deferred"], 2, "no real run saw them unlinked yet");
    assert_eq!(report["removed"], 0);
    assert_eq!(
        listed().await,
        [
            (gone[0].path.clone(), Value::Null),
            (old[6].path.clone(), Value::Null)
        ]
    );
    assert!(
        exists(&old[6]).await && exists(&gone[0]).await,
        "a dry run deletes nothing"
    );
    assert_eq!(
        db.unlinked_records().await.unwrap(),
        [],
        "a dry run records nothing"
    );

    // Confirming the report starts the wait for the listed files; it removes nothing yet.
    let confirm = json!({ "at_ms": report["at_ms"] });
    let report = run(addr, &format!("{JOB}/report/confirm"), confirm).await;
    assert_eq!(report["trigger"], "review", "{report}");
    assert_eq!(
        (report["removed"].as_u64(), report["deferred"].as_u64()),
        (Some(0), Some(2))
    );
    // The wait starts when the run's library walk ended, not when the run started.
    let earliest = report["at_ms"].as_i64().unwrap() + 20 * HOUR_MS;
    let latest = report["finished_ms"].as_i64().unwrap() + 20 * HOUR_MS;
    assert!(listed().await.iter().all(|(_, ms)| {
        ms.as_i64()
            .is_some_and(|ms| (earliest..=latest).contains(&ms))
    }));
    // Running again at once still waits.
    let report = run(addr, &format!("{JOB}/run"), json!({ "dry_run": false })).await;
    assert_eq!(report["outcome"], "finished", "{report}");
    assert_eq!(
        (report["removed"].as_u64(), report["deferred"].as_u64()),
        (Some(0), Some(2))
    );
    assert!(exists(&old[6]).await && exists(&gone[0]).await);

    // A run 20 hours after the first sighting removes them; a dry run first says so.
    age(&[&old[6], &gone[0]]).await;
    let report = run(addr, &format!("{JOB}/run"), json!({ "dry_run": true })).await;
    assert_eq!(
        (report["unlinked"].as_u64(), report["deferred"].as_u64()),
        (Some(2), Some(0)),
        "both are due"
    );
    let report = run(addr, &format!("{JOB}/run"), json!({ "dry_run": false })).await;
    assert_eq!(report["outcome"], "finished", "{report}");
    assert_eq!(
        (report["removed"].as_u64(), report["deferred"].as_u64()),
        (Some(2), Some(0))
    );
    assert_eq!(report["folders_removed"], 1, "gone's folder is empty now");
    assert!(!exists(&old[6]).await && !exists(&gone[0]).await);
    assert!(db.item_by_path("/content/tv/gone").await.unwrap().is_none());
    for item in old[..6].iter().chain(&kept) {
        assert!(exists(item).await, "{} was removed", item.path);
    }
    assert_eq!(db.unlinked_records().await.unwrap(), []);

    // A link out of view for one run (a library folder briefly away) costs nothing: the
    // run only records the file, and its link is back before the next one.
    let link = lib.join(&old[5].name);
    let away = root.join("away.mkv");
    fs::rename(&link, &away).unwrap();
    let report = run(addr, &format!("{JOB}/run"), json!({ "dry_run": false })).await;
    assert_eq!(
        (report["removed"].as_u64(), report["deferred"].as_u64()),
        (Some(0), Some(1))
    );
    age(&[&old[5]]).await;
    fs::rename(&away, &link).unwrap();
    let report = run(addr, &format!("{JOB}/run"), json!({ "dry_run": false })).await;
    assert_eq!(
        (report["unlinked"].as_u64(), report["removed"].as_u64()),
        (Some(0), Some(0))
    );
    assert!(exists(&old[5]).await);
    assert_eq!(
        db.unlinked_records().await.unwrap(),
        [],
        "a file linked again loses its sighting"
    );

    // Unlinked for real later, it waits from its new first sighting, then goes.
    fs::remove_file(&link).unwrap();
    let report = run(addr, &format!("{JOB}/run"), json!({ "dry_run": false })).await;
    assert_eq!(
        (report["removed"].as_u64(), report["deferred"].as_u64()),
        (Some(0), Some(1))
    );
    age(&[&old[5]]).await;
    let report = run(addr, &format!("{JOB}/run"), json!({ "dry_run": false })).await;
    assert_eq!(report["outcome"], "finished", "{report}");
    assert_eq!(
        (report["checked"].as_u64(), report["removed"].as_u64()),
        (Some(6), Some(1))
    );
    assert!(!exists(&old[5]).await);
    assert!(exists(&old[0]).await && exists(&kept[0]).await);

    // Every link gone at once holds for review. Confirming accepts the files: the next
    // run does not hold again, and a run 20 hours after their first sighting removes them.
    for item in &old[..5] {
        fs::remove_file(lib.join(&item.name)).unwrap();
        // Links to other items keep enough links in the library to pass the minimum.
        let elsewhere = format!("{}/{}", mount.display(), ItemId::new().ids_path());
        std::os::unix::fs::symlink(elsewhere, lib.join(format!("other-{}", item.name))).unwrap();
    }
    let report = run(addr, &format!("{JOB}/run"), json!({ "dry_run": false })).await;
    assert_eq!(report["outcome"], "held", "{report}");
    assert_eq!(report["newly_unlinked"], 5);
    assert_eq!(report["deferred"], 5, "none of them was seen before");
    assert!(
        report["reason"]
            .as_str()
            .is_some_and(|r| r.contains("newly unlinked")),
        "{report}"
    );
    assert_eq!(
        db.unlinked_records().await.unwrap(),
        [],
        "a held run records nothing"
    );
    // A file that turns due between the report and the confirm still waits: the confirm
    // removes only what the review said it would.
    let held_at = report["at_ms"].as_i64().unwrap();
    let first = held_at - 20 * HOUR_MS + 1;
    db.note_unlinked(&[old[0].id], &[old[0].id], first, 0)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(5)).await;
    let confirm = json!({ "at_ms": held_at });
    let report = run(addr, &format!("{JOB}/report/confirm"), confirm).await;
    assert_eq!(
        (report["removed"].as_u64(), report["deferred"].as_u64()),
        (Some(0), Some(5)),
        "{report}"
    );
    assert!(exists(&old[0]).await);
    // The next run does not hold again; it removes the file that is due by now.
    let report = run(addr, &format!("{JOB}/run"), json!({ "dry_run": false })).await;
    assert_eq!(report["outcome"], "finished", "{report}");
    assert_eq!(
        (report["removed"].as_u64(), report["deferred"].as_u64()),
        (Some(1), Some(4))
    );
    let reviewed: Vec<&Item> = old[1..5].iter().collect();
    age(&reviewed).await;
    let report = run(addr, &format!("{JOB}/run"), json!({ "dry_run": false })).await;
    assert_eq!(report["outcome"], "finished", "{report}");
    assert_eq!(report["removed"], 4);
    assert!(exists(&kept[0]).await);

    // A file seen unlinked long ago whose link now sits in a library folder that was then
    // removed from settings: nothing is newly unlinked, but the old sighting no longer
    // counts, so the run holds and the review starts the wait over.
    let second = root.join("lib2");
    fs::create_dir_all(&second).unwrap();
    let elsewhere = format!("{}/{}", mount.display(), ItemId::new().ids_path());
    std::os::unix::fs::symlink(elsewhere, second.join("other.mkv")).unwrap();
    let libraries = async |dirs: Value| {
        let (_, view) = admin(addr, "GET", "/api/v1/settings", "").await;
        let mut settings = view["settings"].clone();
        settings["imports"]["library_dirs"] = dirs;
        let (code, body) = admin(addr, "PUT", "/api/v1/settings", &settings.to_string()).await;
        assert_eq!(code, "HTTP/1.1 200 OK", "{body}");
    };
    libraries(json!([
        { "path": lib, "arr_path": "/tv" },
        { "path": second, "arr_path": "/tv2" }
    ]))
    .await;
    // Linked siblings keep the run under the 90% hold.
    let (late_job, late) = download(&db, "late", &["l.mkv", "m.mkv", "n.mkv", "o.mkv"]).await;
    db.delete_history(&[late_job]).await.unwrap();
    for item in &late[1..] {
        std::os::unix::fs::symlink(pointer(item), lib.join(&item.name)).unwrap();
    }
    let report = run(addr, &format!("{JOB}/run"), json!({ "dry_run": false })).await;
    assert_eq!(report["outcome"], "finished", "{report}");
    assert_eq!(report["deferred"], 1);
    age(&[&late[0]]).await;
    std::os::unix::fs::symlink(pointer(&late[0]), second.join(&late[0].name)).unwrap();
    libraries(json!([{ "path": lib, "arr_path": "/tv" }])).await;
    let report = run(addr, &format!("{JOB}/run"), json!({ "dry_run": false })).await;
    assert_eq!(report["outcome"], "held", "{report}");
    assert!(
        report["reason"]
            .as_str()
            .is_some_and(|r| r.contains("was removed since the last run")),
        "{report}"
    );
    assert!(exists(&late[0]).await);
    let confirm = json!({ "at_ms": report["at_ms"] });
    let report = run(addr, &format!("{JOB}/report/confirm"), confirm).await;
    assert_eq!(
        (report["removed"].as_u64(), report["deferred"].as_u64()),
        (Some(0), Some(1)),
        "the review starts the wait over"
    );
    assert!(exists(&late[0]).await);
    let report = run(addr, &format!("{JOB}/run"), json!({ "dry_run": false })).await;
    assert_eq!(
        report["outcome"], "finished",
        "the reviewed folder set is the new baseline"
    );
    assert_eq!(report["deferred"], 1);

    // What the last run saw cannot be read: the run holds instead of skipping the
    // comparison, and the review writes it again.
    db.write_config(&[("maintenance.unlinked_baseline", "{")], &[])
        .await
        .unwrap();
    let report = run(addr, &format!("{JOB}/run"), json!({ "dry_run": false })).await;
    assert_eq!(report["outcome"], "held", "{report}");
    assert!(
        report["reason"]
            .as_str()
            .is_some_and(|r| r.contains("could not be read")),
        "{report}"
    );
    let confirm = json!({ "at_ms": report["at_ms"] });
    let report = run(addr, &format!("{JOB}/report/confirm"), confirm).await;
    assert_eq!(report["outcome"], "finished", "{report}");
    let report = run(addr, &format!("{JOB}/run"), json!({ "dry_run": false })).await;
    assert_eq!(report["outcome"], "finished", "{report}");
    assert!(exists(&late[0]).await);

    // A run with no unlinked files left still removes the empty folders a stopped run left.
    let (empty_job, _) = download(&db, "empty", &[]).await;
    db.delete_history(&[empty_job]).await.unwrap();
    let empty = db.item_by_path("/content/tv/empty").await.unwrap().unwrap();
    let folders: Vec<_> = (0..500)
        .map(|index| {
            let mut folder =
                Item::child(&empty, &format!("sub-{index}"), ItemKind::Directory).unwrap();
            folder.created_at = 1;
            folder
        })
        .collect();
    db.insert(&folders, &[]).await.unwrap();
    let report = run(addr, &format!("{JOB}/run"), json!({ "dry_run": false })).await;
    assert_eq!(report["outcome"], "finished", "{report}");
    assert_eq!(
        (
            report["removed"].as_u64(),
            report["folders_removed"].as_u64()
        ),
        (Some(0), Some(501))
    );
    assert!(
        db.item_by_path("/content/tv/empty")
            .await
            .unwrap()
            .is_none()
    );

    db.close().await;
    cancel.cancel();
    server.await.unwrap().unwrap();
    let _ = fs::remove_dir_all(root);
}

/// After an upgrade the app mounts elsewhere than the C# install did, and library links
/// still lead into the C# mount folder the stored settings name. They stay ours; a link
/// into an unrelated folder does not.
#[tokio::test]
async fn links_into_the_upgraded_installs_mount_folder_stay_ours() {
    let root = std::env::temp_dir().join(format!("infinidysk-old-mount-{}", ItemId::new()));
    let (lib, mount, old) = (root.join("lib"), root.join("mnt"), root.join("old"));
    fs::create_dir_all(&lib).unwrap();
    fs::create_dir_all(mount.join(".ids")).unwrap();

    // Started once after the upgrade already, recording only the current mount.
    let db = Db::connect(&format!(
        "sqlite:{}",
        root.join("infinidysk.sqlite").display()
    ))
    .await
    .unwrap();
    let stored_mount = json!({ "dir": old }).to_string();
    let form = json!({ "form": null, "mount_dirs": [mount] }).to_string();
    db.write_config(&[("mount", &stored_mount), ("library.form", &form)], &[])
        .await
        .unwrap();

    let (addr, server, cancel) = start(&root, &[]).await;
    let (_, view) = admin(addr, "GET", "/api/v1/settings", "").await;
    let mut settings = view["settings"].clone();
    settings["imports"]["library_dirs"] = json!([{ "path": lib, "arr_path": "/tv" }]);
    settings["health"]["enabled"] = json!(false);
    let (code, _) = admin(addr, "PUT", "/api/v1/settings", &settings.to_string()).await;
    assert_eq!(code, "HTTP/1.1 200 OK");

    let (_, live) = download(&db, "live", &["l.mkv"]).await;
    let link = |name: &str, dir: &Path, id: ItemId| {
        let target = format!("{}/{}", dir.display(), id.ids_path());
        std::os::unix::fs::symlink(target, lib.join(name)).unwrap();
    };
    link("live.mkv", &old, live[0].id);
    link("dead.mkv", &old, ItemId::new());
    link("foreign.mkv", &root.join("elsewhere"), ItemId::new());

    let report = run(addr, &format!("{DEAD}/run"), json!({ "dry_run": true })).await;
    assert_eq!(
        (report["checked"].as_u64(), report["unlinked"].as_u64()),
        (Some(2), Some(1)),
        "{report}"
    );
    let (_, page) = admin(addr, "GET", &format!("{DEAD}/report"), "").await;
    assert!(
        page["files"][0]["path"]
            .as_str()
            .unwrap()
            .ends_with("/dead.mkv"),
        "{page}"
    );

    db.close().await;
    cancel.cancel();
    server.await.unwrap().unwrap();
    let _ = fs::remove_dir_all(root);
}

/// A Sonarr listing `a.mkv` (file 9) and `b.mkv` (file 10) under `/tv/Show`, whose record
/// of file 10 has moved on to another path since.
async fn fake_sonarr(req: Request) -> Json<Value> {
    let path = req.uri().path().to_owned();
    let method = req.method().to_string();
    let body: Value = serde_json::from_slice(
        &axum::body::to_bytes(req.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap_or(Value::Null);
    let file = |id: i64, name: &str| json!({ "id": id, "path": format!("/tv/Show/{name}"), "seriesId": 5 });
    Json(match (method.as_str(), path.as_str()) {
        ("GET", "/api/v3/system/status") => json!({ "appName": "Sonarr", "version": "4.0.0" }),
        ("GET", "/api/v3/series") => json!([{ "id": 5 }]),
        ("GET", "/api/v3/episodefile") => json!([file(9, "a.mkv"), file(10, "b.mkv")]),
        ("GET", "/api/v3/episodefile/9") => file(9, "a.mkv"),
        ("GET", "/api/v3/episodefile/10") => file(10, "b2.mkv"),
        ("GET", "/api/v3/episode") => json!([
            { "id": 101, "episodeFileId": 9, "monitored": true },
            { "id": 102, "episodeFileId": 10, "monitored": true },
        ]),
        ("GET", "/api/v3/rootfolder") => json!([{ "path": "/tv" }]),
        ("DELETE", _) | ("POST", "/api/v3/command") => {
            CALLS
                .lock()
                .unwrap()
                .push((format!("{method} {path}"), body));
            json!({})
        }
        ("GET", _) => json!([]),
        _ => json!({}),
    })
}

#[tokio::test]
async fn removes_dead_links_and_has_the_arr_search_again() {
    let root = std::env::temp_dir().join(format!("infinidysk-dead-links-{}", ItemId::new()));
    let (lib, mount) = (root.join("lib"), root.join("mnt"));
    let show = lib.join("Show");
    fs::create_dir_all(&show).unwrap();
    fs::create_dir_all(mount.join(".ids")).unwrap();

    let sonarr_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let sonarr = sonarr_listener.local_addr().unwrap();
    let fake = axum::Router::new().fallback(fake_sonarr);
    tokio::spawn(async move { axum::serve(sonarr_listener, fake).await });

    let (addr, server, cancel) =
        start(&root, &[("INFINIDYSK__IMPORTS__STRM_KEY", "strmkey")]).await;
    let (_, view) = admin(addr, "GET", "/api/v1/settings", "").await;
    let mut settings = view["settings"].clone();
    assert_eq!(
        settings["maintenance"]["scheduled"],
        json!(["remove-dead-links"]),
        "on by default"
    );
    settings["arr_instances"] = json!([{
        "id": ItemId::new().0, "name": "series", "profile": "sonarr",
        "url": format!("http://{sonarr}"), "api_key": "k",
    }]);
    settings["imports"]["library_dirs"] = json!([{ "path": lib, "arr_path": "/tv" }]);
    settings["network"]["public_url"] = json!("http://media.example");
    settings["health"]["enabled"] = json!(false);
    let (code, _) = admin(addr, "PUT", "/api/v1/settings", &settings.to_string()).await;
    assert_eq!(code, "HTTP/1.1 200 OK");

    // One live link; links and a STRM file to deleted items; a link into someone else's
    // mount and a real file, which are not ours.
    let db = Db::connect(&format!(
        "sqlite:{}",
        root.join("infinidysk.sqlite").display()
    ))
    .await
    .unwrap();
    let (_, live) = download(&db, "live", &["l.mkv"]).await;
    let pointer = |id: ItemId| format!("{}/{}", mount.display(), id.ids_path());
    let link = |name: &str, target: &str| {
        std::os::unix::fs::symlink(target, show.join(name)).unwrap();
    };
    link("live.mkv", &pointer(live[0].id));
    link("a.mkv", &pointer(ItemId::new()));
    link("b.mkv", &pointer(ItemId::new()));
    link(
        "foreign.mkv",
        &format!("/elsewhere/{}", ItemId::new().ids_path()),
    );
    let gone = ItemId::new().ids_path();
    let key = infinidysk_webdav::strm_key("strmkey", &gone);
    fs::write(
        show.join("c.strm"),
        format!("http://media.example/view/{gone}?downloadKey={key}&extension=mkv"),
    )
    .unwrap();
    fs::write(show.join("real.mkv"), "x").unwrap();
    let present = |name: &str| fs::symlink_metadata(show.join(name)).is_ok();

    // Three of four links are dead: far more than a usual run, so it holds for review.
    let report = run(addr, &format!("{DEAD}/run"), json!({ "dry_run": true })).await;
    assert_eq!(report["outcome"], "held", "{report}");
    assert_eq!(
        (report["checked"].as_u64(), report["unlinked"].as_u64()),
        (Some(4), Some(3))
    );
    let (_, page) = admin(addr, "GET", &format!("{DEAD}/report"), "").await;
    let mut listed: Vec<(String, Value)> = page["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| {
            let name = f["path"].as_str().unwrap().rsplit('/').next().unwrap();
            (name.to_owned(), f["arrs"].clone())
        })
        .collect();
    listed.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(
        listed,
        [
            ("a.mkv".to_owned(), json!(["series"])),
            ("b.mkv".to_owned(), json!(["series"])),
            ("c.strm".to_owned(), json!([])),
        ]
    );
    assert!(["a.mkv", "b.mkv", "c.strm"].iter().all(|n| present(n)));
    assert!(CALLS.lock().unwrap().is_empty(), "a dry run calls no Arr");

    let confirm = json!({ "at_ms": report["at_ms"] });
    let report = run(addr, &format!("{DEAD}/report/confirm"), confirm).await;
    assert_eq!(report["trigger"], "review", "{report}");
    assert_eq!(report["removed"], 3);
    for name in ["a.mkv", "b.mkv", "c.strm"] {
        assert!(!present(name), "{name} is still there");
    }
    for name in ["live.mkv", "foreign.mkv", "real.mkv"] {
        assert!(present(name), "{name} was removed");
    }
    // File 10's record moved to another path, so Sonarr keeps it.
    assert_eq!(
        *CALLS.lock().unwrap(),
        [
            ("DELETE /api/v3/episodefile/9".to_owned(), Value::Null),
            (
                "POST /api/v3/command".to_owned(),
                json!({ "name": "EpisodeSearch", "episodeIds": [101] })
            ),
        ]
    );

    db.close().await;
    cancel.cancel();
    server.await.unwrap().unwrap();
    let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn dead_link_cleanup_stops_when_a_peer_is_added_during_the_lookup() {
    let root = tempfile::tempdir().unwrap();
    let lib = root.path().join("lib");
    let mount = root.path().join("mnt");
    fs::create_dir_all(lib.join("Show")).unwrap();
    fs::create_dir_all(mount.join(".ids")).unwrap();
    let link = lib.join("Show/b.mkv");
    std::os::unix::fs::symlink(mount.join(ItemId::new().ids_path()), &link).unwrap();
    let (addr, server, cancel) = start(root.path(), &[]).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (_, view) = admin(addr, "GET", "/api/v1/settings", "").await;
    let mut settings = view["settings"].clone();
    settings["imports"]["library_dirs"] = json!([{ "path": lib, "arr_path": "/tv" }]);
    settings["arr_instances"] = json!([{
        "id": ItemId::new().0, "name": "series", "profile": "sonarr",
        "url": url, "api_key": "placeholder-sonarr"
    }]);
    let mut changed = settings.clone();
    changed["arr_instances"]
        .as_array_mut()
        .unwrap()
        .push(json!({
            "id": ItemId::new().0, "name": "shows", "profile": "holyarrs",
            "url": format!("{url}/sonarr"), "api_key": "placeholder-shows"
        }));
    // Save after the candidate was selected and before the lookup returns.
    let fake = axum::Router::new().fallback(move |req: Request| {
        let changed = changed.clone();
        async move {
            if req.uri().path() == "/api/v3/episode" {
                let (code, _) = admin(addr, "PUT", "/api/v1/settings", &changed.to_string()).await;
                assert_eq!(code, "HTTP/1.1 200 OK");
            }
            fake_sonarr(req).await
        }
    });
    tokio::spawn(async move { axum::serve(listener, fake).await.unwrap() });
    let (code, _) = admin(addr, "PUT", "/api/v1/settings", &settings.to_string()).await;
    assert_eq!(code, "HTTP/1.1 200 OK");
    wait_for_discovery(addr).await;
    let dry = run(addr, &format!("{DEAD}/run"), json!({"dry_run": true})).await;
    assert_eq!(dry["outcome"], "held", "{dry}");
    let report = run(
        addr,
        &format!("{DEAD}/report/confirm"),
        json!({"at_ms": dry["at_ms"]}),
    )
    .await;
    assert_eq!(report["outcome"], "stopped", "{report}");
    assert_eq!(
        report["reason"],
        "library settings or Arr identities changed during cleanup"
    );
    assert_eq!(report["removed"], 0);
    assert!(link.is_symlink());
    cancel.cancel();
    server.await.unwrap().unwrap();
}

/// An install whose import from 1.x never finished bringing back the files it skipped
/// keeps its library links to them: after the upgrade, remove dead links holds them for
/// review, even below the usual hold share, until the admin confirms one run.
#[tokio::test]
async fn links_the_1x_import_may_have_skipped_wait_for_review() {
    use sqlx::Connection as _;

    let root = std::env::temp_dir().join(format!("infinidysk-review-links-{}", ItemId::new()));
    let url = format!("sqlite:{}", root.join("infinidysk.sqlite").display());
    fs::create_dir_all(&root).unwrap();
    // The database as the previous release left it: the import finished, the pass that
    // brings back skipped files did not, and migration 0015 has not run.
    let db = Db::connect(&url).await.unwrap();
    db.write_config(
        &[
            ("upgrade.state", "\"done\""),
            ("upgrade.report", "\"r\""),
            ("upgrade.download_ids", "true"),
            ("upgrade.unowned_kept", "true"),
            ("upgrade.skipped_retried.4", "true"),
        ],
        &[],
    )
    .await
    .unwrap();
    db.close().await;
    let mut raw = sqlx::SqliteConnection::connect(&url).await.unwrap();
    sqlx::query("DELETE FROM _sqlx_migrations WHERE version = 15")
        .execute(&mut raw)
        .await
        .unwrap();
    raw.close().await.unwrap();
    dead_links_wait_for_review(&root).await;
}

/// An import from 1.x that skipped files writes the review with its done state, after
/// migration 0015 ran: the links to those files are held the same way.
#[tokio::test]
async fn links_to_files_a_finished_import_skipped_wait_for_review() {
    let root = std::env::temp_dir().join(format!("infinidysk-review-import-{}", ItemId::new()));
    fs::create_dir_all(&root).unwrap();
    let url = format!("sqlite:{}", root.join("infinidysk.sqlite").display());
    // What a fresh or resumed import that skipped files writes when it finishes.
    let db = Db::connect(&url).await.unwrap();
    db.write_config(
        &[
            ("upgrade.state", "\"done\""),
            ("upgrade.report", "\"r\""),
            ("maintenance.dead_links_review", "true"),
        ],
        &[],
    )
    .await
    .unwrap();
    db.close().await;
    dead_links_wait_for_review(&root).await;
}

/// Starts the install in `root`, whose import from 1.x is done and whose remove dead
/// links waits for review, and checks that one dead link in 21 is held until confirmed.
async fn dead_links_wait_for_review(root: &Path) {
    let (lib, mount) = (root.join("lib"), root.join("mnt"));
    let show = lib.join("Show");
    fs::create_dir_all(&show).unwrap();
    fs::create_dir_all(mount.join(".ids")).unwrap();
    let url = format!("sqlite:{}", root.join("infinidysk.sqlite").display());

    let (addr, server, cancel) = start(root, &[]).await;
    let (_, view) = admin(addr, "GET", "/api/v1/settings", "").await;
    let mut settings = view["settings"].clone();
    settings["imports"]["library_dirs"] = json!([{ "path": lib, "arr_path": "/tv" }]);
    settings["health"]["enabled"] = json!(false);
    let (code, _) = admin(addr, "PUT", "/api/v1/settings", &settings.to_string()).await;
    assert_eq!(code, "HTTP/1.1 200 OK");

    let db = Db::connect(&url).await.unwrap();
    let review = || async {
        db.config()
            .await
            .unwrap()
            .iter()
            .any(|(k, _)| k == "maintenance.dead_links_review")
    };
    assert!(review().await, "the upgrade leaves the review set");
    let names: Vec<String> = (0..20).map(|n| format!("e{n}.mkv")).collect();
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    let (_, live) = download(&db, "live", &names).await;
    let pointer = |id: ItemId| format!("{}/{}", mount.display(), id.ids_path());
    for file in &live {
        std::os::unix::fs::symlink(pointer(file.id), show.join(&file.name)).unwrap();
    }
    // Points at a 1.x id this install never got: a file the import skipped.
    let skipped = ItemId::new();
    std::os::unix::fs::symlink(pointer(skipped), show.join("skipped.mkv")).unwrap();
    let present = |name: &str| fs::symlink_metadata(show.join(name)).is_ok();

    // One dead link in 21 is below the usual hold share, yet the run waits.
    let report = run(addr, &format!("{DEAD}/run"), json!({ "dry_run": false })).await;
    assert_eq!(report["outcome"], "held", "{report}");
    assert_eq!(
        (report["checked"].as_u64(), report["unlinked"].as_u64()),
        (Some(21), Some(1))
    );
    assert!(
        report["reason"].as_str().unwrap().contains("1.x"),
        "{report}"
    );
    assert!(present("skipped.mkv"), "a held run removes nothing");
    assert!(review().await);

    // Links that went dead after the report are not in the confirmed list, even one to
    // the same file as a listed link: they stay, and so does the review.
    std::os::unix::fs::symlink(pointer(ItemId::new()), show.join("late.mkv")).unwrap();
    std::os::unix::fs::symlink(pointer(skipped), show.join("skipped copy.mkv")).unwrap();
    let confirm = json!({ "at_ms": report["at_ms"] });
    let report = run(addr, &format!("{DEAD}/report/confirm"), confirm).await;
    assert_eq!(report["removed"], 1, "{report}");
    assert!(!present("skipped.mkv"));
    for name in ["late.mkv", "skipped copy.mkv"] {
        assert!(present(name), "a confirmed run removed unlisted {name}");
    }
    assert!(review().await, "an unreviewed dead link keeps the review");

    // An unmounted library volume can leave an empty folder: finding no links there
    // does not end the review.
    let away = root.join("lib-away");
    fs::rename(&lib, &away).unwrap();
    fs::create_dir(&lib).unwrap();
    let report = run(addr, &format!("{DEAD}/run"), json!({ "dry_run": false })).await;
    assert_eq!(report["outcome"], "stopped", "{report}");
    assert!(
        report["reason"].as_str().unwrap().contains("is empty"),
        "{report}"
    );
    assert!(review().await, "an empty library folder keeps the review");
    fs::remove_dir(&lib).unwrap();
    fs::rename(&away, &lib).unwrap();

    // A STRM file that cannot be read may be a dead link no one reviewed: the run stops
    // instead of skipping it, so the review stays.
    let locked = show.join("locked.strm");
    fs::write(&locked, "x").unwrap();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
    // Root reads it anyway.
    if fs::read(&locked).is_err() {
        let report = run(addr, &format!("{DEAD}/run"), json!({ "dry_run": false })).await;
        assert_eq!(report["outcome"], "stopped", "{report}");
        assert!(
            report["reason"].as_str().unwrap().contains("locked.strm"),
            "{report}"
        );
        assert!(review().await, "an unreadable STRM file keeps the review");
    }
    fs::remove_file(&locked).unwrap();

    // Without the saved STRM keys, links that use an older key would not count as ours
    // and could end the review unseen: a run that cannot read them stops instead.
    let keys = "library.previous_keys";
    let saved = db
        .config()
        .await
        .unwrap()
        .into_iter()
        .find(|(k, _)| k == keys);
    db.write_config(&[(keys, "{")], &[]).await.unwrap();
    let report = run(addr, &format!("{DEAD}/run"), json!({ "dry_run": false })).await;
    assert_eq!(report["outcome"], "stopped", "{report}");
    assert!(
        report["reason"].as_str().unwrap().contains(keys),
        "{report}"
    );
    assert!(review().await, "unreadable library state keeps the review");
    match &saved {
        Some((_, value)) => db
            .write_config(&[(keys, value.as_str())], &[])
            .await
            .unwrap(),
        None => db.write_config(&[], &[keys]).await.unwrap(),
    }

    let report = run(addr, &format!("{DEAD}/run"), json!({ "dry_run": false })).await;
    assert_eq!(report["outcome"], "held", "{report}");
    assert_eq!(report["unlinked"], 2, "{report}");
    assert!(present("late.mkv"), "a held run removes nothing");
    let confirm = json!({ "at_ms": report["at_ms"] });
    let report = run(addr, &format!("{DEAD}/report/confirm"), confirm).await;
    assert_eq!(report["removed"], 2, "{report}");
    assert!(!present("late.mkv") && !present("skipped copy.mkv"));
    assert!(!review().await, "a reviewed run ends the review");

    // Later runs act on their own again.
    std::os::unix::fs::symlink(pointer(ItemId::new()), show.join("gone.mkv")).unwrap();
    let report = run(addr, &format!("{DEAD}/run"), json!({ "dry_run": false })).await;
    assert_eq!(report["outcome"], "finished", "{report}");
    assert_eq!(report["removed"], 1, "{report}");
    assert!(!present("gone.mkv"));
    assert!(names.iter().all(|n| present(n)));

    // Two names that differ only in bytes that are not UTF-8 show as the same text, yet
    // confirming removes only the one the report listed. Linux allows such names; macOS
    // does not, so the check runs only where they can be made, and always on Linux.
    let odd = |byte: u8| {
        show.join(std::ffi::OsStr::from_bytes(&[
            b'o', byte, b'.', b'm', b'k', b'v',
        ]))
    };
    let twin = ItemId::new();
    let made = std::os::unix::fs::symlink(pointer(twin), odd(0xff));
    assert!(
        made.is_ok() || !cfg!(target_os = "linux"),
        "Linux must allow a name that is not UTF-8: {made:?}"
    );
    if made.is_ok() {
        let report = run(addr, &format!("{DEAD}/run"), json!({ "dry_run": true })).await;
        assert_eq!(report["unlinked"], 1, "{report}");
        std::os::unix::fs::symlink(pointer(twin), odd(0xfe)).unwrap();
        let confirm = json!({ "at_ms": report["at_ms"] });
        let report = run(addr, &format!("{DEAD}/report/confirm"), confirm).await;
        assert_eq!(report["removed"], 1, "{report}");
        assert!(fs::symlink_metadata(odd(0xff)).is_err());
        assert!(
            fs::symlink_metadata(odd(0xfe)).is_ok(),
            "a confirmed run removed a link whose name only looks the same"
        );
    }

    db.close().await;
    cancel.cancel();
    server.await.unwrap().unwrap();
    let _ = fs::remove_dir_all(root);
}

/// Remove unread downloads: a dry run lists whole downloads in the chosen category folder
/// that nobody read for the window; confirming it removes only those it listed and still
/// unread; a run removes at most 100, oldest first.
#[tokio::test]
async fn unread_preview_and_confirm() {
    let root = std::env::temp_dir().join(format!("infinidysk-unread-{}", ItemId::new()));
    fs::create_dir_all(root.join("mnt")).unwrap();
    let db_path = root.join("infinidysk.sqlite");
    let url = format!("sqlite:{}", db_path.display());
    // Reads were recorded long before any of these downloads, and the import from 1.x
    // is done.
    let db = Db::connect(&url).await.unwrap();
    db.write_config(
        &[
            ("maintenance.unread_observed_since_ms", "1"),
            ("upgrade.state", "\"done\""),
        ],
        &[],
    )
    .await
    .unwrap();
    db.close().await;
    let (addr, server, cancel) = start(&root, &[]).await;

    let (_, view) = admin(addr, "GET", "/api/v1/maintenance", "").await;
    let job = view["jobs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|j| j["job"] == "remove-unread-downloads")
        .unwrap()
        .clone();
    assert_eq!(job["scheduled"], false, "off by default: {job}");
    assert_eq!(job["has_dry_run"], true);
    assert!(
        job["unavailable_reason"].is_null(),
        "no library folders needed"
    );

    let (_, view) = admin(addr, "GET", "/api/v1/settings", "").await;
    let mut settings = view["settings"].clone();
    settings["maintenance"]["unread_categories"] = json!(["Old"]);
    settings["health"]["enabled"] = json!(false);
    let (code, saved) = admin(addr, "PUT", "/api/v1/settings", &settings.to_string()).await;
    assert_eq!(code, "HTTP/1.1 200 OK", "{saved}");

    let db = Db::connect(&url).await.unwrap();
    let exists = async |item: &Item| db.item(item.id).await.unwrap().is_some();
    let (_, read) = download_in(&db, "old", "read", &["a.mkv", "b.mkv"], 1).await;
    let (_, kept) = download_in(&db, "old", "kept", &["c.mkv"], 2).await;
    let (pruned_job, pruned) = download_in(&db, "old", "pruned", &["d.mkv"], 3).await;
    db.delete_history(&[pruned_job]).await.unwrap();
    let (_, other) = download_in(&db, "other", "elsewhere", &["e.mkv"], 1).await;

    let report = run(addr, &format!("{UNREAD}/run"), json!({ "dry_run": true })).await;
    assert_eq!(report["outcome"], "finished", "{report}");
    assert_eq!(report["unlinked"], 3, "{report}");
    assert_eq!(report["unlinked_bytes"], 4_000);
    assert_eq!(report["removed"], 0);
    let (_, page) = admin(addr, "GET", &format!("{UNREAD}/report"), "").await;
    let listed: Vec<&str> = page["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["path"].as_str().unwrap())
        .collect();
    assert_eq!(
        listed,
        [
            "/content/old/read",
            "/content/old/kept",
            "/content/old/pruned"
        ],
        "whole downloads, oldest first, only in the chosen folder"
    );
    assert!(exists(&read[0]).await, "a dry run removes nothing");

    // Played since the preview: confirming skips it, and a newer download is not listed.
    db.note_external_read(read[1].id, infinidysk_db::now_ms())
        .await
        .unwrap();
    let (_, newer) = download_in(&db, "old", "newer", &["f.mkv"], 4).await;
    let confirm = json!({ "at_ms": report["at_ms"] });
    let report = run(addr, &format!("{UNREAD}/report/confirm"), confirm).await;
    assert_eq!(report["trigger"], "review", "{report}");
    assert_eq!(report["removed"], 2, "{report}");
    assert_eq!(report["removed_bytes"], 2_000);
    assert!(!exists(&kept[0]).await);
    assert!(
        db.item_by_path("/content/old/kept")
            .await
            .unwrap()
            .is_none()
    );
    assert!(!exists(&pruned[0]).await, "pruned history still qualifies");
    for item in read.iter().chain(&newer).chain(&other) {
        assert!(exists(item).await, "{} was removed", item.path);
    }
    assert!(db.item_by_path("/content/old").await.unwrap().is_some());
    db.delete_item(newer[0].id).await.unwrap();

    // At most 100 a run, oldest first; the read download ahead of them takes no slot.
    let mut packs = Vec::new();
    for n in 0..101 {
        let (_, items) = download_in(&db, "old", &format!("p{n:03}"), &["x.mkv"], 10 + n).await;
        packs.push(items);
    }
    let report = run(addr, &format!("{UNREAD}/run"), json!({ "dry_run": false })).await;
    assert_eq!(report["outcome"], "finished", "{report}");
    assert_eq!(report["removed"], 100, "{report}");
    assert!(!exists(&packs[99][0]).await);
    assert!(
        exists(&packs[100][0]).await,
        "the newest waits for the next run"
    );
    assert!(exists(&read[0]).await);
    let report = run(addr, &format!("{UNREAD}/run"), json!({ "dry_run": false })).await;
    assert_eq!(report["removed"], 1, "{report}");
    assert!(!exists(&packs[100][0]).await);

    db.close().await;
    cancel.cancel();
    server.await.unwrap().unwrap();
    let _ = fs::remove_dir_all(root);
}

/// A Radarr whose one SAB client holds our key and downloads into `movies`.
async fn fake_radarr(
    axum::extract::State(app): axum::extract::State<SocketAddr>,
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
                { "name": "movieCategory", "value": "movies" },
            ],
        }]),
        "/api/v3/rootfolder" => json!([{ "path": "/movies" }]),
        _ if req.method() == axum::http::Method::GET => json!([]),
        _ => json!({}),
    })
}

/// A finished download in `/content/movies` whose submitter opted it into unread cleanup.
async fn consented(db: &Db, folder: &str) -> Vec<Item> {
    let mut items = Vec::new();
    let category = if let Some(found) = db.item_by_path("/content/movies").await.unwrap() {
        found
    } else {
        let content = db.item_by_path("/content").await.unwrap().unwrap();
        let made = Item::child(&content, "movies", ItemKind::Directory).unwrap();
        items.push(made.clone());
        made
    };
    let mut dir = Item::child(&category, folder, ItemKind::Directory).unwrap();
    dir.created_at = 1;
    let mut file = Item::child(&dir, "a.mkv", ItemKind::NzbFile).unwrap();
    file.created_at = 1;
    file.size = Some(1_000);
    let job = QueueEntry {
        id: JobId::new(),
        created_at: 1,
        file_name: format!("{folder}.nzb"),
        job_name: folder.to_owned(),
        category: "Movies".to_owned(),
        priority: 0,
        post_processing: 0,
        nzb_blob: BlobId::new(),
        nzb_size: 3,
        total_bytes: 1,
        paused: true,
        retry_at: None,
        attempts: 0,
        stuck_count: 0,
        last_error: None,
        content_hash: None,
    };
    db.enqueue_with_unread_consent(&job, b"nzb", true)
        .await
        .unwrap();
    let history = HistoryEntry {
        id: job.id,
        created_at: 1,
        file_name: job.file_name.clone(),
        job_name: job.job_name.clone(),
        category: job.category.clone(),
        status: JobStatus::Completed,
        total_bytes: 1,
        download_seconds: 1,
        fail_message: None,
        download_dir: Some(dir.id),
        nzb_blob: Some(job.nzb_blob),
        storage: None,
    };
    items.extend([dir, file.clone()]);
    assert!(
        db.finish_job(&history, &items, &[], &[], &[])
            .await
            .unwrap()
    );
    vec![file]
}

/// In a category folder an enabled Arr uses, remove unread downloads takes only downloads
/// their submitter opted in, and Arr ownership and library links still keep those.
#[tokio::test]
async fn unread_in_an_arr_folder_takes_only_opted_in_downloads() {
    let root = std::env::temp_dir().join(format!("infinidysk-unread-{}", ItemId::new()));
    let (lib, mount) = (root.join("lib"), root.join("mnt"));
    fs::create_dir_all(&lib).unwrap();
    fs::create_dir_all(mount.join(".ids")).unwrap();
    let url = format!("sqlite:{}", root.join("infinidysk.sqlite").display());
    let db = Db::connect(&url).await.unwrap();
    db.write_config(
        &[
            ("maintenance.unread_observed_since_ms", "1"),
            ("upgrade.state", "\"done\""),
        ],
        &[],
    )
    .await
    .unwrap();
    db.close().await;
    let (addr, server, cancel) = start(
        &root,
        &[
            ("INFINIDYSK__SAB__API_KEY", "sabkey"),
            ("INFINIDYSK__SAB__UNREAD_API_KEY", "cleanupkey"),
        ],
    )
    .await;
    let radarr_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let radarr = radarr_listener.local_addr().unwrap();
    let fake = axum::Router::new().fallback(fake_radarr).with_state(addr);
    tokio::spawn(async move { axum::serve(radarr_listener, fake).await });

    let instance = ItemId::new().0;
    let (_, view) = admin(addr, "GET", "/api/v1/settings", "").await;
    let mut settings = view["settings"].clone();
    settings["arr_instances"] = json!([{
        "id": instance, "name": "movies", "profile": "radarr",
        "url": format!("http://{radarr}"), "api_key": "k",
    }]);
    settings["imports"]["library_dirs"] = json!([{ "path": lib, "arr_path": "/movies" }]);
    settings["health"]["enabled"] = json!(false);
    let (code, saved) = admin(addr, "PUT", "/api/v1/settings", &settings.to_string()).await;
    assert_eq!(code, "HTTP/1.1 200 OK", "{saved}");

    let db = Db::connect(&url).await.unwrap();
    let exists = async |item: &Item| db.item(item.id).await.unwrap().is_some();
    let opted_in = consented(&db, "opted-in").await;
    let (_, regular) = download_in(&db, "movies", "regular", &["b.mkv"], 1).await;
    let owned = consented(&db, "owned").await;
    db.record_owner(instance, owned[0].id, Some(1), "/movies/M/a.mkv", None)
        .await
        .unwrap();
    let linked = consented(&db, "linked").await;
    std::os::unix::fs::symlink(
        format!("{}/{}", mount.display(), linked[0].id.ids_path()),
        lib.join("linked.mkv"),
    )
    .unwrap();

    // The run waits for the Arr's first check, which names its categories.
    let deadline = Instant::now() + Duration::from_secs(20);
    let report = loop {
        let report = run(addr, &format!("{UNREAD}/run"), json!({ "dry_run": true })).await;
        if report["outcome"] == "finished" {
            break report;
        }
        assert!(
            Instant::now() < deadline,
            "the Arr was never checked: {report}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    let (_, page) = admin(addr, "GET", &format!("{UNREAD}/report"), "").await;
    let listed: Vec<&str> = page["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["path"].as_str().unwrap())
        .collect();
    assert_eq!(listed, ["/content/movies/opted-in"], "{report}");

    let report = run(addr, &format!("{UNREAD}/run"), json!({ "dry_run": false })).await;
    assert_eq!(report["removed"], 1, "{report}");
    assert!(!exists(&opted_in[0]).await);
    for item in regular.iter().chain(&owned).chain(&linked) {
        assert!(exists(item).await, "{} was removed", item.path);
    }

    db.close().await;
    cancel.cancel();
    server.await.unwrap().unwrap();
    let _ = fs::remove_dir_all(root);
}

/// A settings save during a run stops it before the next removal: it chose its downloads
/// with the old retention and library folders.
#[tokio::test]
async fn a_settings_save_during_an_unread_run_stops_its_removals() {
    let root = std::env::temp_dir().join(format!("infinidysk-unread-{}", ItemId::new()));
    fs::create_dir_all(root.join("mnt")).unwrap();
    let url = format!("sqlite:{}", root.join("infinidysk.sqlite").display());
    let db = Db::connect(&url).await.unwrap();
    db.write_config(
        &[
            ("maintenance.unread_observed_since_ms", "1"),
            ("upgrade.state", "\"done\""),
        ],
        &[],
    )
    .await
    .unwrap();
    let (addr, server, cancel) = start(&root, &[]).await;
    let (_, view) = admin(addr, "GET", "/api/v1/settings", "").await;
    let mut settings = view["settings"].clone();
    settings["maintenance"]["unread_categories"] = json!(["old"]);
    settings["maintenance"]["unread_days"] = json!(7);
    settings["health"]["enabled"] = json!(false);
    let (code, saved) = admin(addr, "PUT", "/api/v1/settings", &settings.to_string()).await;
    assert_eq!(code, "HTTP/1.1 200 OK", "{saved}");

    // Ten days unread: removable with 7 days, kept with 30.
    let at = infinidysk_db::now_ms() - 10 * 86_400_000;
    let mut downloads = Vec::new();
    for n in 0..3 {
        downloads.push(download_in(&db, "old", &format!("d{n}"), &["x.mkv"], at + n).await);
    }

    // Writes wait while this transaction holds the database: the run's first removal,
    // and the save, which holds the settings until its write lands.
    let raw = sqlx::SqlitePool::connect(&url).await.unwrap();
    let mut lock = raw.acquire().await.unwrap();
    sqlx::raw_sql("BEGIN IMMEDIATE")
        .execute(&mut *lock)
        .await
        .unwrap();
    let (code, started) = admin(
        addr,
        "POST",
        &format!("{UNREAD}/run"),
        r#"{"dry_run":false}"#,
    )
    .await;
    assert_eq!(code, "HTTP/1.1 200 OK", "{started}");
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let (_, view) = admin(addr, "GET", "/api/v1/maintenance", "").await;
        if view["running"]["step"] == "Removing downloads" {
            break;
        }
        assert!(Instant::now() < deadline, "no removal started: {view}");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    settings["maintenance"]["unread_days"] = json!(30);
    let save =
        tokio::spawn(
            async move { admin(addr, "PUT", "/api/v1/settings", &settings.to_string()).await },
        );
    // The save holds the settings lock until its write lands, and a read of the settings
    // queues behind it: a read that does not answer shows the save reached the lock.
    let read = loop {
        let mut read =
            tokio::spawn(async move { admin(addr, "GET", "/api/v1/settings", "").await });
        match tokio::time::timeout(Duration::from_millis(250), &mut read).await {
            Err(_) => break read,
            Ok(answered) => {
                let (_, view) = answered.unwrap();
                assert_eq!(view["settings"]["maintenance"]["unread_days"], 7, "{view}");
                assert!(Instant::now() < deadline, "the save never waited");
            }
        }
    };
    sqlx::raw_sql("ROLLBACK").execute(&mut *lock).await.unwrap();
    drop(lock);
    raw.close().await;
    let (code, saved) = save.await.unwrap();
    assert_eq!(code, "HTTP/1.1 200 OK", "{saved}");
    let (_, view) = read.await.unwrap();
    assert_eq!(
        view["settings"]["maintenance"]["unread_days"], 30,
        "the read did not wait behind the save: {view}"
    );

    let report = ended(addr, "remove-unread-downloads").await;
    assert_eq!(report["outcome"], "stopped", "{report}");
    assert!(
        report["reason"]
            .as_str()
            .is_some_and(|r| r.starts_with("settings were saved")),
        "{report}"
    );
    // The step shows after the first check, so the first removal was already waiting on
    // the database; the check before the second one stops the run.
    assert_eq!(report["removed"], 1, "{report}");
    let (first, items) = &downloads[0];
    assert!(db.item(items[0].id).await.unwrap().is_none(), "{report}");
    assert!(
        db.history_entry(*first).await.unwrap().is_none(),
        "{report}"
    );
    for (job, items) in &downloads[1..] {
        assert!(db.item(items[0].id).await.unwrap().is_some(), "{report}");
        assert!(db.history_entry(*job).await.unwrap().is_some(), "{report}");
    }

    db.close().await;
    cancel.cancel();
    server.await.unwrap().unwrap();
    let _ = fs::remove_dir_all(root);
}

/// Read recording starts just before FUSE, or `WebDAV` without FUSE, serves reads. A start
/// that stops earlier read nothing, so the next start keeps an old observation floor; so
/// does one that served and stopped with every connection ended.
#[tokio::test]
async fn a_start_that_stops_before_serving_keeps_the_unread_floor() {
    const FLOOR: &str = "maintenance.unread_observed_since_ms";
    const MARKER: &str = "maintenance.unread_recording";
    let root = std::env::temp_dir().join(format!("infinidysk-unread-{}", ItemId::new()));
    fs::create_dir_all(root.join("mnt")).unwrap();
    let url = format!("sqlite:{}", root.join("infinidysk.sqlite").display());
    let db = Db::connect(&url).await.unwrap();
    db.write_config(&[(FLOOR, "1"), ("upgrade.state", "\"done\"")], &[])
        .await
        .unwrap();
    db.close().await;
    let stored = async || {
        let db = Db::connect(&url).await.unwrap();
        let config = db.config().await.unwrap();
        db.close().await;
        let get = |key: &str| {
            config
                .iter()
                .find(|(k, _)| k == key)
                .map(|(_, v)| v.clone())
        };
        (get(FLOOR), get(MARKER))
    };

    // Saving the generated secrets fails, after settings load and before FUSE starts.
    let raw = sqlx::SqlitePool::connect(&url).await.unwrap();
    sqlx::raw_sql(
        "CREATE TRIGGER no_secrets BEFORE INSERT ON config WHEN NEW.key = 'webdav' \
         BEGIN SELECT RAISE(ABORT, 'refused'); END;",
    )
    .execute(&raw)
    .await
    .unwrap();
    let (_, server, _cancel) = start(&root, &[]).await;
    let error = server.await.unwrap().unwrap_err();
    assert!(
        format!("{error:#}").contains("storing generated secrets"),
        "{error:#}"
    );
    sqlx::raw_sql("DROP TRIGGER no_secrets")
        .execute(&raw)
        .await
        .unwrap();
    assert_eq!(stored().await, (Some("1".to_owned()), None));

    // `WebDAV` only: creating the admin account fails after FUSE would have started and
    // before HTTP serves, so no read could have been missed either.
    sqlx::raw_sql(
        "CREATE TRIGGER no_admin BEFORE INSERT ON accounts \
         BEGIN SELECT RAISE(ABORT, 'refused'); END;",
    )
    .execute(&raw)
    .await
    .unwrap();
    let webdav_only = [
        ("INFINIDYSK__MOUNT__FUSE", "false"),
        ("INFINIDYSK_ADMIN_USERNAME", "admin"),
        ("INFINIDYSK_ADMIN_PASSWORD", "not-a-real-password"),
    ];
    let (_, server, _cancel) = start(&root, &webdav_only).await;
    let error = server.await.unwrap().unwrap_err();
    assert!(
        format!("{error:#}").contains("creating the admin account"),
        "{error:#}"
    );
    sqlx::raw_sql("DROP TRIGGER no_admin")
        .execute(&raw)
        .await
        .unwrap();
    raw.close().await;
    assert_eq!(stored().await, (Some("1".to_owned()), None));

    let (addr, server, cancel) = start(&root, &[("INFINIDYSK__MOUNT__FUSE", "false")]).await;
    let (code, _) = admin(addr, "GET", "/api/v1/maintenance", "").await;
    assert_eq!(code, "HTTP/1.1 200 OK");
    assert_eq!(stored().await, (Some("1".to_owned()), Some("1".to_owned())));
    cancel.cancel();
    server.await.unwrap().unwrap();
    assert_eq!(
        stored().await,
        (Some("1".to_owned()), None),
        "a drained stop keeps the floor"
    );
    let _ = fs::remove_dir_all(root);
}
