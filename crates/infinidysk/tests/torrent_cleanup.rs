//! Remove unused torrent files, end to end with a running server, library folders and
//! simulated Arrs, on SQLite and, when `INFINIDYSK_TEST_POSTGRES_URL` is set, on PostgreSQL.
#![allow(clippy::unwrap_used)] // Test helpers outside `#[test]` fns; panics are the assertions.

use std::fs;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::extract::{Request, State};
use infinidysk::app::{Boot, Exit, serve};
use infinidysk_core::{InfoHash, ItemId, ItemKind, JobId};
use infinidysk_db::torrents::{
    HandoffState, NewTorrentJob, PublishedFile, Reserved, TorrentOrigin, TorrentOutput,
    TorrentStep, TorrentSubmission, TorrentWork,
};
use infinidysk_db::{ArrOwner, Db, HELD_FOR_UPGRADE, Item, Superseded, now_ms};
use serde_json::{Value, json};
use sqlx::AssertSqlSafe;
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const JOB: &str = "remove-unused-torrent-files";
const HOUR: i64 = 60 * 60 * 1000;
const CLIENT: Uuid = Uuid::from_u128(8);
const ACCOUNT: Uuid = Uuid::from_u128(7);

/// What a simulated Sonarr says about torrents.
#[derive(Clone, Default)]
struct Sonarr {
    /// Info hashes in its queue.
    queued: Vec<String>,
    /// Info hash, dropped path and imported path of its imports.
    imported: Vec<(String, String, String)>,
    /// The files it has now.
    files: Vec<String>,
    down: bool,
}

type Shared = Arc<Mutex<Sonarr>>;

async fn answer(State(sonarr): State<Shared>, req: Request) -> axum::response::Response {
    use axum::response::IntoResponse as _;
    let sonarr = sonarr.lock().unwrap().clone();
    if sonarr.down {
        return axum::http::StatusCode::BAD_GATEWAY.into_response();
    }
    let path = req.uri().path();
    // HolyArrs answers the same below a path of its own, and says who it is.
    let holy = path.strip_prefix("/sonarr");
    let body = match holy.unwrap_or(path) {
        "/api/v3/system/status" if holy.is_some() => json!({ "appName": "Sonarr",
            "instanceName": "HolyArrs", "packageAuthor": "HolyArrs", "version": "4.0.0" }),
        "/api/v3/system/status" => json!({ "appName": "Sonarr", "version": "4.0.0" }),
        "/api/v3/rootfolder" => json!([{ "path": "/tv", "accessible": true }]),
        "/api/v3/queue" => {
            let records: Vec<Value> = sonarr
                .queued
                .iter()
                .enumerate()
                .map(|(n, hash)| {
                    // An Arr sends the hash in upper case.
                    json!({ "id": n, "downloadId": hash.to_uppercase(), "title": "t",
                        "status": "completed", "trackedDownloadState": "importPending" })
                })
                .collect();
            json!({ "totalRecords": records.len(), "records": records })
        }
        "/api/v3/history" => {
            let records: Vec<Value> = sonarr
                .imported
                .iter()
                .enumerate()
                .map(|(n, (hash, dropped, path))| {
                    json!({ "id": n, "downloadId": hash.to_uppercase(), "eventType": "downloadFolderImported",
                        "data": { "droppedPath": dropped, "importedPath": path } })
                })
                .collect();
            json!({ "totalRecords": records.len(), "records": records })
        }
        "/api/v3/series" => json!([{ "id": 5 }]),
        "/api/v3/episodefile" => {
            let files = sonarr.files.iter().enumerate();
            files
                .map(|(n, path)| json!({ "id": n + 100, "path": path, "seriesId": 5 }))
                .collect()
        }
        _ => json!([]),
    };
    axum::Json(body).into_response()
}

async fn sonarr() -> (Shared, SocketAddr) {
    let shared = Shared::default();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new()
        .fallback(answer)
        .with_state(Arc::clone(&shared));
    tokio::spawn(async move { axum::serve(listener, app).await });
    (shared, addr)
}

