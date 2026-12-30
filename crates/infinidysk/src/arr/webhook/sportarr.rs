//! Sportarr sends paths without file ids. Exercise the real webhook and native
//! league listing against the same library, including an upgrade at a reused path.

use std::collections::HashMap;
use std::fmt::Display;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use axum::extract::Query;
use axum::routing::get;
use axum::{Json, Router};
use infinidysk_arr::{Arr, Profile};
use infinidysk_core::{ItemId, ItemKind, JobId};
use infinidysk_db::{Db, HealthStatus, Item};
use infinidysk_nntp::Client;
use infinidysk_queue::Queue;
use serde_json::json;
use tokio::sync::RwLock;
use uuid::Uuid;

use crate::arr::{Discovery, Probes};
use crate::config::{ConfigStore, LibraryDir, Settings};

struct Library(PathBuf);

impl Drop for Library {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

async fn sportarr(truncate: Arc<AtomicBool>) -> Arr {
    let api = Router::new()
        .route("/api/v3/system/status", get(|| async { Json(json!({"sportarrVersion":"4.1.13"})) }))
        .route("/api/leagues", get(|| async { Json(json!([{"id":11},{"id":12}])) }))
        .route("/api/leagues/11/events", get(|| async {
            Json(json!({"page":1,"pageSize":1000,"totalPages":0,"totalRecords":0,"records":[]}))
        }))
        .route("/api/leagues/12/events", get(move |Query(q): Query<HashMap<String, String>>| async move {
            assert_eq!(q["showAll"], "true");
            assert_eq!(q["includeMissing"], "true");
            assert_eq!(q["pageSize"], "1000");
            let page: usize = q["page"].parse().unwrap();
            let records = match page {
                1 => json!([{"files":[
                    {"id":6,"filePath":"/data/blocked/a.mkv"},
                    {"id":7,"filePath":"/data/a.mkv","exists":false}
                ]}]),
                2 if truncate.load(Ordering::Relaxed) => json!([]),
                2 => json!([{"files":[{"id":8,"filePath":"/data/b.strm"}]}]),
                _ => panic!("unexpected page"),
            };
            Json(json!({"page":page,"pageSize":1,"totalPages":2,"totalRecords":2,"records":records}))
        }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, api).await.unwrap() });
    Arr {
        id: Uuid::now_v7(),
        name: "sports".into(),
        profile: Profile::Sportarr,
        url: format!("http://{addr}"),
        api_key: "test".into(),
    }
}

pub(super) async fn download(db: &Db, parent: &Item, name: &str) -> (Item, JobId) {
    let dir = Item::child(parent, name, ItemKind::Directory).unwrap();
    let file = Item::child(&dir, "a.mkv", ItemKind::NzbFile).unwrap();
    db.import_items(
        &[
            (dir.clone(), HealthStatus::default()),
            (file.clone(), HealthStatus::default()),
        ],
        &[],
    )
    .await
    .unwrap();
    let job = JobId(Uuid::now_v7());
    db.stamp_jobs(&[(dir.path, job)]).await.unwrap();
    (file, job)
}

