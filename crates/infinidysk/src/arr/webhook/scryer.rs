//! Scryer has no webhooks: link scans alone record its files, and a file it no longer lists
//! stays.

use std::fs;
use std::os::unix::fs::symlink;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use axum::http::Uri;
use axum::{Json, Router};
use infinidysk_core::{ItemId, ItemKind};
use infinidysk_db::{Db, HealthStatus, Item};
use infinidysk_nntp::Client;
use infinidysk_queue::Queue;
use serde_json::{Value, json};
use tokio::sync::RwLock;
use uuid::Uuid;

use super::sportarr::download;
use crate::app;
use crate::arr::{ArrBinding, Discovery, Probes};
use crate::config::{ArrInstance, ArrProfile, ConfigStore, LibraryDir, MASK, Secret, Settings};

struct Library(PathBuf);

impl Drop for Library {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[tokio::test]
async fn links_record_its_files_and_an_unlisted_file_stays() {
    let probes = Arc::new(Probes::default());
    let arrived = Arc::clone(&probes);
    let emptied = Arc::new(AtomicBool::new(false));
    let empty = Arc::clone(&emptied);
    let api = Router::new().fallback(move |uri: Uri, body: Option<Json<Value>>| {
        let (arrived, empty) = (Arc::clone(&arrived), empty.load(Ordering::Relaxed));
        async move {
            let sab = json!({
                "id": 1, "name": "infinidysk", "implementation": "Sabnzbd", "enable": true,
                "fields": [
                    {"name": "host", "value": "infinidysk"}, {"name": "port", "value": 3000},
                    {"name": "useSsl", "value": false}, {"name": "urlBase", "value": null},
                    {"name": "tvCategory", "value": "anime"},
                ],
            });
            let libraries = json!([{"id": "anime", "facet": "ANIME"}]);
            Json(match uri.path() {
                "/graphql" => json!({"data": {
                    "scryerVersion": "0.24.2", "visible": libraries, "managed": libraries,
                }}),
                "/compat/sonarr/api" | "/compat/sonarr/library/anime/api" => {
                    json!({"current": "v3"})
                }
                "/compat/sonarr/library/anime/api/v3/downloadclient" => json!([sab]),
                "/compat/sonarr/library/anime/api/v3/downloadclient/1" => sab,
                "/compat/sonarr/library/anime/api/v3/downloadclient/test" => {
                    let base = body.unwrap().0["fields"][3]["value"].clone();
                    let path = format!("{}/api", base.as_str().unwrap());
                    arrived.arrived(crate::arr::nonce(&path).unwrap());
                    json!({})
                }
                "/compat/radarr/api/v3/movie" => json!([]),
                "/compat/sonarr/api/v3/series" if empty => json!([]),
                "/compat/sonarr/api/v3/series" => json!([{"id": 2}]),
                "/compat/sonarr/api/v3/episodefile" => json!([
                    {"id": 7, "path": "/data/a.mkv"}, {"id": 8, "path": "/data/b.strm"},
                ]),
                // Includes `notification`, `queue` and the refresh command.
                path => panic!("unexpected call {path}"),
            })
        }
    });
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = socket.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(socket, api).await.unwrap() });

    let lib = Library(std::env::temp_dir().join(format!("scryer-{}", ItemId::new())));
    fs::create_dir(&lib.0).unwrap();
    let db = Db::connect("sqlite::memory:").await.unwrap();
    let content = db.item(ItemId::CONTENT).await.unwrap().unwrap();
    let category = Item::child(&content, "anime", ItemKind::Directory).unwrap();
    db.import_items(&[(category.clone(), HealthStatus::default())], &[])
        .await
        .unwrap();
    let (linked, job) = download(&db, &category, "1").await;
    let (strm, _) = download(&db, &category, "2").await;

    let mut settings = Settings::default();
    settings.mount.dir = "/mnt/test".into();
    settings.imports.library_dirs = vec![LibraryDir {
        path: lib.0.display().to_string(),
        arr_path: "/data".into(),
    }];
    let entry = ArrInstance {
        id: Uuid::now_v7(),
        name: "scryer".into(),
        profile: ArrProfile::Scryer,
        url: format!("http://{addr}"),
        api_key: Secret("placeholder-scryer".into()),
        enabled: true,
    };
    settings.arr_instances = vec![entry.clone()];
    assert!(settings.validate().is_ok(), "either import strategy works");
    let side = ArrInstance {
        url: format!("http://{addr}/compat/sonarr"),
        ..entry.clone()
    };
    assert!(side.validate("Arr instance").is_err());
    // Another app's file ids must not stay with the entry.
    let sonarr = ArrInstance {
        profile: ArrProfile::Sonarr,
        ..entry.clone()
    };
    assert!(entry.check_edit(&sonarr).is_err());
    assert!(sonarr.check_edit(&entry).is_err());
    let renamed = ArrInstance {
        name: "anime".into(),
        api_key: Secret(MASK.into()),
        ..entry.clone()
    };
    assert!(renamed.check_edit(&entry).is_ok());

    let mut store = ConfigStore::load_in(db.clone(), [], lib.0.join("cache").display().to_string())
        .await
        .unwrap();
    store.save(settings).await.unwrap();
    let queue = Arc::new(Queue::new(db.clone(), Arc::new(Client::new([]))));
    let discovery = Discovery::new(Arc::new(RwLock::new(store)), probes, queue).unwrap();
    let arr = app::to_arr(&entry);

    // `true`: nothing is left to retry, although no webhook was registered.
    assert!(discovery.discover(std::slice::from_ref(&arr)).await);
    let status = discovery.status().instances.pop().unwrap();
    assert_eq!(status.version.as_deref(), Some("0.24.2"));
    assert_eq!((status.error, status.webhook_error), (None, None));
    assert_eq!(status.clients[0].categories, ["anime"]);
    assert_eq!(status.clients[0].binding, ArrBinding::Verified);
    assert!(
        discovery
            .reconcile_requests
            .lock()
            .unwrap()
            .contains(&arr.id)
    );

    // Scryer writes relative links; a relative link starts at the real folder.
    let up = "../".repeat(fs::canonicalize(&lib.0).unwrap().components().count() - 1);
    symlink(
        format!("{up}mnt/test/{}", linked.id.ids_path()),
        lib.0.join("a.mkv"),
    )
    .unwrap();
    fs::write(
        lib.0.join("b.strm"),
        format!(
            "http://infinidysk/view/{}?downloadKey=x",
            strm.id.ids_path()
        ),
    )
    .unwrap();
    let scan = || discovery.reconcile(vec![arr.clone()]);
    assert_eq!(scan().await, Vec::<Uuid>::new());
    assert_eq!(db.owner_file(arr.id, linked.id).await.unwrap(), Some(7));
    assert_eq!(db.owner_jobs(linked.id).await.unwrap(), [(arr.id, job)]);
    assert_eq!(db.owner_file(arr.id, strm.id).await.unwrap(), Some(8));

    emptied.store(true, Ordering::Relaxed);
    assert_eq!(scan().await, Vec::<Uuid>::new());
    assert!(db.item(linked.id).await.unwrap().is_some());
    assert_eq!(db.owners(arr.id).await.unwrap().len(), 2);
}
