//! An Arr with a new or restored database numbers its files anew, and paths are used again.
//! None of that may cost a file that its library still links to.

use std::fs;
use std::os::unix::fs::symlink;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::Uri;
use axum::{Json, Router};
use infinidysk_arr::{Arr, Profile};
use infinidysk_core::{ItemId, ItemKind, JobId};
use infinidysk_db::{Db, HealthStatus, HistoryEntry, Item, JobStatus};
use infinidysk_nntp::Client;
use infinidysk_queue::Queue;
use infinidysk_stream::Budget;
use infinidysk_vfs::Vfs;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::{RwLock, watch};
use tokio::time::{advance, pause, resume, timeout};
use uuid::Uuid;

use super::sportarr::download;
use crate::arr::{ArrBinding, DiscoveredClient, Discovery, Probes};
use crate::config::{ConfigStore, LibraryDir, Settings};
use crate::handoff::Writer;

/// The files the simulated Arr lists, by id and path.
type Listed = Arc<Mutex<Vec<(i64, &'static str)>>>;

struct Rig {
    db: Db,
    discovery: Arc<Discovery>,
    arr: Arr,
    listed: Listed,
    category: Item,
    dir: tempfile::TempDir,
}

async fn radarr(listed: Listed) -> Arr {
    let api = Router::new().fallback(move |uri: Uri| {
        let files: Vec<Value> = listed
            .lock()
            .unwrap()
            .iter()
            .map(|(id, path)| json!({ "id": id, "path": path }))
            .collect();
        async move {
            Json(match uri.path() {
                "/api/v3/system/status" => json!({ "appName": "Radarr", "version": "5.0" }),
                "/api/v3/movie" => json!([{ "id": 1 }]),
                "/api/v3/moviefile" => files.into(),
                "/api/v3/history" => json!({ "records": [] }),
                _ => json!([]),
            })
        }
    });
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, api).await.unwrap() });
    Arr {
        id: Uuid::now_v7(),
        name: "movies".to_owned(),
        profile: Profile::Radarr,
        url,
        api_key: "placeholder-arr".to_owned(),
    }
}

