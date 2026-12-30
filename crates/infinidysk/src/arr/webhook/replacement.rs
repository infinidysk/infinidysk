//! An Arr can use this installation beside other download clients. An import from one of
//! those can replace our file, and its download id says nothing about our jobs.

use std::sync::Arc;

use infinidysk_arr::{Arr, Profile};
use infinidysk_core::{ItemId, ItemKind};
use infinidysk_db::{Db, HealthStatus, Item};
use infinidysk_nntp::Client;
use infinidysk_queue::Queue;
use serde_json::{Value, json};
use tokio::sync::RwLock;
use uuid::Uuid;

use super::sportarr::download;
use crate::arr::{Discovery, Probes};
use crate::config::ConfigStore;

fn sonarr(name: &str) -> Arr {
    Arr {
        id: Uuid::now_v7(),
        name: name.to_owned(),
        profile: Profile::Sonarr,
        // Never contacted: every delivery names its `sourcePath`.
        url: "http://127.0.0.1:9".to_owned(),
        api_key: "placeholder-arr".to_owned(),
    }
}

/// `arr` imports the file `download_id` left in the job folder `folder` as `file` at `path`.
async fn import(
    discovery: &Discovery,
    arr: &Arr,
    download_id: &str,
    folder: &str,
    (file, path): (i64, &str),
    replaced: &Value,
) {
    let body = json!({
        "eventType": "Download", "downloadId": download_id,
        "episodeFile": {
            "id": file, "path": path, "sourcePath": format!("/downloads/tv/{folder}/a.mkv"),
        },
        "deletedFiles": replaced,
    });
    assert!(
        discovery
            .apply(discovery.queue.db(), arr, body.to_string().as_bytes())
            .await
            .is_ok()
    );
}

/// The files `arr` owns, by file id: item, file id and path.
async fn claims(db: &Db, arr: &Arr) -> Vec<(ItemId, Option<i64>, String)> {
    let mut owners = db.owners(arr.id).await.unwrap();
    owners.sort_unstable_by_key(|o| o.file_id);
    owners
        .into_iter()
        .map(|o| (o.item, o.file_id, o.path))
        .collect()
}

#[tokio::test]
async fn an_import_from_another_client_releases_what_it_replaced_and_adopts_nothing() {
    let db = Db::connect("sqlite::memory:").await.unwrap();
    let content = db.item(ItemId::CONTENT).await.unwrap().unwrap();
    let tv = Item::child(&content, "tv", ItemKind::Directory).unwrap();
    db.import_items(&[(tv.clone(), HealthStatus::default())], &[])
        .await
        .unwrap();
    let (old, old_job) = download(&db, &tv, "old").await;
    let (shared, shared_job) = download(&db, &tv, "shared").await;
    let (kept, kept_job) = download(&db, &tv, "kept").await;
    let (lookalike, lookalike_job) = download(&db, &tv, "lookalike").await;
    let (waiting, waiting_job) = download(&db, &tv, "waiting").await;
    let cache = std::env::temp_dir().join(format!("infinidysk-replacement-{}", ItemId::new()));
    let store = ConfigStore::load_in(db.clone(), [], cache.display().to_string())
        .await
        .unwrap();
    let queue = Arc::new(Queue::new(db.clone(), Arc::new(Client::new([]))));
    let discovery = Discovery::new(
        Arc::new(RwLock::new(store)),
        Arc::new(Probes::default()),
        queue,
    )
    .unwrap();
    let (arr, other) = (sonarr("series"), sonarr("other"));

    for instance in [&arr, &other] {
        discovery.lock().insert(
            instance.id,
            crate::arr::tests::known(instance, "placeholder-sab", &[]),
        );
    }

    // `other` shares one file, and numbers and places another like a file of `arr`.
    for (arr, job, folder, file) in [
        (&arr, old_job, "old", (1, "/tv/old.mkv")),
        (&arr, shared_job, "shared", (2, "/tv/shared.mkv")),
        (&arr, kept_job, "kept", (3, "/tv/kept.mkv")),
        (&other, shared_job, "shared", (9, "/tv2/shared.mkv")),
        (&other, lookalike_job, "lookalike", (1, "/tv/old.mkv")),
    ] {
        import(&discovery, arr, &job.to_string(), folder, file, &json!([])).await;
    }
    assert_eq!(claims(&db, &arr).await.len(), 3);
    let others = claims(&db, &other).await;
    assert_eq!(others.len(), 2);

    // The dropped path matches our waiting job, so only the download id rules it out.
    let new = (4, "/tv/old.mkv");
    let replaced = json!([
        { "id": 1, "path": "/tv/old.mkv" }, { "id": 2, "path": "/tv/shared.mkv" },
    ]);
    import(&discovery, &arr, "foreign-1", "waiting", new, &replaced).await;

    let kept = (kept.id, Some(3), "/tv/kept.mkv".to_owned());
    assert_eq!(claims(&db, &arr).await, std::slice::from_ref(&kept));
    assert_eq!(claims(&db, &other).await, others);
    assert!(db.item(old.id).await.unwrap().is_none(), "nobody owns it");
    for item in [&shared, &lookalike, &waiting] {
        assert!(db.item(item.id).await.unwrap().is_some(), "{}", item.path);
    }

    // The same delivery naming our job is adopted.
    let ours = waiting_job.to_string();
    import(&discovery, &arr, &ours, "waiting", new, &json!([])).await;
    let adopted = (waiting.id, Some(4), new.1.to_owned());
    assert_eq!(claims(&db, &arr).await, [kept, adopted]);
}
