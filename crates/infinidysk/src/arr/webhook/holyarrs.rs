//! `HolyArrs` compatibility sides adopt permanent `/.ids` symlinks via link scans
//! without deleting items on webhooks or missing inventory entries.

use std::fs;
use std::os::unix::fs::symlink;
use std::path::PathBuf;
use std::sync::Arc;

use axum::http::Uri;
use axum::{Json, Router};
use infinidysk_core::{ItemId, ItemKind};
use infinidysk_db::{Db, HealthStatus, Item};
use infinidysk_nntp::Client;
use infinidysk_queue::Queue;
use serde_json::json;
use tokio::sync::RwLock;
use uuid::Uuid;

use super::sportarr::download;
use crate::app;
use crate::arr::{ArrBinding, Discovery, Probes};
use crate::config::{
    ArrInstance, ArrProfile, ConfigStore, ImportStrategy, LibraryDir, MASK, Secret, Settings,
};

struct Library(PathBuf);

impl Drop for Library {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[tokio::test]
async fn compatibility_sides_require_permanent_links_and_keep_unlisted_items() {
    let probes = Arc::new(Probes::default());
    let probes_cb = Arc::clone(&probes);
    let api = Router::new().fallback(move |uri: Uri, body: Option<Json<serde_json::Value>>| {
        let probes_cb = Arc::clone(&probes_cb);
        async move {
            let (side, endpoint) = uri
                .path()
                .strip_prefix("/proxy/")
                .unwrap()
                .split_once("/api/v3/")
                .unwrap();
            let shows = side == "sonarr";
            let file = json!({"id": 7, "path": format!("/data/{side}.mkv")});
            let sab = json!({
                "id": 1,
                "name": "sab",
                "implementation": "Sabnzbd",
                "enable": true,
                "fields": [
                    {"name": "host", "value": "infinidysk"},
                    {"name": "port", "value": 8080},
                    {"name": "useSsl", "value": false},
                    {"name": "urlBase", "value": ""},
                    {"name": "apiKey", "value": "********"},
                    {"name": if shows { "tvCategory" } else { "movieCategory" }, "value": "tv"}
                ]
            });
            Json(match endpoint {
                "system/status" => json!({
                    "appName": if shows { "Sonarr" } else { "Radarr" },
                    "instanceName": "HolyArrs",
                    "packageAuthor": "HolyArrs",
                    "version": "4.0"
                }),
                "downloadclient" => json!([sab]),
                "downloadclient/1" => sab,
                "downloadclient/test" => {
                    let payload = body.expect("probe body").0;
                    let url_base = payload["fields"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .find(|f| f["name"] == "urlBase")
                        .unwrap()["value"]
                        .as_str()
                        .unwrap();
                    let probe_path = format!("{url_base}/api");
                    let nonce =
                        crate::arr::nonce(&probe_path).expect("probe nonce appended to urlBase");
                    probes_cb.arrived(nonce);
                    json!({})
                }
                "notification" => {
                    if body.is_some() {
                        json!({"id": 42})
                    } else {
                        json!([])
                    }
                }
                "notification/42" => json!({"id": 42}),
                "rootfolder" => json!([{"path": "/data", "accessible": false}]),
                "series" if shows => json!([{"id": 1}]),
                "movie" if !shows => json!([{"id": 1}, {"id": 2}]),
                "episodefile" if shows => {
                    assert_eq!(uri.query(), Some("seriesId=1"));
                    json!([file, file])
                }
                "moviefile" if !shows => {
                    assert_eq!(uri.query(), Some("movieId=1&movieId=2"));
                    json!([file])
                }
                _ => panic!("unexpected endpoint {endpoint}"),
            })
        }
    });
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = socket.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(socket, api).await.unwrap() });

    let lib = Library(std::env::temp_dir().join(format!("holy-{}", ItemId::new())));
    fs::create_dir(&lib.0).unwrap();
    let db = Db::connect("sqlite::memory:").await.unwrap();
    let content = db.item(ItemId::CONTENT).await.unwrap().unwrap();
    let category = Item::child(&content, "tv", ItemKind::Directory).unwrap();
    db.import_items(&[(category.clone(), HealthStatus::default())], &[])
        .await
        .unwrap();
    let mut store = ConfigStore::load_in(db.clone(), [], lib.0.join("cache").display().to_string())
        .await
        .unwrap();