impl Rig {
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::connect("sqlite::memory:").await.unwrap();
        let content = db.item(ItemId::CONTENT).await.unwrap().unwrap();
        let category = Item::child(&content, "films", ItemKind::Directory).unwrap();
        db.import_items(&[(category.clone(), HealthStatus::default())], &[])
            .await
            .unwrap();
        let cache = dir.path().join("cache").display().to_string();
        let mut store = ConfigStore::load_in(db.clone(), [], cache).await.unwrap();
        let mut settings = store.settings().clone();
        settings.mount.dir = "/mnt/test".into();
        // The shows are another Arr's.
        settings.imports.library_dirs = ["movies", "shows"]
            .map(|name| {
                let path = dir.path().join(name);
                fs::create_dir(&path).unwrap();
                LibraryDir {
                    path: path.display().to_string(),
                    arr_path: format!("/{name}"),
                }
            })
            .into();
        fs::write(dir.path().join("shows/a.mkv"), []).unwrap();
        store.save(settings).await.unwrap();
        let queue = Arc::new(Queue::new(db.clone(), Arc::new(Client::new([]))));
        let config = Arc::new(RwLock::new(store));
        let discovery = Discovery::new(config, Arc::new(Probes::default()), queue).unwrap();
        let discovery = Arc::new(discovery);
        let listed = Listed::default();
        let arr = radarr(Arc::clone(&listed)).await;
        assert!(discovery.discover(std::slice::from_ref(&arr)).await);
        Self {
            db,
            discovery,
            arr,
            listed,
            category,
            dir,
        }
    }

    /// Where the library file that the Arr has at `path` is here.
    fn local(&self, path: &str) -> PathBuf {
        self.dir.path().join(path.trim_start_matches('/'))
    }

    fn link(&self, item: &Item, path: &str) {
        let target = format!("/mnt/test/{}", item.id.ids_path());
        symlink(target, self.local(path)).unwrap();
    }

    fn list(&self, files: &[(i64, &'static str)]) {
        *self.listed.lock().unwrap() = files.to_vec();
    }

    /// A download the Arr imported to `path` as its file `id`.
    async fn imported(&self, name: &str, id: i64, path: &str) -> Item {
        let (item, job) = download(&self.db, &self.category, name).await;
        self.db
            .record_owner(self.arr.id, item.id, Some(id), path, Some(job))
            .await
            .unwrap();
        self.link(&item, path);
        item
    }

    async fn deliver(&self, body: Value) {
        let body = body.to_string();
        let applied = self.discovery.apply(&self.db, &self.arr, body.as_bytes());
        assert!(applied.await.is_ok());
    }

    async fn delete(&self, reason: &str, id: i64, path: &str) {
        self.deliver(json!({
            "eventType": "MovieFileDelete", "deleteReason": reason,
            "movieFile": { "id": id, "path": path },
        }))
        .await;
    }

    /// Whether the daily look went through.
    async fn reconcile(&self) -> bool {
        let failed = self.discovery.reconcile(vec![self.arr.clone()]).await;
        failed.is_empty()
    }

    async fn exists(&self, item: &Item) -> bool {
        self.db.item(item.id).await.unwrap().is_some()
    }

    /// The file id and path recorded for `item`.
    async fn record(&self, item: &Item) -> (Option<i64>, String) {
        let (_, owner) = self.db.item_owners(item.id).await.unwrap().remove(0);
        (owner.file_id, owner.path)
    }
}

fn at(id: i64, path: &str) -> (Option<i64>, String) {
    (Some(id), path.to_owned())
}

/// The Arr was restored: what we know as file 8 is its file 5 now, which we know another by.
#[tokio::test]
async fn an_event_takes_only_the_file_that_its_id_and_path_name() {
    let rig = Rig::new().await;
    let first = rig.imported("1", 5, "/movies/a.mkv").await;
    let second = rig.imported("2", 8, "/movies/b.mkv").await;

    rig.deliver(json!({
        "eventType": "Rename", "renamedMovieFiles": [
            { "id": 5, "path": "/movies/c.mkv", "previousPath": "/movies/b.mkv" },
        ],
    }))
    .await;
    assert_eq!(rig.record(&first).await, at(5, "/movies/a.mkv"));
    assert_eq!(rig.record(&second).await, at(8, "/movies/b.mkv"));
    for reason in ["upgrade", "manual"] {
        rig.delete(reason, 5, "/movies/c.mkv").await;
    }
    assert!(rig.exists(&first).await);
    assert!(rig.exists(&second).await);

    // An ordinary delete and an ordinary upgrade take the old file at once.
    rig.delete("manual", 5, "/movies/a.mkv").await;
    assert!(!rig.exists(&first).await);
    assert!(rig.exists(&second).await);
    rig.delete("upgrade", 8, "/movies/b.mkv").await;
    assert!(!rig.exists(&second).await);
}

/// Radarr names what an import replaced by the path alone. The new file can have the same.
#[tokio::test]
async fn a_repeated_import_keeps_the_file_it_brought() {
    let rig = Rig::new().await;
    let old = rig.imported("1", 1, "/movies/a.mkv").await;
    let (new, job): (Item, JobId) = download(&rig.db, &rig.category, "2").await;
    rig.delete("upgrade", 1, "/movies/a.mkv").await;
    assert!(!rig.exists(&old).await);
    for _ in 0..2 {
        rig.deliver(json!({
            "eventType": "Download", "downloadId": job.to_string(),
            "movieFile": {
                "id": 2, "path": "/movies/a.mkv", "sourcePath": "/downloads/films/2/a.mkv",
            },
            "deletedFiles": [{ "path": "/movies/a.mkv" }],
        }))
        .await;
        assert!(rig.exists(&new).await);
        assert_eq!(rig.record(&new).await, at(2, "/movies/a.mkv"));
    }
}

/// A movie was taken out of the Arr with its file left, and added again: a new path, and an id
/// that we know another file by. Only its library link tells that it is the same file.
#[tokio::test]
async fn the_daily_look_deletes_nothing_that_a_library_link_leads_to() {
    let rig = Rig::new().await;
    let moved = rig.imported("1", 5, "/movies/a.mkv").await;
    let other = rig.imported("2", 8, "/movies/b.mkv").await;
    // Enough files that one missing file needs no confirmation.
    for n in 100..120 {
        let (item, job) = download(&rig.db, &rig.category, &n.to_string()).await;
        rig.db
            .record_owner(rig.arr.id, item.id, Some(n), "/movies/rest.mkv", Some(job))
            .await
            .unwrap();
    }
    let rest = (100, "/movies/rest.mkv");
    fs::write(rig.local(rest.1), []).unwrap();
    rig.list(&[(8, "/movies/new/a.mkv"), (9, "/movies/b.mkv"), rest]);
    fs::remove_file(rig.local("/movies/a.mkv")).unwrap();

    // The new place cannot be read (`ENOTDIR`, also as root), and then nothing is there.
    fs::write(rig.local("/movies/new"), []).unwrap();
    assert!(!rig.reconcile().await);
    assert!(rig.exists(&moved).await);
    fs::remove_file(rig.local("/movies/new")).unwrap();
    fs::create_dir(rig.local("/movies/new")).unwrap();
    assert!(!rig.reconcile().await);
    assert!(rig.exists(&moved).await);

    rig.link(&moved, "/movies/new/a.mkv");
    assert!(rig.reconcile().await);
    assert_eq!(rig.record(&moved).await, at(8, "/movies/new/a.mkv"));
    assert_eq!(rig.record(&other).await, at(9, "/movies/b.mkv"));

    // Taken out of the Arr with its file left, it stays as long as that does. Neither that
    // another Arr's folder is empty nor a file of another download client matters.
    fs::remove_file(rig.local("/shows/a.mkv")).unwrap();
    fs::write(rig.local("/movies/other.mkv"), []).unwrap();
    rig.list(&[(9, "/movies/b.mkv"), rest, (10, "/movies/other.mkv")]);
    assert!(rig.reconcile().await);
    assert!(rig.exists(&moved).await);

    // What the Arr and its library no longer have goes.
    fs::remove_file(rig.local("/movies/new/a.mkv")).unwrap();
    assert!(rig.reconcile().await);
    assert!(!rig.exists(&moved).await);
    assert!(rig.exists(&other).await);
}

/// Too many files are gone at once, so a person is asked. Two are back by the time they answer,
/// one of them where the Arr does not list it.
#[tokio::test]
async fn a_confirmed_loss_spares_what_a_library_link_leads_to() {
    let rig = Rig::new().await;
    let back = rig.imported("1", 5, "/movies/a.mkv").await;
    let gone = rig.imported("2", 6, "/shows/b.mkv").await;
    rig.imported("3", 7, "/movies/c.mkv").await;
    let left = rig.imported("4", 9, "/movies/e.mkv").await;
    rig.list(&[(7, "/movies/c.mkv")]);
    for path in ["/movies/a.mkv", "/shows/b.mkv", "/movies/e.mkv"] {
        fs::remove_file(rig.local(path)).unwrap();
    }
    assert!(rig.reconcile().await);
    let held = rig.discovery.held().await.remove(0);
    assert_eq!(held.files.len(), 3);

    rig.link(&left, "/movies/e.mkv");
    rig.link(&back, "/movies/d.mkv");
    rig.list(&[(7, "/movies/c.mkv"), (8, "/movies/d.mkv")]);
    // An empty library folder can be a disk that is not there, so the question stays open.
    let confirm = async || rig.discovery.confirm_held(rig.arr.id, held.at_ms).await;
    let other = rig.local("/shows/a.mkv");
    fs::remove_file(&other).unwrap();
    let unreadable = "a file of its library cannot be read here";
    assert_eq!(confirm().await, Err(unreadable.to_owned()));
    fs::write(&other, []).unwrap();
    assert_eq!(confirm().await, Ok(Some(1)));
    assert_eq!(rig.record(&back).await, at(8, "/movies/d.mkv"));
    assert!(rig.exists(&left).await);
    assert!(!rig.exists(&gone).await);
}

/// A repair that is published waits for the write permits that are out, and everything else then
/// waits for the repair. So nobody keeps one for as long as an Arr takes to answer.
#[tokio::test]
async fn an_arr_that_does_not_answer_holds_up_no_other_writes() {
    let rig = Rig::new().await;
    rig.imported("1", 5, "/movies/a.mkv").await;
    let silent = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let arr = Arr {
        url: format!("http://{}", silent.local_addr().unwrap()),
        ..rig.arr.clone()
    };
    // Takes the next request, and hangs up once a pause got its turn.
    let asked = async |by: &str| {
        let request = timeout(Duration::from_secs(20), silent.accept()).await;
        let request = request.expect(by).unwrap();
        let paused = timeout(Duration::from_secs(5), rig.db.pause_writes());
        assert!(paused.await.is_ok(), "{by}");
        drop(request);
    };

    let client = Arc::new(Client::new([]));
    let vfs = Vfs::new(rig.db.clone(), client, Budget::new(1), 0, "/mnt/test");
    let handoff = Writer::new(Arc::new(vfs), (0, 0), &Settings::default());
    let (_days, days) = watch::channel(None);
    let (_arrs, arrs) = watch::channel(vec![arr.clone()]);
    let checks = tokio::spawn(crate::cleanup::run(
        rig.db.clone(),
        days,
        Arc::clone(&rig.discovery),
        arrs,
        Arc::new(handoff),
    ));
    asked("the daily check").await;
    rig.discovery.request_reconcile(arr.id);
    asked("a requested check").await;
    pause();
    advance(Duration::from_hours(1)).await;
    resume();
    asked("the retry").await;
    checks.abort();

    let finished = HistoryEntry {
        id: JobId::new(),
        created_at: 1,
        file_name: "1.nzb".to_owned(),
        job_name: "1".to_owned(),
        category: "films".to_owned(),
        status: JobStatus::Completed,
        total_bytes: 1,
        download_seconds: 1,
        fail_message: None,
        download_dir: None,
        nzb_blob: None,
        storage: None,
    };
    rig.db.add_history(&finished, &[], &[]).await.unwrap();
    if let Some(known) = rig.discovery.lock().get_mut(&arr.id) {
        known.arr = arr;
        known.clients = vec![DiscoveredClient {
            name: "sab".to_owned(),
            categories: vec![("films".to_owned(), &[][..])],
            uncategorized: false,
            binding: ArrBinding::Verified,
        }];
    }
    tokio::join!(rig.discovery.refresh(&rig.db), asked("a refresh"));
}
