//! Only the mapped permanent link can establish a `HolyArrs` owner.

use axum::{Json, Router, http::Uri, response::IntoResponse};
use futures_util::FutureExt as _;
use infinidysk_core::{ItemId, ItemKind};
use infinidysk_db::{Db, HealthStatus, Item};
use infinidysk_nntp::Client;
use infinidysk_queue::Queue;
use serde_json::json;
use std::{fs, os::unix::fs::symlink, sync::Arc};
use tokio::sync::RwLock;
use uuid::Uuid;

use super::sportarr::download;
use crate::{
    app,
    arr::{Discovery, Probes},
    config::{ArrInstance, ArrProfile, ConfigStore, LibraryDir, MASK, Secret, Settings},
};

#[tokio::test]
async fn compatibility_sides_require_live_links_and_keep_hidden_files() {
    let api = Router::new().fallback(|uri: Uri| async move {
        let (side, endpoint) = uri
            .path()
            .strip_prefix("/proxy/")
            .unwrap()
            .split_once("/api/v3/")
            .unwrap();
        let shows = side == "sonarr";
        let file = json!({"id":7,"path":format!("/data/{side}.mkv")});
        Json(match endpoint {
            "system/status" => json!({"appName":if shows {"Sonarr"} else {"Radarr"},
                "instanceName":"HolyArrs","packageAuthor":"HolyArrs","version":"4.0"}),
            "downloadclient" | "notification" => json!([]),
            "rootfolder" => json!([{"path":"/data", "accessible":false}]),
            "series" if shows => json!([{"id":1}]),
            "movie" if !shows => json!([{"id":1},{"id":2}]),
            "episodefile" if shows => {
                assert_eq!(uri.query(), Some("seriesId=1"));
                json!([{"id":6,"path":"/data/0.mkv"},file, file])
            }
            "moviefile" if !shows => {
                assert_eq!(uri.query(), Some("movieId=1&movieId=2"));
                json!([file])
            }
            "episodefile/6" if shows => {
                return (axum::http::StatusCode::NOT_FOUND, Json(json!({}))).into_response();
            }
            "episodefile/7" if shows => file,
            "moviefile/7" if !shows => file,
            _ => panic!("unexpected endpoint {endpoint}"),
        })
        .into_response()
    });
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = socket.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(socket, api).await.unwrap() });
    let lib = std::env::temp_dir().join(format!("holy-{}", ItemId::new()));
    fs::create_dir(&lib).unwrap();
    let db = Db::connect("sqlite::memory:").await.unwrap();
    let content = db.item(ItemId::CONTENT).await.unwrap().unwrap();
    let category = Item::child(&content, "tv", ItemKind::Directory).unwrap();
    db.import_items(&[(category.clone(), HealthStatus::default())], &[])
        .await
        .unwrap();
    let mut store = ConfigStore::load_in(db.clone(), [], lib.join("cache").display().to_string())
        .await
        .unwrap();
    let mut settings = Settings::default();
    settings.mount.dir = "/mnt/test".into();
    settings.imports.library_dirs = vec![LibraryDir {
        path: lib.display().to_string(),
        arr_path: "/data".into(),
    }];
    settings.arr_instances = ["sonarr", "radarr"]
        .map(|side| ArrInstance {
            id: Uuid::now_v7(),
            name: side.into(),
            url: format!("http://{addr}/proxy/{side}"),
            enabled: true,
            profile: ArrProfile::HolyArrs,
            api_key: Secret(format!("placeholder-{side}")),
        })
        .into();
    let mut legacy = settings.arr_instances[0].clone();
    legacy.profile = ArrProfile::Sonarr;
    let mut edit = settings.arr_instances[0].clone();
    edit.api_key = Secret(MASK.into());
    let arrs = app::arr_instances(&settings.arr_instances);
    store.save(settings).await.unwrap();
    let queue = Arc::new(Queue::new(db.clone(), Arc::new(Client::new([]))));
    let discovery = Discovery::new(
        Arc::new(RwLock::new(store)),
        Arc::new(Probes::default()),
        queue,
    )
    .unwrap();
    let old = app::to_arr(&legacy);
    assert!(discovery.check_edit(&edit, &legacy).is_err());
    assert!(!discovery.discover(std::slice::from_ref(&old)).await);
    assert!(!discovery.eligible(&old));
    db.push_arr_event(old.id, b"{}").await.unwrap();
    db.push_arr_event(arrs[1].id, b"{}").await.unwrap();
    let next = db.next_ready_event(&[old.id]).await.unwrap().unwrap();
    assert_eq!(next.1, arrs[1].id);
    db.drop_arr_event(next.0).await.unwrap();
    assert_eq!(db.next_arr_event().await.unwrap().unwrap().1, old.id);
    discovery.check_edit(&edit, &legacy).unwrap();
    edit.url.clone_from(&arrs[1].url);
    assert!(discovery.check_edit(&edit, &legacy).is_err());
    assert!(discovery.discover(&arrs).await);
    // Cancel a mapping change behind a delete. The next completed pass
    // must request the missed scan even though the version is unchanged.
    let shows = &arrs[0];
    let record = || discovery.record(shows, Ok(("4.0".into(), vec![])), &[]);
    let guard = discovery.deletion_guard().unwrap();
    assert!(discovery.config.try_write().is_err());
    assert!(record().now_or_never().is_none());
    drop(guard);
    let take_scan = || {
        discovery
            .reconcile_requests
            .lock()
            .unwrap()
            .remove(&shows.id)
    };
    assert!(take_scan(), "first discovery");
    record().await;
    assert!(take_scan(), "changed mapping");
    record().await;
    assert!(!take_scan(), "unchanged mapping");
    let no_failures: [Uuid; 0] = [];
    for arr in arrs {
        let (item, job) = download(&db, &category, &arr.name).await;
        let path = lib.join(format!("{}.mkv", arr.name));
        let body = json!({"eventType":"Download","downloadId":job.to_string(),
            "episodeFile":{"id":99,"path":"/data/other.mkv"}});
        assert!(
            discovery
                .apply(&db, &arr, body.to_string().as_bytes())
                .await
                .is_ok()
        );
        assert_eq!(db.owners(arr.id).await.unwrap(), []);
        let scan = || discovery.reconcile(vec![arr.clone()]);
        symlink(format!("/mnt/test/{}", item.id.ids_path()), &path).unwrap();
        if arr.name == "sonarr" {
            let stale = lib.join("0.mkv");
            symlink(format!("/mnt/test/{}", item.id.ids_path()), &stale).unwrap();
            assert_eq!(scan().await, [arr.id]);
            assert!(
                !discovery
                    .reconcile_requests
                    .lock()
                    .unwrap()
                    .contains(&arr.id)
            );
            fs::remove_file(stale).unwrap();
        } else {
            assert_eq!(scan().await, no_failures);
        }
        assert_eq!(db.owner_file(arr.id, item.id).await.unwrap(), Some(7));
        db.note_unlinked(&[item.id], &[item.id], 1, 0)
            .await
            .unwrap();
        let confirmed = Arc::new(std::sync::Mutex::new(std::collections::HashSet::new()));
        *discovery.link_lock.lock().await = Arc::downgrade(&confirmed);
        assert_eq!(scan().await, no_failures);
        assert!(confirmed.lock().unwrap().contains(&item.id));
        assert_eq!(db.unlinked_records().await.unwrap(), []);
        fs::remove_file(&path).unwrap();
        symlink("/mnt/test/completed-symlinks/tv/a.mkv", &path).unwrap();
        assert_eq!(scan().await, no_failures);
        assert_eq!(db.owner_jobs(item.id).await.unwrap(), [(arr.id, job)]);
        // Only a fresh current link can take over a reused path.
        let (new, _) = download(&db, &category, &format!("{}2", arr.name)).await;
        fs::remove_file(&path).unwrap();
        symlink(format!("/mnt/test/{}", new.id.ids_path()), &path).unwrap();
        assert_eq!(scan().await, no_failures);
        assert_eq!(db.owner_file(arr.id, new.id).await.unwrap(), Some(7));
        assert!(db.item(item.id).await.unwrap().is_some());
    }
    // Drain the last identity notification. An empty pass must wake the
    // worker again so it can drop deliveries from disabled instances.
    assert!(discovery.wake.notified().now_or_never().is_some());
    assert!(discovery.discover(&[]).await);
    assert!(discovery.wake.notified().now_or_never().is_some());
    fs::remove_dir_all(lib).unwrap();
}