    let mut settings = Settings::default();
    settings.mount.dir = "/mnt/test".into();
    settings.imports.library_dirs = vec![LibraryDir {
        path: lib.0.display().to_string(),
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

    // Config validation: enabled HolyArrs requires symlinks, library_dirs and unique endpoints.
    let mut no_dirs = settings.clone();
    no_dirs.imports.library_dirs.clear();
    assert!(no_dirs.validate().is_err());

    let mut strm = settings.clone();
    strm.imports.strategy = ImportStrategy::Strm;
    strm.network.public_url = "https://media.example".into();
    assert!(strm.validate().is_err());

    let mut dup = settings.clone();
    let mut clone_side = dup.arr_instances[0].clone();
    clone_side.id = Uuid::now_v7();
    clone_side.url.push('/');
    dup.arr_instances.push(clone_side);
    assert!(dup.validate().is_err());

    // Edit guards: no in-place switch between HolyArrs and other profiles or across sides.
    let mut legacy = settings.arr_instances[0].clone();
    legacy.profile = ArrProfile::Sonarr;
    assert!(settings.arr_instances[0].check_edit(&legacy).is_err());
    assert!(legacy.check_edit(&settings.arr_instances[0]).is_err());
    let mut flip_side = settings.arr_instances[0].clone();
    flip_side.url = settings.arr_instances[1].url.clone();
    assert!(flip_side.check_edit(&settings.arr_instances[0]).is_err());
    let mut rename = settings.arr_instances[0].clone();
    rename.name = "Shows".into();
    rename.api_key = Secret(MASK.into());
    assert!(rename.check_edit(&settings.arr_instances[0]).is_ok());

    let arrs = app::arr_instances(&settings.arr_instances);
    store.save(settings).await.unwrap();
    let queue = Arc::new(Queue::new(db.clone(), Arc::new(Client::new([]))));
    let discovery = Discovery::new(Arc::new(RwLock::new(store)), probes, queue).unwrap();

    // A legacy Sonarr entry pointing at HolyArrs fails discovery and refuses reconciliation.
    let old = app::to_arr(&legacy);
    assert!(!discovery.discover(std::slice::from_ref(&old)).await);
    let old_status = discovery
        .status()
        .instances
        .into_iter()
        .find(|s| s.id == old.id)
        .unwrap();
    assert!(
        old_status
            .error
            .as_deref()
            .is_some_and(|e| e.contains("HolyArrs")),
        "{:?}",
        old_status.error
    );
    assert!(old_status.clients.is_empty());
    assert_eq!(discovery.reconcile(vec![old]).await.len(), 1);

    // Discovering both HolyArrs sides verifies their SAB clients via probe and hides the
    // emulated Sonarr/Radarr version string from status.
    assert!(discovery.discover(&arrs).await);
    let status = discovery.status();
    for arr in &arrs {
        let entry = status.instances.iter().find(|s| s.id == arr.id).unwrap();
        assert_eq!(entry.version, None);
        assert_eq!(entry.error, None);
        assert_eq!(entry.clients.len(), 1);
        assert_eq!(entry.clients[0].binding, ArrBinding::Verified);
        assert!(entry.webhook_url.is_some());
        assert_eq!(entry.webhook_error, None);
    }

    for arr in arrs {
        let (item, job) = download(&db, &category, &arr.name).await;
        let path = lib.0.join(format!("{}.mkv", arr.name));

        // Webhooks only request a reconcile scan and never adopt or delete directly.
        let body = json!({
            "eventType": "Download",
            "downloadId": job.to_string(),
            "episodeFile": {"id": 99, "path": "/data/other.mkv"}
        });
        assert!(
            discovery
                .apply(&db, &arr, body.to_string().as_bytes())
                .await
                .is_ok()
        );
        assert_eq!(db.owners(arr.id).await.unwrap().len(), 0);
        assert!(
            discovery
                .reconcile_requests
                .lock()
                .unwrap()
                .contains(&arr.id)
        );

        // Reconcile adopts permanent `/.ids` symlinks and records file ID and job stamp.
        let scan = || discovery.reconcile(vec![arr.clone()]);
        symlink(format!("/mnt/test/{}", item.id.ids_path()), &path).unwrap();
        assert_eq!(scan().await, Vec::<Uuid>::new());
        assert_eq!(db.owner_file(arr.id, item.id).await.unwrap(), Some(7));
        assert_eq!(db.owner_jobs(item.id).await.unwrap(), [(arr.id, job)]);

        // Delete webhooks are ignored and never delete items.
        let delete = json!({
            "eventType": "EpisodeFileDelete",
            "deleteReason": "manual",
            "episodeFile": {"id": 7, "path": format!("/data/{}.mkv", arr.name)}
        });
        assert!(
            discovery
                .apply(&db, &arr, delete.to_string().as_bytes())
                .await
                .is_ok()
        );
        assert!(db.item(item.id).await.unwrap().is_some());

        // Temporary completed-symlinks links are ignored and do not overwrite existing ownership.
        fs::remove_file(&path).unwrap();
        symlink("/mnt/test/completed-symlinks/tv/a.mkv", &path).unwrap();
        assert_eq!(scan().await, Vec::<Uuid>::new());
        assert_eq!(db.owner_jobs(item.id).await.unwrap(), [(arr.id, job)]);

        // A new permanent symlink at the reused path adopts the new item without deleting the old.
        let (next, _) = download(&db, &category, &format!("{}2", arr.name)).await;
        fs::remove_file(&path).unwrap();
        symlink(format!("/mnt/test/{}", next.id.ids_path()), &path).unwrap();
        assert_eq!(scan().await, Vec::<Uuid>::new());
        assert_eq!(db.owner_file(arr.id, next.id).await.unwrap(), Some(7));
        assert!(db.item(item.id).await.unwrap().is_some());
    }
}

#[tokio::test]
async fn two_permanent_symlinks_to_one_externally_owned_item_both_record_holds() {
    let api = Router::new().fallback(|uri: Uri| async move {
        let (_, endpoint) = uri.path().split_once("/api/v3/").unwrap();
        Json(match endpoint {
            "system/status" => json!({
                "appName": "Radarr",
                "instanceName": "HolyArrs",
                "packageAuthor": "HolyArrs",
                "version": "5.0"
            }),
            "rootfolder" => json!([{"path": "/data", "accessible": true}]),
            "movie" => json!([{"id": 1}, {"id": 2}]),
            "moviefile" => json!([
                {"id": 11, "path": "/data/copy1.mkv"},
                {"id": 12, "path": "/data/copy2.mkv"}
            ]),
            _ => panic!("unexpected endpoint {endpoint}"),
        })
    });
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = socket.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(socket, api).await.unwrap() });