/// A running server, its database and its library folder.
struct Install {
    root: tempfile::TempDir,
    db: Db,
    addr: SocketAddr,
    cancel: CancellationToken,
    server: JoinHandle<anyhow::Result<Exit>>,
    http: reqwest::Client,
    postgres: Option<(sqlx::PgPool, String)>,
}

impl Install {
    async fn all() -> Vec<Self> {
        let sqlite = Self::start(None).await;
        let Ok(server) = std::env::var("INFINIDYSK_TEST_POSTGRES_URL") else {
            eprintln!("skipped on PostgreSQL: INFINIDYSK_TEST_POSTGRES_URL is not set");
            return vec![sqlite];
        };
        vec![sqlite, Self::start(Some(server)).await]
    }

    async fn start(server: Option<String>) -> Self {
        let root = tempfile::TempDir::new().unwrap();
        let home = root.path();
        fs::create_dir_all(home.join("lib/Show")).unwrap();
        fs::create_dir_all(home.join("mnt/.ids")).unwrap();
        let (url, postgres) = if let Some(server) = server {
            let name = format!("infinidysk_test_{}", Uuid::now_v7().simple());
            let admin = sqlx::PgPool::connect(&server).await.unwrap();
            sqlx::query(AssertSqlSafe(format!("CREATE DATABASE {name}")))
                .execute(&admin)
                .await
                .unwrap();
            let (base, _) = server.rsplit_once('/').unwrap();
            (format!("{base}/{name}"), Some((admin, name)))
        } else {
            let file = home.join("infinidysk.sqlite");
            (format!("sqlite:{}", file.display()), None)
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let boot = Boot {
            listen: addr,
            database_url: url.clone(),
            database_source: infinidysk::database::Source::Env,
            uid: 0,
            gid: 0,
            trace_minutes: 0,
            metrics_path: home.join("metrics.sqlite"),
            log_dir: home.join("logs"),
            home: home.join("config"),
            config_dir: home.join("config"),
            ffprobe: "ffprobe".to_owned(),
            api_docs: false,
        };
        // A one-minute window half a day away, so no scheduled job takes the slot.
        let start = jiff::ZonedDateTime::now()
            .time()
            .wrapping_add(jiff::Span::new().hours(12));
        let end = start.wrapping_add(jiff::Span::new().minutes(1));
        let vars = [
            ("INFINIDYSK__AUTH__API_KEY", "adminkey".to_owned()),
            ("INFINIDYSK__MOUNT__FUSE", "false".to_owned()),
            (
                "INFINIDYSK__MOUNT__DIR",
                home.join("mnt").display().to_string(),
            ),
            (
                "INFINIDYSK__MAINTENANCE__WINDOW__START",
                start.strftime("%H:%M").to_string(),
            ),
            (
                "INFINIDYSK__MAINTENANCE__WINDOW__END",
                end.strftime("%H:%M").to_string(),
            ),
        ]
        .map(|(name, value)| (name.to_owned(), value));
        let cancel = CancellationToken::new();
        let server = tokio::spawn({
            let cancel = cancel.clone();
            async move { serve(listener, &boot, vars, cancel).await }
        });
        let http = reqwest::Client::new();
        // Its database is ready once it answers.
        for _ in 0..500 {
            let up = http.get(format!("http://{addr}/health")).send().await;
            if up.is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        Self {
            db: Db::connect(&url).await.unwrap(),
            root,
            addr,
            cancel,
            server,
            http,
            postgres,
        }
    }

    async fn stop(self) {
        self.db.close().await;
        self.cancel.cancel();
        self.server.await.unwrap().unwrap();
        if let Some((admin, name)) = self.postgres {
            sqlx::query(AssertSqlSafe(format!("DROP DATABASE {name} WITH (FORCE)")))
                .execute(&admin)
                .await
                .unwrap();
        }
    }

    async fn call(&self, method: &str, path: &str, body: Value) -> (u16, Value) {
        let url = format!("http://{}/api/v1/{path}", self.addr);
        let request = self.http.request(method.parse().unwrap(), url);
        let request = request.header("X-Api-Key", "adminkey").json(&body);
        let response = request.send().await.unwrap();
        let status = response.status().as_u16();
        (status, response.json().await.unwrap_or(Value::Null))
    }

    async fn settings(&self, change: impl FnOnce(&mut Value)) {
        let (_, view) = self.call("GET", "settings", Value::Null).await;
        let mut settings = view["settings"].clone();
        change(&mut settings);
        let (status, saved) = self.call("PUT", "settings", settings).await;
        assert_eq!(status, 200, "{saved}");
    }

    async fn job(&self) -> Option<Value> {
        let (_, view) = self.call("GET", "maintenance", Value::Null).await;
        let jobs = view["jobs"].as_array().unwrap();
        jobs.iter().find(|j| j["job"] == JOB).cloned()
    }

    /// Runs `path` of the job and returns the report with its files.
    async fn run(&self, path: &str, body: Value) -> Value {
        let (status, started) = self
            .call("POST", &format!("maintenance/{JOB}/{path}"), body)
            .await;
        assert_eq!(status, 200, "{started}");
        for _ in 0..500 {
            let (_, view) = self.call("GET", "maintenance", Value::Null).await;
            if view["running"].is_null() {
                let report = format!("maintenance/{JOB}/report");
                return self.call("GET", &report, Value::Null).await.1;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("the job did not end");
    }

    async fn exec(&self, sql: String) {
        let sql = AssertSqlSafe(sql);
        if let Some((admin, name)) = &self.postgres {
            let options = admin.connect_options().as_ref().clone().database(name);
            let pool = sqlx::PgPool::connect_with(options).await.unwrap();
            sqlx::raw_sql(sql).execute(&pool).await.unwrap();
            pool.close().await;
        } else {
            let file = self.root.path().join("infinidysk.sqlite");
            let pool = sqlx::SqlitePool::connect(&format!("sqlite:{}", file.display()))
                .await
                .unwrap();
            sqlx::raw_sql(sql).execute(&pool).await.unwrap();
            pool.close().await;
        }
    }

    /// Makes what the last run found look 21 hours older.
    async fn wait(&self) {
        self.exec(format!(
            "UPDATE torrent_files SET unused_at = unused_at - {}",
            21 * HOUR
        ))
        .await;
    }

    fn link(&self, name: &str, id: ItemId) {
        let root = self.root.path();
        let target = root.join("mnt").join(id.ids_path());
        std::os::unix::fs::symlink(target, root.join("lib/Show").join(name)).unwrap();
    }

    /// A finished torrent `n` of `paths` in `/content/tv/<folder>`, taken off its client's
    /// list three days ago when `detached`. A path `a>b` is `a` in the torrent and was
    /// published as `b`.
    async fn torrent(&self, n: u8, folder: &str, paths: &[&str], detached: bool) -> Torrent {
        let db = &self.db;
        let tv = if let Some(tv) = db.item_by_path("/content/tv").await.unwrap() {
            tv
        } else {
            let content = db.item(ItemId::CONTENT).await.unwrap().unwrap();
            let tv = Item::child(&content, "tv", ItemKind::Directory).unwrap();
            db.insert(std::slice::from_ref(&tv), &[]).await.unwrap();
            tv
        };
        let at = now_ms() - 72 * HOUR;
        let hash = InfoHash([n; 20]);
        let new = NewTorrentJob {
            id: JobId::new(),
            created_at: at,
            origin: TorrentOrigin::Client,
            client: Some(CLIENT),
            arr_instance: None,
            info_hash: hash,
            account: ACCOUNT,
            downloads: false,
            category: "tv",
            name: folder,
            selection: None,
            total_bytes: 10,
            source: b"",
        };
        let TorrentSubmission::Created(job) = db.submit_torrent(&new).await.unwrap() else {
            panic!("not created")
        };
        let step = TorrentStep {
            manifest: Some(b"layout"),
            ..TorrentStep::to(TorrentWork::Verifying)
        };
        let stamp = db.advance_torrent(&job.stamp(), &step, at).await.unwrap();
        let dir = Item::child(&tv, folder, ItemKind::Directory).unwrap();
        let reserved = db
            .reserve_torrent_folder(&stamp.unwrap(), &dir, b"", at)
            .await
            .unwrap();
        let Reserved::Done(stamp) = reserved else {
            panic!("not reserved")
        };
        let (mut items, mut files) = (vec![dir.clone()], Vec::new());
        for (i, path) in paths.iter().enumerate() {
            let (source, name) = path.split_once('>').unwrap_or((path, path));
            let mut item = Item::child(&dir, name, ItemKind::TorrentFile).unwrap();
            item.size = Some(10);
            files.push(PublishedFile {
                item: item.id,
                index: u32::try_from(i).ok(),
                path: format!("{folder}/{source}"),
                info_hash: hash,
                remote_id: n.to_string(),
                remote_file_id: i.to_string(),
                proof: None,
            });
            items.push(item);
        }
        let output = TorrentOutput {
            items: &items,
            files: &files,
            handoffs: &[],
            storage: "/mnt/tv/pack",
        };
        assert!(db.publish_torrent(&stamp, &output, at).await.unwrap());
        assert!(db.finish_torrent(&stamp, at).await.unwrap());
        if detached {
            let gone = db.detach_torrents(CLIENT, &[job.id], at).await.unwrap();
            assert_eq!(gone.len(), 1);
        }
        Torrent {
            hash: hash.to_string(),
            files: files.iter().map(|f| f.item).collect(),
        }
    }

    async fn handoff(&self, id: ItemId) -> HandoffState {
        self.db.torrent_file(id).await.unwrap().unwrap().handoff
    }

    async fn exists(&self, id: ItemId) -> bool {
        self.db.item(id).await.unwrap().is_some()
    }

    /// Arr `arr` imports `id`, and lets it go again unless it `keeps` it.
    async fn owned(&self, arr: Uuid, id: ItemId, keeps: bool) {
        let path = format!("/tv/Show/{id:?}.mkv");
        self.db
            .record_owner(arr, id, None, &path, None)
            .await
            .unwrap();
        if !keeps {
            self.release(arr, id).await;
        }
    }

    async fn release(&self, arr: Uuid, id: ItemId) {
        let owners = self.db.owners(arr).await.unwrap();
        let owner = owners.iter().find(|o| o.item == id).unwrap();
        self.db.forget_owner(arr, owner).await.unwrap();
    }
}

struct Torrent {
    hash: String,
    files: Vec<ItemId>,
}

fn paths(report: &Value) -> Vec<&str> {
    let files = report["files"].as_array().unwrap();
    files.iter().map(|f| f["path"].as_str().unwrap()).collect()
}

fn warnings(report: &Value) -> String {
    report["report"]["warnings"].to_string()
}

#[tokio::test]
async fn only_what_nobody_needs_goes_and_only_with_the_whole_library_in_view() {
    for install in Install::all().await {
        assert!(install.job().await.is_none(), "no torrent, no job");
        let (first, second) = (Uuid::now_v7(), Uuid::now_v7());
        let (state, sonarr) = sonarr().await;
        let names = ["both.mkv", "linked.mkv", "gone.mkv", "held.mkv"];
        let pack = install.torrent(1, "pack", &names, true).await;
        let [both, linked, gone, held] = pack.files[..] else {
            panic!("four files")
        };
        let offered = install.torrent(2, "offered", &["a.mkv"], false).await;
        // A Usenet file nothing uses is no business of this job.
        let content = install.db.item_by_path("/content").await.unwrap().unwrap();
        let mut usenet = Item::child(&content, "usenet.mkv", ItemKind::NzbFile).unwrap();
        usenet.created_at = 1;
        install
            .db
            .insert(std::slice::from_ref(&usenet), &[])
            .await
            .unwrap();
        for id in [linked, gone, held] {
            install.owned(first, id, false).await;
        }
        install.owned(first, both, true).await;
        install.owned(second, both, true).await;
        install.owned(first, offered.files[0], false).await;
        let owner = ArrOwner {
            item: held,
            file_id: None,
            path: "/tv/Show/held.mkv".to_owned(),
            remap_pending: false,
        };
        let why = Superseded {
            kind: "episode",
            media: &[1],
            reason: HELD_FOR_UPGRADE,
            at: 1,
        };
        let hold = install.db.hold_before(first, &owner, None, &why).await;
        assert!(hold.unwrap().is_some());

        // In history they stay, whatever else let them go.
        let run = async || install.run("run", json!({})).await;
        let report = run().await;
        assert_eq!(report["report"]["checked"], 5, "{report}");
        assert_eq!(report["report"]["unlinked"], 0, "{report}");
        install
            .db
            .prune_torrents(Some(i64::MAX), i64::MAX)
            .await
            .unwrap();

        // No library folder is set: nothing goes, and the report says why.
        let report = run().await;
        assert_eq!(report["report"]["outcome"], "finished", "{report}");
        assert_eq!(report["report"]["deferred"], 0, "time does not help them");
        assert!(warnings(&report).contains("Set your library folders"));
        // One is set, but an Arr keeps files somewhere else.
        let lib = install.root.path().join("lib");
        let set = async |arr_path: &str| {
            install
                .settings(|s| {
                    s["imports"]["library_dirs"] = json!([{ "path": lib, "arr_path": arr_path }]);
                    s["arr_instances"] = json!([{ "id": first, "name": "series",
                        "profile": "sonarr", "url": format!("http://{sonarr}"), "api_key": "k" }]);
                })
                .await;
        };
        for n in 0..5 {
            install.link(&format!("other-{n}.mkv"), ItemId::new());
        }
        set("/elsewhere").await;
        let report = run().await;
        assert!(warnings(&report).contains("root folder /tv"), "{report}");
        assert_eq!(report["report"]["removed"], 0);
        set("/tv").await;
        state.lock().unwrap().down = true;
        let report = run().await;
        assert!(warnings(&report).contains("did not answer"), "{report}");
        state.lock().unwrap().down = false;

        // The whole library is in view, for the first time.
        install.link("linked.mkv", linked);
        let report = run().await;
        assert_eq!(paths(&report), ["/content/tv/pack/gone.mkv"], "{report}");
        assert_eq!(report["report"]["removed"], 0, "it was seen unused once");
        assert_eq!(run().await["report"]["removed"], 0, "twice, but at once");
        install.wait().await;
        // A link that came back in between keeps it, and the wait starts over.
        install.link("back.mkv", gone);
        assert_eq!(paths(&run().await), Vec::<&str>::new());
        fs::remove_file(lib.join("Show/back.mkv")).unwrap();
        assert_eq!(run().await["report"]["removed"], 0);
        install.wait().await;
        // Part of the library the last run saw is out of view, or nobody knows what it saw.
        // Then a person has to look, and the wait starts over.
        let shown = lib.display();
        for (before, why) in [
            (
                r#"{"kept":1,"links":{"/gone":9}}"#.to_owned(),
                "/gone was removed",
            ),
            (
                format!(r#"{{"kept":1,"links":{{"{shown}":99}}}}"#),
                "of the 99 links",
            ),
            ("not json".to_owned(), "could not be read"),
        ] {
            let key = "maintenance.torrent_baseline";
            install
                .db
                .write_config(&[(key, &before)], &[])
                .await
                .unwrap();
            let report = run().await;
            assert_eq!(report["report"]["outcome"], "held", "{report}");
            assert_eq!(report["report"]["deferred"], 1, "{report}");
            let reason = report["report"]["reason"].as_str().unwrap();
            assert!(reason.contains(why), "{reason}");
            let at = report["report"]["at_ms"].clone();
            let confirm = json!({ "at_ms": at });
            let report = install.run("report/confirm", confirm).await;
            assert_eq!(report["report"]["removed"], 0, "{report}");
            install.wait().await;
        }
        let report = run().await;
        assert_eq!(report["report"]["removed"], 1, "{report}");
        assert!(!install.exists(gone).await);
        assert_eq!(install.db.retired_hosted_items().await.unwrap(), [gone]);
        for kept in [both, linked, held, offered.files[0], usenet.id] {
            assert!(install.exists(kept).await);
        }

        // One of the two Arrs lets it go: the other one still has it.
        install.release(first, both).await;
        run().await;
        install.wait().await;
        assert_eq!(run().await["report"]["removed"], 0);
        assert_eq!(install.handoff(both).await, HandoffState::Imported);
        install.release(second, both).await;
        run().await;
        install.wait().await;
        assert_eq!(run().await["report"]["removed"], 1);
        assert!(!install.exists(both).await && install.exists(held).await);
        install.stop().await;
    }
}

#[tokio::test]
async fn an_import_is_given_up_only_when_the_arr_knows_nothing_of_it() {
    for install in Install::all().await {
        let arr = Uuid::now_v7();
        let (state, sonarr) = sonarr().await;
        let names = [
            "x-late.mkv>Late.mkv",
            "linked.mkv",
            "skipped.mkv",
            "library.mkv",
        ];
        let pack = install.torrent(1, "pack", &names, true).await;
        let [late, linked, skipped, library] = pack.files[..] else {
            panic!("four files")
        };
        let queued = install.torrent(2, "queued", &["a.mkv"], true).await;
        let offered = install.torrent(3, "offered", &["b.mkv"], false).await;
        let lib = install.root.path().join("lib");
        let set = async |arrs: Value| {
            install
                .settings(|s| {
                    s["imports"]["library_dirs"] = json!([{ "path": lib, "arr_path": "/tv" }]);
                    s["arr_instances"] = arrs;
                })
                .await;
        };
        for n in 0..5 {
            install.link(&format!("other-{n}.mkv"), ItemId::new());
        }
        install.link("linked.mkv", linked);
        let waiting = async || {
            let mut open = Vec::new();
            for id in [
                late,
                linked,
                skipped,
                library,
                queued.files[0],
                offered.files[0],
            ] {
                open.push(install.handoff(id).await == HandoffState::Pending);
            }
            open
        };
        let run = async |body| install.run("run", body).await;
        // The entry of the Arr that sent them was replaced by another one since.
        let replaced = install.db.set_torrent_arr(CLIENT, Uuid::now_v7()).await;
        assert_eq!(replaced.unwrap(), 3);
        set(json!([])).await;
        let report = run(json!({})).await;
        assert!(warnings(&report).contains("No enabled Arr"), "{report}");
        assert_eq!(waiting().await, [true; 6], "there is nobody to ask");
        {
            let mut state = state.lock().unwrap();
            state.queued = vec![queued.hash.clone()];
            // Its history names the STRM file of the published name.
            let (dropped, kept) = ("/strm/tv/pack/Late.strm", "/tv/Show/S01E01.strm");
            // Another download brought a file that has the name of a member.
            let other = "/tv/Show/Skipped.mkv";
            state.imported = vec![
                (pack.hash.clone(), dropped.into(), kept.into()),
                ("ff".repeat(20), "/mnt/other/x.mkv".into(), other.into()),
            ];
            // This one has no history any more.
            let library = "/tv/Show/Library.mkv";
            state.files = vec![kept.into(), other.into(), library.into()];
            state.down = true;
        }
        set(json!([{ "id": arr, "name": "series", "profile": "sonarr",
            "url": format!("http://{sonarr}"), "api_key": "k" }]))
        .await;
        run(json!({})).await;
        assert_eq!(waiting().await, [true; 6], "the Arr did not answer");
        state.lock().unwrap().down = false;
        let report = run(json!({ "dry_run": true })).await;
        assert!(
            warnings(&report).contains("1 file is still waiting"),
            "{report}"
        );
        assert_eq!(waiting().await, [true; 6], "a dry run changes nothing");
        run(json!({})).await;
        assert_eq!(waiting().await, [true, true, false, true, true, true]);
        assert_eq!(install.handoff(skipped).await, HandoffState::Unowned);

        // With nothing to remove a run still remembers the library, and what went out of view
        // until a person has seen it.
        let key = "maintenance.torrent_baseline";
        let links = async || {
            let config = install.db.config().await.unwrap();
            let (_, value) = config.into_iter().find(|(k, _)| k == key).unwrap();
            serde_json::from_str::<Value>(&value).unwrap()["links"].clone()
        };
        let folder = lib.display().to_string();
        assert_eq!(links().await, json!({ &folder: 6 }));
        let before = json!({ "kept": 1, "links": { "/gone": 9, &folder: 7 } }).to_string();
        install
            .db
            .write_config(&[(key, &before)], &[])
            .await
            .unwrap();
        run(json!({})).await;
        assert_eq!(links().await, json!({ "/gone": 9, &folder: 6 }));
        let before = json!({ "kept": 1, "links": { &folder: 6 } }).to_string();
        install
            .db
            .write_config(&[(key, &before)], &[])
            .await
            .unwrap();

        // No Arr ever had it, so it goes only when a person says so.
        install
            .db
            .prune_torrents(Some(i64::MAX), i64::MAX)
            .await
            .unwrap();
        let confirm = async |report: &Value| {
            let at = report["report"]["at_ms"].clone();
            install.run("report/confirm", json!({ "at_ms": at })).await
        };
        let report = run(json!({ "dry_run": true })).await;
        assert_eq!(paths(&report), ["/content/tv/pack/skipped.mkv"]);
        assert_eq!(report["report"]["deferred"], 1, "{report}");
        assert!(
            warnings(&report).contains("needs another review"),
            "{report}"
        );
        run(json!({})).await;
        install.wait().await;
        let report = run(json!({})).await;
        assert_eq!(report["report"]["removed"], 0, "{report}");
        assert_eq!(report["report"]["deferred"], 0, "it waits for a person");
        assert!(warnings(&report).contains("No Arr ever had 1"), "{report}");
        // What the review deletes at once is what the dry run says it does.
        let report = run(json!({ "dry_run": true })).await;
        assert_eq!(report["report"]["unlinked"], 1);
        assert_eq!(report["report"]["deferred"], 0, "{report}");
        let report = confirm(&report).await;
        assert_eq!(report["report"]["removed"], 1, "{report}");
        assert!(!install.exists(skipped).await);

        // An import counts only while the Arr still has the file.
        state.lock().unwrap().files.clear();
        run(json!({})).await;
        assert_eq!(install.handoff(late).await, HandoffState::Unowned);
        assert_eq!(install.handoff(library).await, HandoffState::Unowned);

        // A late import takes a file back that was given up.
        install.owned(arr, late, true).await;
        assert_eq!(install.handoff(late).await, HandoffState::Imported);
        install.stop().await;
    }
}

/// `HolyArrs` never says which torrent a file came from. So its queue, the files it lists and
/// the links in its library each keep a file, and only with its whole library in view.
#[tokio::test]
async fn an_arr_known_by_its_links_keeps_what_it_may_still_import() {
    for install in Install::all().await {
        let (state, holy) = sonarr().await;
        let names = ["linked.mkv", "listed.mkv", "skipped.mkv"];
        let pack = install.torrent(1, "pack", &names, true).await;
        let queued = install.torrent(2, "queued", &["a.mkv"], true).await;
        let lib = install.root.path().join("lib");
        for n in 0..5 {
            install.link(&format!("other-{n}.mkv"), ItemId::new());
        }
        install.link("linked.mkv", pack.files[0]);
        {
            let mut state = state.lock().unwrap();
            state.queued = vec![queued.hash.clone()];
            state.files = vec!["/tv/Show/linked.mkv".into(), "/tv/Show/Listed.mkv".into()];
        }
        let run = async |arr_path: &str| {
            install
                .settings(|s| {
                    s["imports"]["library_dirs"] = json!([{ "path": lib, "arr_path": arr_path }]);
                    s["arr_instances"] = json!([{ "id": Uuid::from_u128(9), "name": "shows",
                        "profile": "holyarrs", "url": format!("http://{holy}/sonarr"),
                        "api_key": "k" }]);
                })
                .await;
            install.run("run", json!({})).await
        };
        // Its own look at the library can take the linked one at any time.
        let given_up = async || {
            let mut given_up = Vec::new();
            for id in pack.files.iter().chain(&queued.files) {
                given_up.push(install.handoff(*id).await == HandoffState::Unowned);
            }
            given_up
        };
        let report = run("/elsewhere").await;
        assert!(warnings(&report).contains("root folder /tv"), "{report}");
        assert_eq!(given_up().await, [false; 4]);
        let report = run("/tv").await;
        assert_eq!(warnings(&report), "[]", "{report}");
        assert_eq!(given_up().await, [false, false, true, false]);
        install.stop().await;
    }
}

/// Part of a library goes out of view, and what a run does meanwhile hides that from none of
/// the next ones.
#[tokio::test]
async fn a_folder_out_of_view_is_missed_until_a_person_has_seen_it() {
    for install in Install::all().await {
        let arr = Uuid::now_v7();
        let (_, sonarr) = sonarr().await;
        let names: Vec<String> = (0..9).map(|n| format!("{n}.mkv")).collect();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        let movies = install.torrent(1, "movies", &names, true).await;
        // Enough others that a client still has, so that nine files are no large share.
        let rest: Vec<String> = (0..30).map(|n| format!("{n}.mkv")).collect();
        let rest: Vec<&str> = rest.iter().map(String::as_str).collect();
        install.torrent(2, "rest", &rest, false).await;
        let extra = install
            .torrent(3, "extra", &["gone.mkv", "used.mkv"], true)
            .await;
        let [gone, used] = extra.files[..] else {
            panic!("two files")
        };
        for id in movies.files.iter().chain(&extra.files) {
            install.owned(arr, *id, false).await;
        }
        install
            .db
            .prune_torrents(Some(i64::MAX), i64::MAX)
            .await
            .unwrap();
        let root = install.root.path();
        let (tv, films, away) = (root.join("lib"), root.join("films"), root.join("away"));
        fs::create_dir_all(films.join("a")).unwrap();
        for n in 0..8 {
            install.link(&format!("other-{n}.mkv"), ItemId::new());
        }
        install.link("used.mkv", used);
        // Nine links in one folder of the films, and one beside it.
        for id in &movies.files {
            let name = format!("a/{}.mkv", id.0);
            std::os::unix::fs::symlink(root.join("mnt").join(id.ids_path()), films.join(name))
                .unwrap();
        }
        let other = root.join("mnt").join(ItemId::new().ids_path());
        std::os::unix::fs::symlink(other, films.join("beside.mkv")).unwrap();
        install
            .settings(|s| {
                s["imports"]["library_dirs"] = json!([
                    { "path": tv, "arr_path": "/tv" }, { "path": films, "arr_path": "/films" },
                ]);
                s["arr_instances"] = json!([{ "id": arr, "name": "series", "profile": "sonarr",
                    "url": format!("http://{sonarr}"), "api_key": "k" }]);
            })
            .await;
        let run = async |path, body| install.run(path, body).await;
        let films_kept = async || {
            for id in &movies.files {
                assert!(install.exists(*id).await);
            }
        };
        // The whole library, with one file that nothing uses.
        let report = run("run", json!({})).await;
        assert_eq!(paths(&report), ["/content/tv/extra/gone.mkv"], "{report}");
        let dry = run("run", json!({ "dry_run": true })).await;
        assert_eq!(dry["report"]["outcome"], "finished", "{dry}");

        // The films go out of view between a dry run and its confirmation.
        fs::rename(films.join("a"), &away).unwrap();
        let confirm = async |report: &Value| {
            let at = report["report"]["at_ms"].clone();
            run("report/confirm", json!({ "at_ms": at })).await
        };
        confirm(&dry).await;
        for _ in 0..3 {
            install.wait().await;
            let report = run("run", json!({})).await;
            assert_eq!(report["report"]["outcome"], "held", "{report}");
            let reason = report["report"]["reason"].as_str().unwrap();
            assert!(reason.contains("1 of the 10 links"), "{reason}");
        }
        films_kept().await;

        // They come back, and go again while the only released file is a linked one.
        fs::rename(&away, films.join("a")).unwrap();
        install.db.delete_item(gone).await.unwrap();
        let report = run("run", json!({})).await;
        assert_eq!(report["report"]["outcome"], "finished", "{report}");
        assert_eq!(paths(&report), Vec::<&str>::new());
        for id in &movies.files {
            install.owned(arr, *id, true).await;
        }
        fs::rename(films.join("a"), &away).unwrap();
        let report = run("run", json!({})).await;
        assert_eq!(report["report"]["outcome"], "finished", "{report}");
        for id in &movies.files {
            install.release(arr, *id).await;
        }
        let report = run("run", json!({})).await;
        assert_eq!(report["report"]["outcome"], "held", "{report}");
        films_kept().await;

        // A person confirms the report that names the folder: now they know.
        confirm(&report).await;
        install.wait().await;
        let report = run("run", json!({})).await;
        assert_eq!(report["report"]["removed"], 9, "{report}");
        assert!(install.exists(used).await);
        install.stop().await;
    }
}