async fn deliver(discovery: &Discovery, arr: &Arr, download_id: impl Display) {
    let body = json!({"eventType":"Download", "downloadId":download_id.to_string(),
        "episodeFile":{"path":"/data/a.mkv"}, "deletedFiles":[{"path":"/data/a.mkv"}]});
    assert!(
        discovery
            .apply(discovery.queue.db(), arr, body.to_string().as_bytes())
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn sportarr_imports_follow_links_without_releasing_items() {
    let lib = Library(std::env::temp_dir().join(format!("sports-{}", ItemId::new())));
    fs::create_dir(&lib.0).unwrap();
    let db = Db::connect("sqlite::memory:").await.unwrap();
    let content = db.item(ItemId::CONTENT).await.unwrap().unwrap();
    let category = Item::child(&content, "sports", ItemKind::Directory).unwrap();
    db.import_items(&[(category.clone(), HealthStatus::default())], &[])
        .await
        .unwrap();
    let (first, job) = download(&db, &category, "1").await;
    let (next, replacement) = download(&db, &category, "2").await;
    let (other, other_job) = download(&db, &category, "3").await;
    let (absent, absent_job) = download(&db, &category, "4").await;
    let mut store = ConfigStore::load_in(
        db.clone(),
        std::iter::empty(),
        lib.0.join("cache").display().to_string(),
    )
    .await
    .unwrap();
    let mut settings = Settings::default();
    settings.mount.dir = "/mnt/test".into();
    settings.imports.library_dirs = vec![LibraryDir {
        path: lib.0.display().to_string(),
        arr_path: "/data".into(),
    }];
    store.save(settings).await.unwrap();
    let queue = Arc::new(Queue::new(db.clone(), Arc::new(Client::new(Vec::new()))));
    let discovery = Discovery::new(
        Arc::new(RwLock::new(store)),
        Arc::new(Probes::default()),
        queue,
    )
    .unwrap();
    discovery.discovered.send_replace(true);
    let truncate = Arc::new(AtomicBool::new(true));
    let arr = sportarr(Arc::clone(&truncate)).await;
    let path = lib.0.join("a.mkv");
    symlink(format!("/mnt/test/{}", first.id.ids_path()), &path).unwrap();
    fs::write(
        lib.0.join("b.strm"),
        format!(
            "http://localhost/view/{}?downloadKey=k",
            other.id.ids_path()
        ),
    )
    .unwrap();

    deliver(&discovery, &arr, replacement).await;
    assert_eq!(db.owners(arr.id).await.unwrap().len(), 0);
    // ENOTDIR is deterministic even as root. The delivery must leave the FIFO
    // and still adopt the second, readable link.
    fs::write(lib.0.join("blocked"), []).unwrap();
    let mixed = json!({"eventType":"Download","downloadId":job.to_string(),
        "episodeFiles":[{"path":"/data/blocked/a.mkv"},{"path":"/data/a.mkv"}]});
    assert!(
        discovery
            .apply(&db, &arr, mixed.to_string().as_bytes())
            .await
            .is_ok()
    );
    assert_eq!(db.owner_jobs(first.id).await.unwrap(), [(arr.id, job)]);
    db.record_owner(
        arr.id,
        absent.id,
        Some(9),
        "/data/missing.mkv",
        Some(absent_job),
    )
    .await
    .unwrap();
    let reconcile = || discovery.reconcile(vec![arr.clone()]);
    assert_eq!(reconcile().await, [arr.id]);
    assert_eq!(db.owner_file(arr.id, first.id).await.unwrap(), None);
    truncate.store(false, Ordering::Relaxed);
    // A bad pointer leaves the scan due for retry without losing other adoptions.
    let mut retry = reconcile().await;
    assert_eq!(retry, [arr.id]);
    assert_eq!(db.owner_file(arr.id, other.id).await.unwrap(), Some(8));
    let backfilled = || async {
        db.config()
            .await
            .unwrap()
            .iter()
            .any(|(key, _)| key == infinidysk_health::BACKFILLED_KEY)
    };
    assert!(!backfilled().await);
    fs::remove_file(lib.0.join("blocked")).unwrap();
    // A requested scan can complete the pending daily retry for this instance.
    discovery.request_reconcile(arr.id);
    let unrelated = Uuid::now_v7();
    discovery.request_reconcile(unrelated);
    assert_eq!(
        discovery
            .reconcile_each(vec![arr.clone()], &mut retry)
            .await,
        Vec::<Uuid>::new()
    );
    assert_eq!(retry, Vec::<Uuid>::new());
    assert!(backfilled().await);
    assert_eq!(
        *discovery.reconcile_requests.lock().unwrap(),
        [unrelated].into()
    );
    assert!(
        discovery
            .apply(&db, &arr, br#"{"eventType":"Rename"}"#)
            .await
            .is_ok()
    );
    assert_eq!(
        *discovery.reconcile_requests.lock().unwrap(),
        [unrelated, arr.id].into()
    );
    assert_eq!(db.owner_file(arr.id, first.id).await.unwrap(), Some(7));
    assert_eq!(db.owner_file(arr.id, other.id).await.unwrap(), Some(8));
    assert_eq!(
        db.owner_jobs(other.id).await.unwrap(),
        [(arr.id, other_job)]
    );
    assert_eq!(db.owner_file(arr.id, absent.id).await.unwrap(), Some(9));
    assert_eq!(discovery.held().await.len(), 0);
    deliver(&discovery, &arr, job).await;
    assert_eq!(db.owner_file(arr.id, first.id).await.unwrap(), Some(7));

    fs::remove_file(&path).unwrap();
    symlink(format!("/mnt/test/{}", next.id.ids_path()), &path).unwrap();
    // An id that is not one of our jobs changes no owner, even with our link on disk.
    let owners = || async {
        let mut owners = db.owners(arr.id).await.unwrap();
        owners.sort_unstable_by_key(|o| o.file_id);
        owners
    };
    let before = owners().await;
    assert_eq!(before.len(), 3);
    deliver(&discovery, &arr, "foreign-1").await;
    assert_eq!(owners().await, before);
    deliver(&discovery, &arr, replacement).await;
    assert_eq!(
        db.owner_jobs(next.id).await.unwrap(),
        [(arr.id, replacement)]
    );
    assert_eq!(
        db.owner_instances(first.id).await.unwrap(),
        Vec::<Uuid>::new()
    );
    assert!(db.item(first.id).await.unwrap().is_some());
    deliver(&discovery, &arr, job).await;
    assert_eq!(db.owner_instances(next.id).await.unwrap(), [arr.id]);

    fs::remove_file(&path).unwrap();
    symlink(format!("/mnt/test/{}", first.id.ids_path()), &path).unwrap();
    assert_eq!(reconcile().await, Vec::<Uuid>::new());
    assert_eq!(db.owner_file(arr.id, first.id).await.unwrap(), Some(7));
    assert_eq!(
        db.owner_instances(next.id).await.unwrap(),
        Vec::<Uuid>::new()
    );
    assert!(db.item(next.id).await.unwrap().is_some());

    db.rename_owner(arr.id, Some(7), "/data/a.mkv", "/data/before.mkv")
        .await
        .unwrap();
    assert_eq!(reconcile().await, Vec::<Uuid>::new());
    let owners = db.owners(arr.id).await.unwrap();
    assert!(
        owners
            .iter()
            .any(|o| o.item == first.id && o.path == "/data/a.mkv")
    );
    // An upgrade can also name a different path. Ignore a path still in use.
    fs::write(lib.0.join("blocked"), []).unwrap();
    db.record_owner(
        arr.id,
        next.id,
        Some(10),
        "/data/blocked/old.mkv",
        Some(replacement),
    )
    .await
    .unwrap();
    let upgrade = json!({"eventType":"Download","downloadId":job.to_string(),
        "episodeFile":{"path":"/data/a.mkv"},
        "deletedFiles":[{"path":"/data/blocked/old.mkv"},{"path":"/data/missing.mkv"},{"path":"/data/b.strm"}]});
    assert!(
        discovery
            .apply(&db, &arr, upgrade.to_string().as_bytes())
            .await
            .is_ok()
    );
    assert_eq!(
        db.owner_instances(absent.id).await.unwrap(),
        Vec::<Uuid>::new()
    );
    assert!(db.item(absent.id).await.unwrap().is_some());
    assert_eq!(db.owner_file(arr.id, next.id).await.unwrap(), Some(10));
    assert_eq!(db.owner_file(arr.id, other.id).await.unwrap(), Some(8));

    // Another instance cannot adopt a download that already has a recorded owner.
    let mut second = arr;
    second.id = Uuid::now_v7();
    deliver(&discovery, &second, job).await;
    assert_eq!(db.owners(second.id).await.unwrap().len(), 0);

    // A manual delete from the downloading Arr must leave a second library's link usable.
    let owner = Arr {
        id: Uuid::now_v7(),
        profile: Profile::Sonarr,
        ..second.clone()
    };
    let mut verified = crate::arr::tests::known(&owner, "placeholder-sab", &[]);
    verified.version = Some("4".into());
    discovery.lock().insert(owner.id, verified);
    db.record_owner(owner.id, absent.id, Some(11), "/tv/a.mkv", Some(absent_job))
        .await
        .unwrap();
    fs::remove_file(&path).unwrap();
    symlink(format!("/mnt/test/{}", absent.id.ids_path()), &path).unwrap();
    deliver(&discovery, &second, absent_job).await;
    assert_eq!(db.owner_instances(absent.id).await.unwrap(), [owner.id]);
    let delete = json!({"eventType":"EpisodeFileDelete", "deleteReason":"manual",
        "episodeFile":{"id":11,"path":"/tv/a.mkv"}});
    assert!(
        discovery
            .apply(&db, &owner, delete.to_string().as_bytes())
            .await
            .is_ok()
    );
    assert_eq!(db.owner_instances(absent.id).await.unwrap().len(), 0);
    assert!(db.item(absent.id).await.unwrap().is_some());
    deliver(&discovery, &second, absent_job).await;
    assert_eq!(
        db.owner_jobs(absent.id).await.unwrap(),
        [(second.id, absent_job)]
    );
}