    let lib = Library(std::env::temp_dir().join(format!("holy-holds-{}", ItemId::new())));
    fs::create_dir(&lib.0).unwrap();
    let db = Db::connect("sqlite::memory:").await.unwrap();
    let content = db.item(ItemId::CONTENT).await.unwrap().unwrap();
    let category = Item::child(&content, "movies", ItemKind::Directory).unwrap();
    db.import_items(&[(category.clone(), HealthStatus::default())], &[])
        .await
        .unwrap();
    let (shared, job) = download(&db, &category, "shared").await;
    let radarr_id = Uuid::now_v7();
    db.record_owner(radarr_id, shared.id, Some(1), "/movies/a.mkv", Some(job))
        .await
        .unwrap();

    for name in ["copy1.mkv", "copy2.mkv"] {
        symlink(
            format!("/mnt/test/{}", shared.id.ids_path()),
            lib.0.join(name),
        )
        .unwrap();
    }

    let mut store = ConfigStore::load_in(db.clone(), [], lib.0.join("cache").display().to_string())
        .await
        .unwrap();
    let mut settings = Settings::default();
    settings.mount.dir = "/mnt/test".into();
    settings.imports.library_dirs = vec![LibraryDir {
        path: lib.0.display().to_string(),
        arr_path: "/data".into(),
    }];
    let holy = ArrInstance {
        id: Uuid::now_v7(),
        name: "holy-movies".into(),
        url: format!("http://{addr}/radarr"),
        enabled: true,
        profile: ArrProfile::HolyArrs,
        api_key: Secret("placeholder-radarr".into()),
    };
    settings.arr_instances = vec![holy.clone()];
    store.save(settings).await.unwrap();

    let queue = Arc::new(Queue::new(db.clone(), Arc::new(Client::new([]))));
    let discovery = Discovery::new(
        Arc::new(RwLock::new(store)),
        Arc::new(Probes::default()),
        queue,
    )
    .unwrap();
    discovery.discovered.send_replace(true);
    let arr = app::to_arr(&holy);
    assert_eq!(
        discovery.reconcile(vec![arr.clone()]).await,
        Vec::<Uuid>::new()
    );
    assert_eq!(db.owners(arr.id).await.unwrap().len(), 0);
    let mut holds = db.item_link_holds(shared.id).await.unwrap();
    holds.sort();
    assert_eq!(
        holds,
        vec![
            (arr.id, "/data/copy1.mkv".to_owned()),
            (arr.id, "/data/copy2.mkv".to_owned()),
        ]
    );
}
