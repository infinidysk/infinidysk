//! What an Arr's webhooks, history and library do to files from both kinds of client:
//! ownership, holds and what ends them. On SQLite and, when `INFINIDYSK_TEST_POSTGRES_URL`
//! is set, on PostgreSQL.

use std::path::PathBuf;

use infinidysk_arr::Profile;
use infinidysk_core::{ItemId, ItemKind, JobId};
use infinidysk_db::torrents::{
    FailedRead, FaultKind, HandoffState, NewTorrentJob, PublishedFile, Reserved, TorrentChange,
    TorrentClaim, TorrentOrigin, TorrentOutput, TorrentState, TorrentStep, TorrentSubmission,
    TorrentWork,
};
use infinidysk_db::{HELD_BY_REPAIR, HistoryEntry, JobStatus};
use infinidysk_nntp::Client;
use serde_json::{Value, json};
use sqlx::AssertSqlSafe;
use uuid::Uuid;

use super::fake::FakeArr;
use super::*;
use crate::config::LibraryDir;

const LOGIN: Uuid = Uuid::from_u128(11);

/// An installation with files, and one simulated Arr that signs in as a torrent client.
struct Rig {
    db: Db,
    discovery: Discovery,
    arr: FakeArr,
    dir: tempfile::TempDir,
    postgres: Option<(sqlx::PgPool, String)>,
}

/// A finished job with files `1.mkv`, `2.mkv` and so on.
struct Job {
    /// The id the Arr knows it by.
    download: String,
    id: JobId,
    folder: String,
    files: Vec<ItemId>,
}

async fn databases() -> Vec<(Db, tempfile::TempDir, Option<(sqlx::PgPool, String)>)> {
    let dir = tempfile::tempdir().unwrap();
    let url = format!("sqlite:{}", dir.path().join("db.sqlite").display());
    let mut all = vec![(Db::connect(&url).await.unwrap(), dir, None)];
    if let Ok(admin_url) = std::env::var("INFINIDYSK_TEST_POSTGRES_URL") {
        let name = format!("infinidysk_test_{}", ItemId::new().0.simple());
        let admin = sqlx::PgPool::connect(&admin_url).await.unwrap();
        sqlx::query(AssertSqlSafe(format!("CREATE DATABASE {name}")))
            .execute(&admin)
            .await
            .unwrap();
        let (base, _) = admin_url.rsplit_once('/').unwrap();
        let db = Db::connect(&format!("{base}/{name}")).await.unwrap();
        all.push((db, tempfile::tempdir().unwrap(), Some((admin, name))));
    }
    all
}

impl Rig {
    async fn all(profile: Profile) -> Vec<Self> {
        let mut rigs = Vec::new();
        for (db, dir, postgres) in databases().await {
            let store = ConfigStore::load_in(
                db.clone(),
                [],
                dir.path().join("cache").display().to_string(),
            );
            let mut store = store.await.unwrap();
            let mut settings = store.settings().clone();
            settings.mount.dir = "/mnt".into();
            let arr = FakeArr::start("series", profile).await;
            settings.arr_instances = vec![arr.instance()];
            store.save(settings).await.unwrap();
            let queue = Arc::new(Queue::new(db.clone(), Arc::new(Client::new([]))));
            queue.add_categories(&["tv"]).await.unwrap();
            let config = Arc::new(RwLock::new(store));
            let discovery = Discovery::new(config, Arc::default(), queue).unwrap();
            let rig = Self {
                db,
                discovery,
                arr,
                dir,
                postgres,
            };
            rig.know(&rig.arr, true, true);
            rigs.push(rig);
        }
        rigs
    }

    /// Which verified clients discovery finds in `arr`.
    fn know(&self, arr: &FakeArr, usenet: bool, torrents: bool) {
        let client = |name: &str| (name.to_owned(), vec![("tv".to_owned(), &[Kind::Video][..])]);
        let (name, categories) = client("usenet");
        let sab = DiscoveredClient {
            name,
            categories,
            uncategorized: false,
            binding: ArrBinding::Verified,
        };
        let (name, categories) = client("torrents");
        let login = DiscoveredTorrents {
            name,
            categories,
            adds_stopped: false,
            login: Some(LOGIN),
        };
        let mut known = tests::known(&arr.arr, "key", &[]);
        known.version = Some("4.0.0".to_owned());
        known.clients = usenet.then_some(sab).into_iter().collect();
        known.torrents = torrents.then_some(login).into_iter().collect();
        self.discovery.lock().insert(arr.arr.id, known);
    }

    async fn close(self) {
        self.db.close().await;
        if let Some((admin, name)) = self.postgres {
            let drop = format!("DROP DATABASE {name} WITH (FORCE)");
            sqlx::query(AssertSqlSafe(drop))
                .execute(&admin)
                .await
                .unwrap();
        }
    }

    async fn folder(&self, name: &str, kind: ItemKind, files: usize) -> (Item, Vec<Item>) {
        let tv = self.db.item_by_path("/content/tv").await.unwrap().unwrap();
        let dir = Item::child(&tv, name, ItemKind::Directory).unwrap();
        let file = |n| Item::child(&dir, &format!("{n}.mkv"), kind).unwrap();
        let files = (1..=files).map(file).collect();
        (dir, files)
    }

    /// A finished NZB download with files `1.mkv` to `<files>.mkv`.
    async fn usenet(&self, name: &str, files: usize) -> Job {
        let (dir, files) = self.folder(name, ItemKind::NzbFile, files).await;
        let id = JobId::new();
        let history = HistoryEntry {
            id,
            created_at: now_ms(),
            file_name: format!("{name}.nzb"),
            job_name: name.to_owned(),
            category: "tv".to_owned(),
            status: JobStatus::Completed,
            total_bytes: 1,
            download_seconds: 1,
            fail_message: None,
            download_dir: Some(dir.id),
            nzb_blob: None,
            storage: Some(format!("/mnt/completed-symlinks/tv/{name}")),
        };
        let items: Vec<Item> = std::iter::once(dir.clone()).chain(files.clone()).collect();
        self.db.add_history(&history, &items, &[]).await.unwrap();
        self.db.stamp_jobs(&[(dir.path, id)]).await.unwrap();
        Job {
            download: id.to_string(),
            id,
            folder: name.to_owned(),
            files: files.iter().map(|f| f.id).collect(),
        }
    }

    /// A torrent job that `arr` sent, or one that came with a library. `hash` is the torrent.
    async fn torrent(&self, arr: Option<&FakeArr>, name: &str, hash: u8) -> JobId {
        let id = JobId::new();
        let new = NewTorrentJob {
            id,
            created_at: now_ms(),
            origin: if arr.is_some() {
                TorrentOrigin::Client
            } else {
                TorrentOrigin::Library
            },
            client: arr.map(|_| LOGIN),
            arr_instance: arr.map(|arr| arr.arr.id),
            info_hash: infinidysk_core::InfoHash([hash; 20]),
            account: Uuid::from_u128(7),
            downloads: true,
            category: "tv",
            name,
            selection: None,
            total_bytes: 1,
            source: b"source",
        };
        let stored = self.db.submit_torrent(&new).await.unwrap();
        let TorrentSubmission::Created(job) = stored else {
            panic!("{stored:?}")
        };
        let add = TorrentChange::Add { known: &[] };
        let stamp = job.stamp();
        let begun = self.db.begin_torrent_change(&stamp, add, now_ms());
        assert!(matches!(begun.await, Ok(TorrentClaim::Taken(_))));
        id
    }

    /// A finished torrent with files `1.mkv` to `<files>.mkv`, taken off the list of its
    /// client, as after the Arr's own clean-up.
    async fn hosted_for(&self, arr: Option<&FakeArr>, name: &str, hash: u8, files: usize) -> Job {
        let id = self.torrent(arr, name, hash).await;
        let (db, now) = (&self.db, now_ms());
        let step = TorrentStep {
            remote_id: Some(name),
            manifest: Some(b"layout"),
            ..TorrentStep::to(TorrentWork::Verifying)
        };
        let stamp = db.torrent_job(id).await.unwrap().unwrap().stamp();
        let stamp = db
            .advance_torrent(&stamp, &step, now)
            .await
            .unwrap()
            .unwrap();
        let (dir, files) = self.folder(name, ItemKind::TorrentFile, files).await;
        let reserved = db
            .reserve_torrent_folder(&stamp, &dir, b"reservation", now)
            .await
            .unwrap();
        let Reserved::Done(stamp) = reserved else {
            panic!("{reserved:?}")
        };
        let sized: Vec<Item> = files
            .into_iter()
            .map(|mut file| {
                file.size = Some(1);
                file
            })
            .collect();
        let mut items = vec![dir.clone()];
        items.extend(sized.clone());
        let published: Vec<PublishedFile> = sized.iter().map(|f| published(f, hash)).collect();
        let output = TorrentOutput {
            items: &items,
            files: &published,
            handoffs: &[],
            storage: &format!("/mnt/completed-symlinks/tv/{name}"),
        };
        assert!(db.publish_torrent(&stamp, &output, now).await.unwrap());
        let stamp = db.torrent_job(id).await.unwrap().unwrap().stamp();
        assert!(db.finish_torrent(&stamp, now).await.unwrap());
        if arr.is_some() {
            db.detach_torrents(LOGIN, &[id], now).await.unwrap();
        }
        Job {
            download: infinidysk_core::InfoHash([hash; 20])
                .to_string()
                .to_uppercase(),
            id,
            folder: name.to_owned(),
            files: sized.iter().map(|f| f.id).collect(),
        }
    }

    async fn hosted(&self, name: &str, hash: u8, files: usize) -> Job {
        self.hosted_for(Some(&self.arr), name, hash, files).await
    }

    async fn of(&self, usenet: bool, name: &str, hash: u8, files: usize) -> Job {
        if usenet {
            self.usenet(name, files).await
        } else {
            self.hosted(name, hash, files).await
        }
    }

    async fn deliver(&self, arr: &FakeArr, body: &Value) {
        let applied = self
            .discovery
            .apply(&self.db, &arr.arr, body.to_string().as_bytes())
            .await;
        assert!(applied.is_ok(), "{applied:?}");
    }

    /// The Arr imports file `n` of `job` as library file `file` for episodes `media`; what it
    /// sends then, in the order the lab recorded. `old` are the files it replaces.
    async fn import(
        &self,
        arr: &FakeArr,
        job: &Job,
        n: usize,
        file: i64,
        media: &[i64],
        old: &[i64],
    ) {
        for event in Self::import_events(arr, job, n, file, media, old) {
            self.deliver(arr, &event).await;
        }
    }

    fn import_events(
        arr: &FakeArr,
        job: &Job,
        n: usize,
        file: i64,
        media: &[i64],
        old: &[i64],
    ) -> Vec<Value> {
        let path = format!("/tv/{file}.mkv");
        let dropped = format!("/mnt/completed-symlinks/tv/{}/{n}.mkv", job.folder);
        let before: Vec<(i64, fake::Held)> = old
            .iter()
            .map(|id| (*id, arr.lib().files[id].clone()))
            .collect();
        arr.import(&job.download, &dropped, file, &path, media);
        let mut events = Vec::new();
        for (id, held) in &before {
            arr.remove(*id);
            events.push(deleted(arr, *id, held, "upgrade"));
        }
        let replaced: Vec<Value> = before
            .iter()
            .map(|(id, held)| json!({ "id": id, "path": held.path }))
            .collect();
        let mut event = json!({
            "eventType": "Download", "downloadId": job.download, "isUpgrade": !old.is_empty(),
        });
        let imported = json!({ "id": file, "path": path, "sourcePath": dropped });
        if arr.arr.profile == Profile::Radarr {
            event["movie"] = json!({ "id": media[0] });
            event["movieFile"] = imported;
        } else {
            event["series"] = json!({ "id": 1 });
            event["episodes"] = json!(ids(media));
            event["episodeFile"] = imported;
        }
        event["deletedFiles"] = json!(replaced);
        events.push(event);
        events
    }

    async fn exists(&self, job: &Job, n: usize) -> bool {
        self.db.item(job.files[n - 1]).await.unwrap().is_some()
    }

    /// The Arr's file ids by item, for the items of `job`.
    async fn owners(&self, arr: &FakeArr, job: &Job) -> Vec<Option<i64>> {
        let owners = self.db.owners(arr.arr.id).await.unwrap();
        let of = |item: &ItemId| {
            owners
                .iter()
                .find(|o| o.item == *item)
                .and_then(|o| o.file_id)
        };
        job.files.iter().map(of).collect()
    }

    async fn holds(&self) -> Vec<(ItemId, String, Vec<i64>)> {
        let holds = self.db.replacement_holds(None, None).await.unwrap();
        holds
            .into_iter()
            .map(|h| (h.item, h.reason, h.media))
            .collect()
    }

    async fn handoff(&self, job: &Job, n: usize) -> HandoffState {
        let file = self.db.torrent_file(job.files[n - 1]).await.unwrap();
        file.unwrap().handoff
    }

    /// Every hold looked at again, as after each discovery.
    async fn settle(&self, arr: &FakeArr) {
        self.discovery.settle_all(&[&arr.arr]).await;
    }

    async fn reconcile(&self, arr: &FakeArr) -> bool {
        self.discovery.discovered.send_replace(true);
        self.discovery
            .reconcile(vec![arr.arr.clone()])
            .await
            .is_empty()
    }

    /// The next step of the webhook worker for `arr`, as if every look were due.
    async fn step(&self, arr: &FakeArr) -> bool {
        for look in self.discovery.unproved.lock().unwrap().values_mut() {
            look.due_now();
        }
        let step = self.discovery.step(&self.db, arr.arr.id, Some(&arr.arr));
        step.await != webhook::Step::Failed
    }

    /// The Arr's library file `name` leads to file `n` of `job`, in the folder `library`.
    fn link(library: &std::path::Path, name: &str, job: &Job, n: usize) {
        let to = format!("/mnt/{}", job.files[n - 1].ids_path());
        let _ = std::fs::remove_file(library.join(name));
        std::os::unix::fs::symlink(to, library.join(name)).unwrap();
    }

    async fn save(&self, change: impl FnOnce(&mut crate::config::Settings)) {
        let mut store = self.discovery.config.write().await;
        let mut settings = store.settings().clone();
        change(&mut settings);
        store.save(settings).await.unwrap();
        drop(store);
    }

    async fn unmap_library(&self) {
        self.save(|settings| settings.imports.library_dirs.clear())
            .await;
    }

    /// A folder for the Arr's library, with plain files where [`filler`] put its files, so that
    /// nothing in it is unreadable.
    async fn full_library(&self, arr: &FakeArr) -> PathBuf {
        filler(self, arr).await;
        let library = self.map_library().await;
        for id in 1001..=1040 {
            std::fs::write(library.join(format!("{id}.mkv")), "").unwrap();
        }
        library
    }

    /// Makes the Arr's `/tv` a folder here.
    async fn map_library(&self) -> PathBuf {
        self.map_folder("/tv").await
    }

    async fn map_folder(&self, arr_path: &str) -> PathBuf {
        let root = self.dir.path().join("library");
        std::fs::create_dir_all(&root).unwrap();
        let mut store = self.discovery.config.write().await;
        let mut settings = store.settings().clone();
        settings.imports.library_dirs = vec![LibraryDir {
            path: root.display().to_string(),
            arr_path: arr_path.into(),
        }];
        store.save(settings).await.unwrap();
        drop(store);
        root
    }
}

fn ids(media: &[i64]) -> Vec<Value> {
    media.iter().map(|id| json!({ "id": id })).collect()
}

fn published(item: &Item, hash: u8) -> PublishedFile {
    let index = item.name.trim_end_matches(".mkv").parse().ok();
    PublishedFile {
        item: item.id,
        info_hash: infinidysk_core::InfoHash([hash; 20]),
        index,
        path: item.name.clone(),
        remote_id: "1".into(),
        remote_file_id: item.name.clone(),
        proof: Some("proof".into()),
    }
}

fn deleted(arr: &FakeArr, id: i64, held: &fake::Held, reason: &str) -> Value {
    let file = json!({ "id": id, "path": held.path });
    if arr.arr.profile == Profile::Radarr {
        return json!({
            "eventType": "MovieFileDelete", "deleteReason": reason,
            "movie": { "id": held.media[0] }, "movieFile": file,
        });
    }
    json!({
        "eventType": "EpisodeFileDelete", "deleteReason": reason, "series": { "id": 1 },
        "episodes": ids(&held.media), "episodeFile": file,
    })
}

/// All four directions, in both apps. Between the delete and the import nothing goes.
#[tokio::test(flavor = "multi_thread")]
async fn an_upgrade_keeps_the_old_file_until_the_new_one_is_proved() {
    for profile in [Profile::Sonarr, Profile::Radarr] {
        for rig in Rig::all(profile).await {
            let arr = &rig.arr;
            for (n, (from, to)) in [(true, true), (true, false), (false, true), (false, false)]
                .into_iter()
                .enumerate()
            {
                let base = i64::try_from(n).unwrap() * 10;
                let (hash, media) = (u8::try_from(n).unwrap() * 2 + 1, [base + 1]);
                let old = rig.of(from, &format!("old {n}"), hash, 1).await;
                let new = rig.of(to, &format!("new {n}"), hash + 1, 1).await;
                rig.import(arr, &old, 1, base + 1, &media, &[]).await;
                assert_eq!(rig.owners(arr, &old).await, [Some(base + 1)]);
                if !from {
                    assert_eq!(rig.handoff(&old, 1).await, HandoffState::Imported);
                }

                let events = Rig::import_events(arr, &new, 1, base + 2, &media, &[base + 1]);
                assert_eq!(events.len(), 2);
                rig.deliver(arr, &events[0]).await;
                assert_eq!(rig.owners(arr, &old).await, [None]);
                assert!(rig.exists(&old, 1).await, "{profile:?} {from} {to}");
                assert_eq!(
                    rig.holds().await,
                    [(old.files[0], UPGRADE.to_owned(), media.to_vec())]
                );
                assert!(!rig.db.delete_unowned(old.files[0]).await.unwrap());
                // Whatever asks in between finds nothing to end it with.
                arr.lib().files.remove(&(base + 2));
                rig.settle(arr).await;
                assert_eq!(rig.holds().await.len(), 1);
                let held = fake::Held {
                    path: format!("/tv/{}.mkv", base + 2),
                    media: media.to_vec(),
                };
                arr.lib().files.insert(base + 2, held);

                rig.deliver(arr, &events[1]).await;
                assert_eq!(rig.holds().await, [], "{profile:?} {from} {to}");
                assert_eq!(rig.owners(arr, &new).await, [Some(base + 2)]);
                // A Usenet file goes at once, a hosted one is left to its own cleanup.
                assert_eq!(rig.exists(&old, 1).await, !from);
                if !from {
                    assert_eq!(rig.handoff(&old, 1).await, HandoffState::Released);
                }
                assert!(rig.exists(&new, 1).await);

                // The same events again, and the first import long after: nothing changes.
                for event in &events {
                    rig.deliver(arr, event).await;
                }
                let late = json!({
                    "eventType": "Download", "downloadId": old.download,
                    "episodes": ids(&media), "movie": { "id": media[0] },
                    "episodeFile": { "id": base + 1, "path": format!("/tv/{}.mkv", base + 1),
                        "sourcePath": format!("/mnt/completed-symlinks/tv/{}/1.mkv", old.folder) },
                });
                rig.deliver(arr, &late).await;
                assert_eq!(rig.owners(arr, &new).await, [Some(base + 2)]);
                assert!(rig.exists(&new, 1).await, "{profile:?} {from} {to}");
                assert_eq!(rig.holds().await, []);
                if !from {
                    assert_eq!(rig.owners(arr, &old).await, [None], "a stale import");
                }
            }
            rig.close().await;
        }
    }
}

/// An install without torrents keeps its rules, call for call.
#[tokio::test(flavor = "multi_thread")]
async fn an_arr_without_torrents_replaces_at_once_and_asks_nothing() {
    for rig in Rig::all(Profile::Sonarr).await {
        let arr = &rig.arr;
        rig.know(arr, true, false);
        let (old, new) = (rig.usenet("old", 1).await, rig.usenet("new", 1).await);
        rig.import(arr, &old, 1, 1, &[1], &[]).await;
        let events = Rig::import_events(arr, &new, 1, 2, &[1], &[1]);
        rig.deliver(arr, &events[0]).await;
        assert!(!rig.exists(&old, 1).await);
        rig.deliver(arr, &events[1]).await;
        assert_eq!(rig.owners(arr, &new).await, [Some(2)]);
        assert_eq!(rig.holds().await, []);
        assert_eq!(arr.lib().calls, 0, "every event named what it needed");
        // A hash is another client's download to it.
        let foreign = json!({
            "eventType": "Download", "downloadId": "AB".repeat(20),
            "episodeFile": { "id": 3, "path": "/tv/3.mkv",
                "sourcePath": "/mnt/completed-symlinks/tv/new/1.mkv" },
        });
        rig.deliver(arr, &foreign).await;
        assert_eq!(rig.owners(arr, &new).await, [Some(2)]);
        assert_eq!(arr.lib().calls, 0);
        rig.close().await;
    }
}

/// One file for two episodes stays until both have another, from whatever jobs.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_for_several_episodes_waits_for_all_of_them() {
    for rig in Rig::all(Profile::Sonarr).await {
        let arr = &rig.arr;
        let old = rig.usenet("old", 1).await;
        rig.import(arr, &old, 1, 1, &[1, 2], &[]).await;
        let first = rig.hosted("first", 1, 1).await;
        rig.import(arr, &first, 1, 2, &[1], &[1]).await;
        assert_eq!(
            rig.holds().await,
            [(old.files[0], "upgrade".into(), vec![1, 2])]
        );
        assert_eq!(
            rig.owners(arr, &first).await,
            [Some(2)],
            "it counts already"
        );
        assert!(rig.exists(&old, 1).await);
        // The delete is lost, and only the import tells what went. The history still knows
        // both episodes.
        let second = rig.usenet("second", 1).await;
        rig.import(arr, &second, 1, 3, &[2], &[]).await;
        assert_eq!(rig.holds().await, []);
        assert!(!rig.exists(&old, 1).await);

        let pack = rig.hosted("pack", 2, 1).await;
        rig.import(arr, &pack, 1, 4, &[3, 4], &[]).await;
        let next = rig.usenet("next", 1).await;
        let events = Rig::import_events(arr, &next, 1, 5, &[3], &[4]);
        rig.deliver(arr, &events[1]).await;
        assert_eq!(
            rig.holds().await,
            [(pack.files[0], "upgrade".into(), vec![3, 4])]
        );
        rig.close().await;
    }
}

/// A replacement with an open fault or an absence proves nothing until that is resolved. Then
/// the old file goes, unless somebody put its library link back.
#[tokio::test(flavor = "multi_thread")]
async fn a_hosted_replacement_that_fails_does_not_end_the_hold() {
    for rig in Rig::all(Profile::Sonarr).await {
        let arr = &rig.arr;
        let (old, new) = (rig.usenet("old", 1).await, rig.hosted("new", 1, 1).await);
        rig.import(arr, &old, 1, 1, &[1], &[]).await;
        let file = rig.db.torrent_file(new.files[0]).await.unwrap().unwrap();
        let failed = FailedRead {
            generation: file.generation,
            range: None,
            proof: None,
            kind: FaultKind::Unavailable,
            reason: "no bytes",
            at: now_ms(),
        };
        rig.db
            .record_torrent_fault(new.files[0], &failed)
            .await
            .unwrap();
        rig.import(arr, &new, 1, 2, &[1], &[1]).await;
        assert_eq!(
            rig.owners(arr, &new).await,
            [Some(2)],
            "it is imported all the same"
        );
        rig.settle(arr).await;
        assert!(rig.exists(&old, 1).await);
        assert_eq!(rig.holds().await.len(), 1);
        rig.db
            .clear_torrent_fault(new.files[0], file.generation, now_ms())
            .await
            .unwrap();
        // An Arr that does not answer proves nothing either.
        arr.lib().down = true;
        rig.settle(arr).await;
        assert_eq!(rig.holds().await.len(), 1);
        arr.lib().down = false;
        let library = rig.map_library().await;
        Rig::link(&library, "1.mkv", &old, 1);
        Rig::link(&library, "2.mkv", &new, 1);
        rig.settle(arr).await;
        assert_eq!(rig.holds().await, []);
        assert!(rig.exists(&old, 1).await, "its link leads to it");
        rig.close().await;
    }
}

/// Each Arr speaks for itself, and a file goes with its last owner.
#[tokio::test(flavor = "multi_thread")]
async fn two_arrs_share_a_file_and_let_go_apart() {
    for rig in Rig::all(Profile::Sonarr).await {
        let (one, two) = (
            &rig.arr,
            FakeArr::start("more series", Profile::Sonarr).await,
        );
        rig.know(&two, true, true);
        let (old, new) = (rig.usenet("old", 1).await, rig.hosted("new", 1, 1).await);
        rig.import(one, &old, 1, 1, &[1], &[]).await;
        rig.import(&two, &old, 1, 1, &[1], &[]).await;
        // The other Arr sent this torrent, so its hash means nothing to the second one.
        rig.import(&two, &new, 1, 2, &[1], &[1]).await;
        assert_eq!(rig.owners(&two, &new).await, [None]);
        assert_eq!(rig.holds().await.len(), 1);
        rig.import(one, &new, 1, 2, &[1], &[1]).await;
        assert_eq!(rig.owners(one, &new).await, [Some(2)]);
        assert_eq!(rig.holds().await.len(), 1, "that of the second Arr");
        assert!(rig.exists(&old, 1).await);

        let own = rig.hosted_for(Some(&two), "own", 2, 1).await;
        rig.import(&two, &own, 1, 3, &[1], &[]).await;
        assert_eq!(rig.holds().await, []);
        assert!(!rig.exists(&old, 1).await);
        rig.close().await;
    }
}

/// A torrent that was removed and added again has two jobs with one download id.
#[tokio::test(flavor = "multi_thread")]
async fn a_hash_means_the_job_the_file_came_from_or_none() {
    for rig in Rig::all(Profile::Sonarr).await {
        let arr = &rig.arr;
        let (first, again) = (
            rig.hosted("pack", 1, 2).await,
            rig.hosted("pack (2)", 1, 2).await,
        );
        assert_eq!(first.download, again.download);
        rig.import(arr, &again, 2, 1, &[1], &[]).await;
        rig.import(arr, &first, 1, 2, &[2], &[]).await;
        assert_eq!(rig.owners(arr, &again).await, [None, Some(1)]);
        assert_eq!(rig.owners(arr, &first).await, [Some(2), None]);
        // From a path that fits neither, nobody can say whose it is.
        let lost = json!({
            "eventType": "Download", "downloadId": first.download, "episodes": ids(&[3]),
            "episodeFile": { "id": 3, "path": "/tv/3.mkv", "sourcePath": "/elsewhere/1.mkv" },
        });
        arr.import(&first.download, "/elsewhere/1.mkv", 3, "/tv/3.mkv", &[3]);
        rig.deliver(arr, &lost).await;
        assert_eq!(rig.owners(arr, &again).await, [None, Some(1)]);
        assert_eq!(rig.owners(arr, &first).await, [Some(2), None]);
        // The daily look reads the same history and guesses as little.
        assert!(rig.reconcile(arr).await);
        assert_eq!(rig.owners(arr, &again).await, [None, Some(1)]);
        assert_eq!(rig.handoff(&first, 2).await, HandoffState::Pending);
        // The id of our job, which the Arr cannot have, proves nothing.
        let mut job = rig.hosted("another pack", 2, 1).await;
        job.download = job.id.to_string();
        rig.import(arr, &job, 1, 4, &[4], &[]).await;
        assert!(rig.reconcile(arr).await);
        assert_eq!(rig.owners(arr, &job).await, [None]);
        assert_eq!(rig.handoff(&job, 1).await, HandoffState::Pending);
        rig.close().await;
    }
}

/// The history keeps the path a file was imported to. After a rename its id still tells which
/// episodes it served.
#[tokio::test(flavor = "multi_thread")]
async fn a_renamed_file_is_held_for_all_its_episodes() {
    for rig in Rig::all(Profile::Sonarr).await {
        let arr = &rig.arr;
        // Found by the daily look, so no event told what it serves.
        let old = rig.usenet("old", 1).await;
        Rig::import_events(arr, &old, 1, 1, &[1, 2], &[]);
        assert!(rig.reconcile(arr).await);
        arr.lib().files.get_mut(&1).unwrap().path = "/tv/new name.mkv".into();
        let renamed = json!({
            "eventType": "Rename",
            "renamedEpisodeFiles": [
                { "id": 1, "path": "/tv/new name.mkv", "previousPath": "/tv/1.mkv" },
            ],
        });
        rig.deliver(arr, &renamed).await;
        let new = rig.hosted("new", 1, 1).await;
        let events = Rig::import_events(arr, &new, 1, 2, &[1], &[1]);
        // Only the import tells of it, and it is about the first episode.
        rig.deliver(arr, &events[1]).await;
        assert_eq!(
            rig.holds().await,
            [(old.files[0], "upgrade".into(), vec![1, 2])]
        );
        assert!(rig.exists(&old, 1).await);
        rig.close().await;
    }
}

/// An episode the Arr no longer knows needs no replacement. Its old file goes, unless somebody
/// put the library link back after the upgrade failed.
#[tokio::test(flavor = "multi_thread")]
async fn a_hold_ends_when_the_arr_forgets_the_episode() {
    for put_back in [false, true] {
        for rig in Rig::all(Profile::Sonarr).await {
            let arr = &rig.arr;
            let old = rig.usenet("old", 1).await;
            rig.import(arr, &old, 1, 1, &[1], &[]).await;
            let held = arr.lib().files[&1].clone();
            arr.remove(1);
            rig.deliver(arr, &deleted(arr, 1, &held, "upgrade")).await;
            rig.settle(arr).await;
            assert!(rig.exists(&old, 1).await, "it has no file for it yet");
            if put_back {
                Rig::link(&rig.map_library().await, "1.mkv", &old, 1);
            }
            arr.lib().media.clear();
            rig.settle(arr).await;
            assert_eq!(rig.holds().await, []);
            assert_eq!(rig.exists(&old, 1).await, put_back);
            rig.close().await;
        }
    }
}

/// The Arr lost its record of a file and lists it again under a new id. Its link still leads to
/// the held file, so that is no replacement.
#[tokio::test(flavor = "multi_thread")]
async fn a_held_file_the_arr_finds_again_is_its_own_again() {
    for rig in Rig::all(Profile::Sonarr).await {
        let arr = &rig.arr;
        let library = rig.map_library().await;
        for usenet in [true, false] {
            let old = rig.of(usenet, &format!("old {usenet}"), 1, 1).await;
            let (file, media) = (10 + i64::from(usenet), 1 + i64::from(usenet));
            Rig::link(&library, &format!("{file}.mkv"), &old, 1);
            rig.import(arr, &old, 1, file, &[media], &[]).await;
            let held = arr.lib().files[&file].clone();
            arr.remove(file);
            rig.deliver(arr, &deleted(arr, file, &held, "upgrade"))
                .await;
            assert_eq!(rig.holds().await.len(), 1);
            arr.lib().files.insert(file + 100, held);
            rig.settle(arr).await;
            assert_eq!(rig.holds().await, []);
            assert_eq!(rig.owners(arr, &old).await, [Some(file + 100)]);
            assert!(rig.exists(&old, 1).await);
        }
        rig.close().await;
    }
}

/// An import whose event was lost, and one by hand that names no download, end the hold when
/// the link of the new file leads to a file of ours.
#[tokio::test(flavor = "multi_thread")]
async fn a_link_proves_a_replacement_nobody_told_of() {
    for rig in Rig::all(Profile::Sonarr).await {
        let arr = &rig.arr;
        let library = rig.map_library().await;
        for (n, usenet) in [(1_u8, true), (2, false)] {
            let old = rig.usenet(&format!("old {n}"), 1).await;
            let new = rig.of(usenet, &format!("new {n}"), n, 1).await;
            let media = i64::from(n);
            rig.import(arr, &old, 1, media, &[media], &[]).await;
            let file = media + 100;
            let events = Rig::import_events(arr, &new, 1, file, &[media], &[media]);
            rig.deliver(arr, &events[0]).await;
            // The other event is lost. The file was renamed since, or its history is gone.
            arr.lib().files.get_mut(&file).unwrap().path = format!("/tv/renamed {n}.mkv");
            if usenet {
                arr.lib().history.clear();
            }
            Rig::link(&library, &format!("renamed {n}.mkv"), &new, 1);
            rig.settle(arr).await;
            assert_eq!(rig.holds().await, []);
            assert!(!rig.exists(&old, 1).await);
            assert_eq!(rig.owners(arr, &new).await, [Some(file)]);
            let jobs = rig.db.owner_jobs(new.files[0]).await.unwrap();
            assert_eq!(jobs, [(arr.arr.id, new.id)]);
        }
        rig.close().await;
    }
}

/// Library files of `arr`, enough that one loss is no reason to ask a person.
async fn filler(rig: &Rig, arr: &FakeArr) {
    let library = rig.usenet("library", 40).await;
    for n in 1..=40 {
        let id = 1000 + i64::try_from(n).unwrap();
        Rig::import_events(arr, &library, n, id, &[id], &[]);
    }
}

/// `new` takes the place of the Arr's file `old` at the same library path, as file `file`. No
/// event of it arrives.
fn upgrade_in_place(arr: &FakeArr, new: &Job, old: i64, file: i64) {
    let held = arr.lib().files[&old].clone();
    let dropped = format!("/mnt/completed-symlinks/tv/{}/1.mkv", new.folder);
    arr.import(&new.download, &dropped, file, &held.path, &held.media);
    arr.remove(old);
}

/// An upgrade to the same library path, of which no event arrived, takes the old file where the
/// link proves it. Without library folders, and for an Arr without torrents, the old file stays.
#[tokio::test(flavor = "multi_thread")]
async fn the_daily_look_finds_an_upgrade_at_the_same_path() {
    for rig in Rig::all(Profile::Sonarr).await {
        let arr = &rig.arr;
        filler(&rig, arr).await;
        let mut library = None;
        for (n, torrents, mapped) in [(1, true, false), (2, false, true), (3, true, true)] {
            if mapped {
                library = Some(rig.map_library().await);
                // What is not there cannot be read.
                for id in 1001..=1040 {
                    std::fs::write(rig.dir.path().join(format!("library/{id}.mkv")), "").unwrap();
                }
            }
            rig.know(arr, true, torrents);
            let old = rig.usenet(&format!("old {n}"), 1).await;
            rig.import(arr, &old, 1, n, &[n], &[]).await;
            assert!(rig.reconcile(arr).await);
            let new = rig.usenet(&format!("new {n}"), 1).await;
            upgrade_in_place(arr, &new, n, n + 10);
            if let Some(library) = &library {
                Rig::link(library, &format!("{n}.mkv"), &new, 1);
            }
            assert!(rig.reconcile(arr).await);
            assert_eq!(rig.owners(arr, &new).await, [Some(n + 10)]);
            let goes = torrents && mapped;
            assert_eq!(rig.exists(&old, 1).await, !goes, "{torrents} {mapped}");
            assert_eq!(rig.holds().await, []);
        }
        rig.close().await;
    }
}

/// The record of an owner can name the wrong file: two at one path, and the Arr lists that path
/// under a new id. The older one takes the id. Only the link tells which of them is in use.
#[tokio::test(flavor = "multi_thread")]
async fn a_wrong_owner_never_takes_the_file_in_use() {
    for mapped in [false, true] {
        for rig in Rig::all(Profile::Sonarr).await {
            let arr = &rig.arr;
            rig.know(arr, true, false);
            let library = mapped.then_some(rig.full_library(arr).await);
            if !mapped {
                rig.unmap_library().await;
            }
            let (old, new) = (rig.usenet("old", 1).await, rig.usenet("new", 1).await);
            rig.import(arr, &old, 1, 1, &[1], &[]).await;
            upgrade_in_place(arr, &new, 1, 2);
            let link = |name: &str| {
                if let Some(library) = &library {
                    Rig::link(library, name, &new, 1);
                }
            };
            link("1.mkv");
            assert!(rig.reconcile(arr).await);
            let held = arr.lib().files[&2].clone();
            arr.remove(2);
            arr.lib().files.insert(77, held);
            assert!(rig.reconcile(arr).await);
            // As it happens in a released install, whichever row comes first.
            for (job, file) in [(&old, 77), (&new, 2)] {
                let item = job.files[0].0.simple().to_string();
                let id = if rig.postgres.is_some() {
                    format!("'{}'", job.files[0].0)
                } else {
                    format!("X'{item}'")
                };
                let sql = format!("UPDATE arr_owners SET file_id = {file} WHERE item_id = {id}");
                run(&rig, &sql).await;
            }
            assert_eq!(rig.owners(arr, &old).await, [Some(77)]);
            assert_eq!(rig.owners(arr, &new).await, [Some(2)]);

            // Now the person adds a torrent client.
            rig.know(arr, true, true);
            assert!(rig.reconcile(arr).await);
            assert!(rig.exists(&new, 1).await, "{mapped}: it is the one in use");
            assert_eq!(rig.holds().await, []);
            if !mapped {
                assert!(rig.exists(&old, 1).await);
                rig.close().await;
                continue;
            }

            // A new name for the file moves the wrong record, so the right one has neither the
            // id nor the path of a file. Its link still says what it is.
            arr.lib().files.get_mut(&77).unwrap().path = "/tv/renamed.mkv".into();
            std::fs::remove_file(library.as_ref().unwrap().join("1.mkv")).unwrap();
            link("renamed.mkv");
            let renamed = json!({
                "eventType": "Rename",
                "renamedEpisodeFiles": [
                    { "id": 77, "path": "/tv/renamed.mkv", "previousPath": "/tv/1.mkv" },
                ],
            });
            rig.deliver(arr, &renamed).await;
            for _ in 0..2 {
                assert!(rig.reconcile(arr).await);
                assert!(rig.exists(&new, 1).await, "the link leads to it");
                assert_eq!(rig.owners(arr, &new).await, [Some(77)]);
                assert_eq!(rig.holds().await, []);
            }
            assert!(!rig.exists(&old, 1).await, "nothing uses it");
            rig.close().await;
        }
    }
}

/// A file that came with a library names no download, so nobody knows its episode. When the Arr
/// lists it under another id and another name, only the link tells that it is still there.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_listed_anew_is_found_by_its_link() {
    for torrents in [false, true] {
        for rig in Rig::all(Profile::Sonarr).await {
            let arr = &rig.arr;
            rig.know(arr, true, torrents);
            let library = rig.full_library(arr).await;
            let one = rig.usenet("one", 1).await;
            Rig::link(&library, "1.mkv", &one, 1);
            rig.import(arr, &one, 1, 1, &[1], &[]).await;
            assert!(rig.reconcile(arr).await);
            // Somebody renamed it on disk, and the Arr found it.
            move_file(arr, |name| library.join(name), 1, "by hand.mkv");
            let held = arr.lib().files.remove(&1).unwrap();
            arr.lib().files.insert(77, held);
            assert!(rig.reconcile(arr).await);
            assert!(rig.exists(&one, 1).await);
            assert_eq!(rig.owners(arr, &one).await, [Some(77)]);
            // Taken out of the Arr with its files left, it stays as long as they do.
            arr.remove(77);
            assert!(rig.reconcile(arr).await);
            assert!(rig.exists(&one, 1).await);
            std::fs::remove_file(library.join("by hand.mkv")).unwrap();
            assert!(rig.reconcile(arr).await);
            assert!(!rig.exists(&one, 1).await, "nothing leads to it");
            rig.close().await;
        }
    }
    for rig in Rig::all(Profile::Sonarr).await {
        let arr = &rig.arr;
        let library = rig.full_library(arr).await;
        assert!(rig.reconcile(arr).await);
        let (found, gone) = (rig.usenet("found", 1).await, rig.usenet("gone", 1).await);
        for (job, file) in [(&found, 1), (&gone, 2)] {
            let path = format!("/tv/{file}.mkv");
            let own = rig
                .db
                .record_owner(arr.arr.id, job.files[0], Some(file), &path, None);
            own.await.unwrap();
        }
        arr.import("unknown", "/x/1.mkv", 71, "/tv/another name.mkv", &[1]);
        Rig::link(&library, "another name.mkv", &found, 1);
        // While something is on its way, the lost one waits.
        arr.lib().queue = vec![json!({
            "id": 1, "title": "next", "downloadId": "another", "downloadClient": "torrents",
            "status": "downloading", "trackedDownloadState": "downloading", "episodeId": 4,
        })];
        assert!(rig.reconcile(arr).await);
        assert_eq!(rig.owners(arr, &found).await, [Some(71)]);
        assert_eq!(
            rig.holds().await,
            [(gone.files[0], "missing".into(), vec![])]
        );
        // The Arr finds that one as well. Nothing but a look at the links shows it.
        arr.lib().queue.clear();
        arr.import("unknown", "/x/2.mkv", 72, "/tv/a third name.mkv", &[2]);
        Rig::link(&library, "a third name.mkv", &gone, 1);
        rig.settle(arr).await;
        assert_eq!(rig.holds().await.len(), 1);
        assert!(rig.reconcile(arr).await);
        assert_eq!(rig.holds().await, []);
        assert_eq!(rig.owners(arr, &gone).await, [Some(72)]);
        assert!(rig.exists(&found, 1).await && rig.exists(&gone, 1).await);
        std::fs::remove_file(library.join("a third name.mkv")).unwrap();
        arr.remove(72);
        assert!(rig.reconcile(arr).await);
        assert_eq!(rig.holds().await, []);
        assert!(!rig.exists(&gone, 1).await, "nothing leads to it");
        assert!(rig.exists(&found, 1).await);
        rig.close().await;
    }
}

/// Many files are listed anew at once while no link can be seen, so a person is asked. What the
/// links lead to by the time they answer stays, for every Arr.
#[tokio::test(flavor = "multi_thread")]
async fn a_confirmed_loss_spares_what_the_library_links_to() {
    for torrents in [false, true] {
        for rig in Rig::all(Profile::Sonarr).await {
            let arr = &rig.arr;
            rig.know(arr, true, torrents);
            let library = rig.full_library(arr).await;
            let job = rig.usenet("season", 3).await;
            for n in 1..=3_u8 {
                Rig::link(&library, &format!("{n}.mkv"), &job, n.into());
                rig.import(arr, &job, n.into(), n.into(), &[n.into()], &[])
                    .await;
            }
            assert!(rig.reconcile(arr).await);
            rig.unmap_library().await;
            for n in 1..=3 {
                move_file(arr, |name| library.join(name), n, &format!("new {n}.mkv"));
                let held = arr.lib().files.remove(&n).unwrap();
                arr.lib().files.insert(70 + n, held);
            }
            rig.reconcile(arr).await;
            let held = rig.discovery.held().await;
            assert_eq!((held.len(), held[0].files.len()), (1, 3));
            rig.map_library().await;
            std::fs::remove_file(library.join("new 3.mkv")).unwrap();
            arr.remove(73);
            // One is not listed any more, but its old link is still there.
            std::fs::rename(library.join("new 2.mkv"), library.join("2.mkv")).unwrap();
            arr.remove(72);
            let confirmed = rig.discovery.confirm_held(arr.arr.id, held[0].at_ms);
            assert_eq!(confirmed.await, Ok(Some(1)), "{torrents}");
            assert!(rig.exists(&job, 1).await && rig.exists(&job, 2).await);
            assert!(!rig.exists(&job, 3).await);
            rig.close().await;
        }
    }
}

/// A series is taken out of the Arr with its files left, and added again: a new path, and an id
/// that we know another file by. While its new place cannot be seen here, nobody can tell that it
/// is the file we miss. Without torrents the released rule holds, see `webhook/reused_ids.rs`.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_added_anew_out_of_sight_waits_for_a_person() {
    for seen in ["all", "part away", "another root", "no folders"] {
        for rig in Rig::all(Profile::Sonarr).await {
            let arr = &rig.arr;
            rig.know(arr, true, true);
            let library = rig.full_library(arr).await;
            let part = (library.join("part"), library.with_extension("part"));
            std::fs::create_dir(&part.0).unwrap();
            let one = rig.usenet("one", 1).await;
            Rig::link(&library, "part/1.mkv", &one, 1);
            let dropped = "/mnt/completed-symlinks/tv/one/1.mkv";
            arr.import(&one.download, dropped, 1, "/tv/part/1.mkv", &[1]);
            assert!(rig.reconcile(arr).await);
            assert_eq!(rig.owners(arr, &one).await, [Some(1)]);

            move_file(arr, |name| library.join(name), 1, "part/b.mkv");
            let mut held = arr.lib().files[&1].clone();
            arr.remove(1);
            arr.lib().history.clear();
            match seen {
                "part away" => std::fs::rename(&part.0, &part.1).unwrap(),
                "another root" => held.path = "/other/b.mkv".to_owned(),
                "no folders" => rig.unmap_library().await,
                _ => {}
            }
            let other = arr.lib().files.insert(1040, held).unwrap();
            arr.lib().files.insert(5000, other);
            assert!(rig.reconcile(arr).await);
            let case = seen;
            let waiting = rig.discovery.held().await;
            if seen == "no folders" {
                assert!(!rig.exists(&one, 1).await, "{case}: as ever");
                assert!(waiting.is_empty(), "{case}");
                rig.close().await;
                continue;
            }
            assert!(rig.exists(&one, 1).await, "{case}: in use");
            assert_eq!(waiting.len(), usize::from(seen != "all"), "{case}");
            if let Some(waiting) = waiting.first() {
                let confirm = rig.discovery.confirm_held(arr.arr.id, waiting.at_ms);
                let answer = confirm.await;
                if seen == "another root" {
                    assert_eq!(answer, Ok(Some(1)), "{case}: only they can know");
                    assert!(!rig.exists(&one, 1).await, "{case}");
                    rig.close().await;
                    continue;
                }
                assert!(answer.unwrap_err().contains("cannot be found"), "{case}");
                std::fs::rename(&part.1, &part.0).unwrap();
                assert!(rig.reconcile(arr).await);
                assert!(rig.discovery.held().await.is_empty());
            }
            assert!(rig.exists(&one, 1).await, "{case}");
            assert_eq!(rig.owners(arr, &one).await, [Some(1040)], "{case}");
            rig.close().await;
        }
    }
}

/// An empty library folder says nothing about an Arr that has no file in it.
#[tokio::test(flavor = "multi_thread")]
async fn an_empty_library_folder_stops_only_the_arrs_that_use_it() {
    for torrents in [false, true] {
        for rig in Rig::all(Profile::Sonarr).await {
            let arr = &rig.arr;
            rig.know(arr, true, torrents);
            let library = rig.full_library(arr).await;
            let films = rig.dir.path().join("films");
            std::fs::create_dir(&films).unwrap();
            rig.save(|settings| {
                settings.imports.library_dirs.push(LibraryDir {
                    path: films.display().to_string(),
                    arr_path: "/films".to_owned(),
                });
            })
            .await;
            let job = rig.usenet("job", 2).await;
            for n in [1_u8, 2] {
                Rig::link(&library, &format!("{n}.mkv"), &job, n.into());
                rig.import(arr, &job, n.into(), n.into(), &[n.into()], &[])
                    .await;
            }
            assert!(rig.reconcile(arr).await);
            let remove = |n: i64| {
                arr.remove(n);
                std::fs::remove_file(library.join(format!("{n}.mkv"))).unwrap();
            };
            remove(1);
            assert!(rig.reconcile(arr).await, "{torrents}");
            assert!(!rig.exists(&job, 1).await, "{torrents}");
            // One of its own files is in there.
            let path = "/films/1001.mkv".to_owned();
            arr.lib().files.get_mut(&1001).unwrap().path = path;
            remove(2);
            assert!(!rig.reconcile(arr).await, "{torrents}");
            assert!(rig.exists(&job, 2).await, "{torrents}");
            rig.close().await;
        }
    }
}

/// Whatever the records say, a held file stays while the library entry of the Arr's current file
/// leads to it, or cannot be read now.
#[tokio::test(flavor = "multi_thread")]
async fn a_held_file_stays_while_the_link_leads_to_it() {
    for rig in Rig::all(Profile::Sonarr).await {
        let arr = &rig.arr;
        let library = rig.map_library().await;
        let (old, new) = (rig.usenet("old", 1).await, rig.usenet("new", 1).await);
        arr.import(&new.download, "/x/1.mkv", 77, "/tv/1.mkv", &[1]);
        // The record gives the file of the new item to the old one.
        for (job, file) in [(&old, 77), (&new, 2)] {
            let (item, path) = (job.files[0], "/tv/1.mkv");
            let own = rig
                .db
                .record_owner(arr.arr.id, item, Some(file), path, Some(job.id));
            own.await.unwrap();
        }
        let hold = async || {
            let owners = rig.db.owners(arr.arr.id).await.unwrap();
            let owner = owners.into_iter().find(|o| o.item == new.files[0]).unwrap();
            let why = infinidysk_db::Superseded {
                kind: "episode",
                media: &[1],
                reason: MISSING,
                at: now_ms(),
            };
            let held = rig.db.hold_owner(arr.arr.id, &owner, None, &why).await;
            assert!(held.unwrap().is_some());
        };
        hold().await;
        // Nothing can be read at the path of the Arr's file.
        rig.settle(arr).await;
        assert_eq!(rig.holds().await.len(), 1);
        assert!(rig.exists(&new, 1).await);
        Rig::link(&library, "1.mkv", &new, 1);
        rig.settle(arr).await;
        assert_eq!(rig.holds().await, [], "the Arr has the file itself");
        assert!(rig.exists(&new, 1).await && rig.exists(&old, 1).await);
        assert_eq!(rig.owners(arr, &new).await, [Some(77)], "put right");
        assert_eq!(rig.owners(arr, &old).await, [None]);
        // Taken from the Arr by its file id, which the Arr has all the same.
        hold().await;
        rig.settle(arr).await;
        assert_eq!(rig.holds().await, []);
        assert_eq!(rig.owners(arr, &new).await, [Some(77)]);
        rig.close().await;
    }
}

/// How much of the library can be seen while an event comes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Seen {
    All,
    /// No library folder is in the settings.
    Nothing,
    /// The folder is not mounted.
    Away,
    /// Only the part of it that holds the other file.
    PartAway,
}

fn renamed(id: i64, from: &str, to: &str) -> Value {
    json!({
        "eventType": "Rename",
        "renamedEpisodeFiles": [{ "id": id, "path": to, "previousPath": from }],
    })
}

/// The Arr moves its library file `id` to `to`. `disk` tells where a library file is here.
fn move_file(arr: &FakeArr, disk: impl Fn(&str) -> PathBuf, id: i64, to: &str) -> Value {
    let new = format!("/tv/{to}");
    let mut lib = arr.lib();
    let from = std::mem::replace(&mut lib.files.get_mut(&id).unwrap().path, new.clone());
    drop(lib);
    std::fs::rename(disk(from.trim_start_matches("/tv/")), disk(to)).unwrap();
    renamed(id, &from, &new)
}

/// An Arr with a new database numbers its files anew. An event about one file then names the id
/// we know another by. That one is in use, and no event may cost it, whatever can be seen.
#[tokio::test(flavor = "multi_thread")]
async fn an_event_never_takes_a_file_by_an_id_that_moved() {
    // What the Arr does to episode 1, and whether the daily look comes before that.
    let events = [
        ("upgrade", false),
        ("upgrade", true),
        ("manual", false),
        ("rename", false),
        ("rename in use", false),
    ];
    for torrents in [false, true] {
        for (what, looked) in events {
            for seen in [Seen::All, Seen::Nothing, Seen::Away, Seen::PartAway] {
                if !torrents && what == "rename in use" && seen == Seen::Nothing {
                    continue; // As released, nothing tells without a library folder.
                }
                for rig in Rig::all(Profile::Sonarr).await {
                    let arr = &rig.arr;
                    rig.know(arr, true, torrents);
                    let library = rig.full_library(arr).await;
                    std::fs::create_dir(library.join("part")).unwrap();
                    let (one, two) = (rig.usenet("one", 1).await, rig.usenet("two", 1).await);
                    for (job, n, name) in [(&one, 1, "1.mkv"), (&two, 2, "part/2.mkv")] {
                        Rig::link(&library, name, job, 1);
                        let dropped = format!("/mnt/completed-symlinks/tv/{}/1.mkv", job.folder);
                        arr.import(&job.download, &dropped, n, &format!("/tv/{name}"), &[n]);
                    }
                    // Now all have owners, see `filler`.
                    assert!(rig.reconcile(arr).await);
                    if seen == Seen::Nothing {
                        rig.unmap_library().await;
                    }
                    {
                        let mut lib = arr.lib();
                        let (a, b) = (lib.files[&1].clone(), lib.files[&2].clone());
                        lib.files.insert(1, b);
                        lib.files.insert(2, a);
                        lib.history.clear();
                    }
                    if looked {
                        assert!(rig.reconcile(arr).await);
                    }
                    let hide = match seen {
                        Seen::Away => Some((library.clone(), library.with_extension("away"))),
                        Seen::PartAway => {
                            Some((library.join("part"), library.with_extension("part")))
                        }
                        Seen::All | Seen::Nothing => None,
                    };
                    if let Some((from, to)) = &hide {
                        std::fs::rename(from, to).unwrap();
                    }
                    // The Arr sees all of its library, also what is away here.
                    let disk = |name: &str| match (&hide, name.strip_prefix("part/")) {
                        (Some((_, part)), Some(inner)) if seen == Seen::PartAway => {
                            part.join(inner)
                        }
                        (Some((_, away)), _) if seen == Seen::Away => away.join(name),
                        _ => library.join(name),
                    };
                    let gone = |id: i64| {
                        let held = arr.lib().files[&id].clone();
                        std::fs::remove_file(disk(held.path.trim_start_matches("/tv/"))).unwrap();
                        arr.remove(id);
                        deleted(arr, id, &held, "manual")
                    };
                    match what {
                        "upgrade" => {
                            let new = rig.usenet("new", 1).await;
                            std::fs::remove_file(disk("1.mkv")).unwrap();
                            Rig::link(&disk(""), "3.mkv", &new, 1);
                            rig.import(arr, &new, 1, 3, &[1], &[2]).await;
                            assert_eq!(rig.owners(arr, &new).await, [Some(3)]);
                        }
                        "manual" => rig.deliver(arr, &gone(2)).await,
                        "rename" => {
                            let event = move_file(arr, disk, 2, "moved.mkv");
                            rig.deliver(arr, &event).await;
                            rig.deliver(arr, &gone(2)).await;
                        }
                        _ => {
                            // The file in use moves, and then the other one goes.
                            let event = move_file(arr, disk, 1, "part/moved.mkv");
                            rig.deliver(arr, &event).await;
                            rig.deliver(arr, &gone(2)).await;
                        }
                    }
                    let case = format!("torrents {torrents}, {what}, looked {looked}, {seen:?}");
                    assert!(rig.exists(&two, 1).await, "{case}: in use");
                    if let Some((from, to)) = &hide {
                        std::fs::rename(to, from).unwrap();
                    }
                    for _ in 0..3 {
                        assert!(rig.reconcile(arr).await, "{case}");
                        assert!(rig.exists(&two, 1).await, "{case}: after the daily look");
                    }
                    if seen != Seen::Nothing {
                        // The links put the ids right.
                        assert_eq!(rig.owners(arr, &two).await, [Some(1)], "{case}");
                        // As released, it can stay where only torrents make us look closer.
                        assert!(
                            !torrents || !rig.exists(&one, 1).await,
                            "{case}: its Arr let it go"
                        );
                        assert_eq!(rig.holds().await, []);
                    }
                    rig.close().await;
                }
            }
        }
    }
}

/// The same, while a third file has taken the place of the one in use, and then a fourth. The
/// events before the torrent login leave its record behind: they follow a rename by id and path
/// together.
#[tokio::test(flavor = "multi_thread")]
async fn an_id_that_moved_takes_no_file_whose_place_another_has() {
    for rig in Rig::all(Profile::Sonarr).await {
        let arr = &rig.arr;
        rig.know(arr, true, false);
        let library = rig.map_library().await;
        let job = rig.usenet("files", 4).await;
        for n in 1..=4_u8 {
            Rig::link(&library, &format!("{n}.mkv"), &job, n.into());
            let file = i64::from(n);
            rig.import(arr, &job, n.into(), file, &[file], &[]).await;
        }
        {
            let mut lib = arr.lib();
            let (a, b) = (lib.files[&1].clone(), lib.files[&2].clone());
            lib.files.insert(1, b);
            lib.files.insert(2, a);
        }
        for (id, to) in [(2, "moved.mkv"), (3, "1.mkv")] {
            let event = move_file(arr, |name| library.join(name), id, to);
            rig.deliver(arr, &event).await;
        }
        rig.know(arr, true, true);
        let held = arr.lib().files[&1].clone();
        std::fs::remove_file(library.join("2.mkv")).unwrap();
        arr.remove(1);
        rig.deliver(arr, &deleted(arr, 1, &held, "manual")).await;
        assert!(rig.exists(&job, 1).await, "in use");
        // The event of the third file comes once the fourth is in its place.
        let held = arr.lib().files[&3].clone();
        std::fs::remove_file(library.join("1.mkv")).unwrap();
        arr.remove(3);
        let moved = move_file(arr, |name| library.join(name), 4, "1.mkv");
        for event in [deleted(arr, 3, &held, "manual"), moved] {
            rig.deliver(arr, &event).await;
        }
        assert!(rig.exists(&job, 1).await, "still in use");
        assert!(!rig.exists(&job, 3).await, "deleted");
        assert!(rig.reconcile(arr).await);
        assert!(rig.exists(&job, 1).await && rig.exists(&job, 4).await);
        rig.close().await;
    }
}

/// The Arr renames a file again after we missed a rename, while nothing can be read here. Its id
/// is still right.
#[tokio::test(flavor = "multi_thread")]
async fn a_second_rename_never_loses_a_file() {
    for torrents in [false, true] {
        for seen in [Seen::All, Seen::Nothing, Seen::Away] {
            for rig in Rig::all(Profile::Sonarr).await {
                let arr = &rig.arr;
                rig.know(arr, true, torrents);
                let library = rig.full_library(arr).await;
                let one = rig.usenet("one", 1).await;
                Rig::link(&library, "1.mkv", &one, 1);
                rig.import(arr, &one, 1, 1, &[1], &[]).await;
                assert!(rig.reconcile(arr).await);
                if seen == Seen::Nothing {
                    rig.unmap_library().await;
                }
                let disk = |name: &str| library.join(name);
                move_file(arr, disk, 1, "b.mkv");
                let event = move_file(arr, disk, 1, "c.mkv");
                let away = library.with_extension("away");
                if seen == Seen::Away {
                    std::fs::rename(&library, &away).unwrap();
                }
                rig.deliver(arr, &event).await;
                assert_eq!(
                    rig.owners(arr, &one).await,
                    [Some(1)],
                    "{torrents} {seen:?}"
                );
                if seen == Seen::Away {
                    std::fs::rename(&away, &library).unwrap();
                }
                for _ in 0..2 {
                    assert!(rig.reconcile(arr).await);
                    assert!(rig.exists(&one, 1).await, "{torrents} {seen:?}");
                }
                assert_eq!(rig.owners(arr, &one).await, [Some(1)]);
                if seen == Seen::All {
                    let path = rig.db.owners(arr.arr.id).await.unwrap();
                    let path = path.into_iter().find(|o| o.item == one.files[0]).unwrap();
                    assert_eq!(path.path, "/tv/c.mkv", "the new link proves it");
                }
                // The Arr deletes it. Our record can have the old path, so that takes a look.
                let held = arr.lib().files[&1].clone();
                arr.remove(1);
                std::fs::remove_file(library.join("c.mkv")).unwrap();
                rig.deliver(arr, &deleted(arr, 1, &held, "manual")).await;
                let known = seen != Seen::Nothing;
                assert_eq!(rig.exists(&one, 1).await, !known);
                assert!(rig.reconcile(arr).await);
                assert!(!rig.exists(&one, 1).await, "{torrents} {seen:?}");
                rig.close().await;
            }
        }
    }
}

/// A rename names the path of our record and another id. Either the Arr numbered the file anew, or
/// it is another file and ours moved before, unseen. The link at the new path tells.
#[tokio::test(flavor = "multi_thread")]
async fn a_rename_of_another_file_takes_no_record_along() {
    for torrents in [false, true] {
        for what in ["another item", "a foreign file", "anew", "anew, unseen"] {
            if !torrents && what == "anew, unseen" {
                continue; // As released, nothing tells without a library folder.
            }
            for rig in Rig::all(Profile::Sonarr).await {
                let arr = &rig.arr;
                rig.know(arr, true, torrents);
                let library = rig.full_library(arr).await;
                let disk = |name: &str| library.join(name);
                let (ours, other) = (rig.usenet("ours", 1).await, rig.usenet("other", 1).await);
                Rig::link(&library, "p.mkv", &ours, 1);
                let dropped = "/mnt/completed-symlinks/tv/ours/1.mkv";
                arr.import(&ours.download, dropped, 5, "/tv/p.mkv", &[1]);
                assert!(rig.reconcile(arr).await);
                assert_eq!(rig.owners(arr, &ours).await, [Some(5)]);

                let mut seven = arr.lib().files[&5].clone();
                if what.starts_with("anew") {
                    arr.remove(5);
                } else {
                    // We hear nothing of this rename, nor of the import that follows.
                    move_file(arr, disk, 5, "q.mkv");
                    seven.media = vec![2];
                    if what == "another item" {
                        Rig::link(&library, "p.mkv", &other, 1);
                    } else {
                        std::fs::write(disk("p.mkv"), "").unwrap();
                    }
                }
                arr.lib().files.insert(7, seven);
                let event = move_file(arr, disk, 7, "n.mkv");
                if what == "anew, unseen" {
                    rig.unmap_library().await;
                }
                rig.deliver(arr, &event).await;
                let row = rig.db.owners(arr.arr.id).await.unwrap();
                let row = row.into_iter().find(|o| o.item == ours.files[0]).unwrap();
                let case = format!("torrents {torrents}, {what}");
                let now = match what {
                    "anew" if torrents => (Some(7), "/tv/n.mkv"),
                    "anew, unseen" => (None, "/tv/n.mkv"),
                    _ => (Some(5), "/tv/p.mkv"),
                };
                assert_eq!((row.file_id, row.path.as_str()), now, "{case}");

                if !what.starts_with("anew") {
                    // The event can come before the file is gone here.
                    let held = arr.lib().files[&7].clone();
                    arr.remove(7);
                    rig.deliver(arr, &deleted(arr, 7, &held, "manual")).await;
                    assert!(rig.exists(&ours, 1).await, "{case}: in use");
                    std::fs::remove_file(disk("n.mkv")).unwrap();
                }
                assert!(rig.reconcile(arr).await);
                assert!(rig.exists(&ours, 1).await, "{case}: after the daily look");
                rig.close().await;
            }
        }
    }
}

/// A delivery is applied twice when the app stops before it can forget it. Its renames then name
/// places where other files are by now.
#[tokio::test(flavor = "multi_thread")]
async fn renames_applied_twice_take_no_other_file_along() {
    for seen in [true, false] {
        for rig in Rig::all(Profile::Sonarr).await {
            let arr = &rig.arr;
            rig.know(arr, true, false);
            let library = rig.full_library(arr).await;
            let job = rig.usenet("season", 2).await;
            for n in 1..=2_u8 {
                Rig::link(&library, &format!("{n}.mkv"), &job, n.into());
                rig.import(arr, &job, n.into(), n.into(), &[n.into()], &[])
                    .await;
            }
            assert!(rig.reconcile(arr).await);
            let disk = |name: &str| library.join(name);
            let mut event = move_file(arr, disk, 2, "3.mkv");
            let next = move_file(arr, disk, 1, "2.mkv");
            let renames = event["renamedEpisodeFiles"].as_array_mut().unwrap();
            renames.push(next["renamedEpisodeFiles"][0].clone());
            if !seen {
                rig.unmap_library().await;
            }
            for _ in 0..2 {
                rig.deliver(arr, &event).await;
            }
            let owners = rig.db.owners(arr.arr.id).await.unwrap();
            for (n, path) in [(1, "/tv/2.mkv"), (2, "/tv/3.mkv")] {
                let own = owners.iter().find(|o| o.item == job.files[n - 1]).unwrap();
                let id = i64::try_from(n).unwrap();
                assert_eq!((own.file_id, &*own.path), (Some(id), path), "{seen}");
            }
            rig.close().await;
        }
    }
}

/// The library conversion gave a file another name, and waits for the id its Arr will list it by.
/// An event that does not clearly mean this file leaves its record to the conversion.
#[tokio::test(flavor = "multi_thread")]
async fn a_record_that_waits_for_a_rescan_is_left_to_the_conversion() {
    for mapped in [false, true] {
        for rig in Rig::all(Profile::Sonarr).await {
            let arr = &rig.arr;
            rig.know(arr, true, false);
            let one = rig.usenet("one", 1).await;
            rig.import(arr, &one, 1, 1, &[1], &[]).await;
            let (old, new) = ("/tv/1.mkv", "/tv/converted.mkv");
            let moved = rig
                .db
                .move_owner(arr.arr.id, one.files[0], Some(1), old, new, true);
            moved.await.unwrap();
            if mapped {
                Rig::link(&rig.map_library().await, "converted.mkv", &one, 1);
            }
            let row = async || rig.db.owners(arr.arr.id).await.unwrap();
            let before = row().await;
            assert!(before[0].remap_pending);
            let mut held = arr.lib().files[&1].clone();
            arr.remove(1);
            let delete = |held: &fake::Held| deleted(arr, 1, held, "manual");
            held.path = "/tv/else.mkv".to_owned();
            let by_id = delete(&held);
            held.path = new.to_owned();
            let both = delete(&held);
            let mut by_path = both.clone();
            by_path["episodeFile"]["id"] = Value::Null;
            for event in [
                by_id,
                by_path,
                renamed(9, new, "/tv/n.mkv"),
                renamed(1, "/tv/x.mkv", "/tv/y.mkv"),
            ] {
                rig.deliver(arr, &event).await;
                assert_eq!(row().await, before, "{mapped} {event}");
            }
            rig.deliver(arr, &both).await;
            assert_eq!(row().await, [], "id and path fit");
            assert!(!rig.exists(&one, 1).await);
            rig.close().await;
        }
    }
}

/// A restored Arr gives a new import an id that we know another file by. Only the one an event is
/// about goes, now or with the daily look.
#[tokio::test(flavor = "multi_thread")]
async fn an_id_that_is_used_again_costs_no_other_file() {
    for torrents in [false, true] {
        for what in ["rename new", "delete new", "delete old", "upgrade old"] {
            for rig in Rig::all(Profile::Sonarr).await {
                let arr = &rig.arr;
                rig.know(arr, true, torrents);
                let library = rig.full_library(arr).await;
                let (old, new) = (rig.usenet("old", 1).await, rig.usenet("new", 1).await);
                Rig::link(&library, "5.mkv", &old, 1);
                rig.import(arr, &old, 1, 5, &[1], &[]).await;
                assert!(rig.reconcile(arr).await);
                let held = arr.lib().files[&5].clone();
                arr.remove(5);
                arr.lib().files.insert(3, held);
                Rig::link(&library, "n.mkv", &new, 1);
                let dropped = "/mnt/completed-symlinks/tv/new/1.mkv";
                arr.import(&new.download, dropped, 5, "/tv/n.mkv", &[2]);
                let event = json!({
                    "eventType": "Download", "downloadId": new.download,
                    "series": { "id": 1 }, "episodes": [{ "id": 2 }],
                    "episodeFile": { "id": 5, "path": "/tv/n.mkv", "sourcePath": dropped },
                });
                rig.deliver(arr, &event).await;
                let gone = |id: i64, name: &str| {
                    let held = arr.lib().files[&id].clone();
                    std::fs::remove_file(library.join(name)).unwrap();
                    arr.remove(id);
                    deleted(arr, id, &held, "manual")
                };
                let (keeps_old, keeps_new) = match what {
                    "rename new" => {
                        let event = move_file(arr, |name| library.join(name), 5, "m.mkv");
                        rig.deliver(arr, &event).await;
                        (true, true)
                    }
                    "delete new" => {
                        rig.deliver(arr, &gone(5, "n.mkv")).await;
                        assert!(!rig.exists(&new, 1).await, "id and path fit");
                        (true, false)
                    }
                    "delete old" => {
                        rig.deliver(arr, &gone(3, "5.mkv")).await;
                        (false, true)
                    }
                    _ => {
                        let up = rig.usenet("up", 1).await;
                        std::fs::remove_file(library.join("5.mkv")).unwrap();
                        Rig::link(&library, "9.mkv", &up, 1);
                        rig.import(arr, &up, 1, 9, &[1], &[3]).await;
                        (false, true)
                    }
                };
                for _ in 0..2 {
                    assert!(rig.reconcile(arr).await);
                }
                let case = format!("torrents {torrents}, {what}");
                // As released, one that is gone can stay without torrents.
                let old_stays = rig.exists(&old, 1).await;
                assert_eq!(old_stays, keeps_old || !torrents, "{case}: old");
                assert_eq!(rig.exists(&new, 1).await, keeps_new, "{case}: new");
                rig.close().await;
            }
        }
    }
}

/// A rename whose event was lost is no new numbering: the same file under another name.
#[tokio::test(flavor = "multi_thread")]
async fn a_missed_rename_is_followed() {
    for rig in Rig::all(Profile::Sonarr).await {
        let arr = &rig.arr;
        let library = rig.full_library(arr).await;
        // One leads there, the other is a copy the Arr made.
        let (linked, copied) = (rig.usenet("linked", 1).await, rig.usenet("copied", 1).await);
        Rig::link(&library, "1.mkv", &linked, 1);
        std::fs::write(library.join("2.mkv"), "a copy").unwrap();
        for (job, n) in [(&linked, 1), (&copied, 2)] {
            rig.import(arr, job, 1, n, &[n], &[]).await;
            let name = format!("new {n}.mkv");
            std::fs::rename(library.join(format!("{n}.mkv")), library.join(&name)).unwrap();
            arr.lib().files.get_mut(&n).unwrap().path = format!("/tv/{name}");
        }
        assert!(rig.reconcile(arr).await);
        let owners = rig.db.owners(arr.arr.id).await.unwrap();
        let of = |job: &Job| {
            let owner = owners.iter().find(|o| o.item == job.files[0]).unwrap();
            (owner.file_id, owner.path.clone())
        };
        assert_eq!(of(&linked), (Some(1), "/tv/new 1.mkv".to_owned()));
        assert_eq!(of(&copied), (Some(2), "/tv/2.mkv".to_owned()));
        assert_eq!(rig.holds().await, []);
        // An event about the new name still means that file, although our record has the old one.
        let held = arr.lib().files[&2].clone();
        arr.remove(2);
        rig.deliver(arr, &deleted(arr, 2, &held, "manual")).await;
        assert!(
            rig.exists(&copied, 1).await,
            "no link tells whether it is that file"
        );
        assert!(rig.reconcile(arr).await);
        assert!(!rig.exists(&copied, 1).await);
        assert!(rig.exists(&linked, 1).await);
        rig.close().await;
    }
}

/// An import that is worked off after the daily look recorded its file, at the path of the one it
/// replaced.
#[tokio::test(flavor = "multi_thread")]
async fn a_stored_import_keeps_its_own_file() {
    for torrents in [false, true] {
        for rig in Rig::all(Profile::Radarr).await {
            let arr = &rig.arr;
            rig.know(arr, true, torrents);
            let (old, new) = (rig.usenet("old", 1).await, rig.usenet("new", 1).await);
            rig.import(arr, &old, 1, 1, &[1], &[]).await;
            upgrade_in_place(arr, &new, 1, 2);
            assert!(rig.reconcile(arr).await);
            assert_eq!(rig.owners(arr, &new).await, [Some(2)]);
            let event = json!({
                "eventType": "Download", "downloadId": new.download, "isUpgrade": true,
                "movie": { "id": 1 }, "deletedFiles": [{ "id": 1, "path": "/tv/1.mkv" }],
                "movieFile": { "id": 2, "path": "/tv/1.mkv",
                    "sourcePath": "/mnt/completed-symlinks/tv/new/1.mkv" },
            });
            rig.deliver(arr, &event).await;
            assert!(rig.exists(&new, 1).await, "{torrents}");
            assert_eq!(rig.owners(arr, &new).await, [Some(2)]);
            assert!(!rig.exists(&old, 1).await, "{torrents}: replaced");
            rig.close().await;
        }
    }
}

/// Two upgrades to one path are worked off after the daily look recorded the last one. The first
/// names the path that the second took, and the newest can have moved on from there.
#[tokio::test(flavor = "multi_thread")]
async fn two_stored_upgrades_to_one_path_keep_the_newest() {
    let cases = [
        "there",
        "moved",
        "moved, path taken",
        "moved, new id",
        "moved, path taken, new id",
        "moved, path taken, id cleared",
        "moved, old folder not set, new id",
    ];
    for (torrents, now) in [false, true]
        .into_iter()
        .flat_map(|torrents| cases.map(|case| (torrents, case)))
    {
        for rig in Rig::all(Profile::Radarr).await {
            let arr = &rig.arr;
            rig.know(arr, true, torrents);
            let (old, mid, new) = (
                rig.usenet("old", 1).await,
                rig.usenet("mid", 1).await,
                rig.usenet("new", 1).await,
            );
            rig.import(arr, &old, 1, 1, &[1], &[]).await;
            upgrade_in_place(arr, &mid, 1, 2);
            upgrade_in_place(arr, &new, 2, 3);
            assert!(rig.reconcile(arr).await);
            assert_eq!(rig.owners(arr, &new).await, [Some(3)]);
            let folder = if now.contains("not set") {
                "/new"
            } else {
                "/tv"
            };
            if now != "there" {
                arr.lib().files.get_mut(&3).unwrap().path = format!("{folder}/moved.mkv");
            }
            if now.contains(',') {
                let library = rig.map_folder(folder).await;
                Rig::link(&library, "moved.mkv", &new, 1);
                if now.contains("taken") {
                    Rig::link(&library, "1.mkv", &rig.usenet("next", 1).await, 1);
                }
                if now.ends_with("new id") {
                    let held = arr.lib().files.remove(&3).unwrap();
                    arr.lib().files.insert(4, held);
                }
                if now.ends_with("cleared") {
                    assert!(rig.db.clear_owner_file(arr.arr.id, 3).await.unwrap());
                }
            }
            for (job, id) in [(&mid, 2), (&new, 3)] {
                let event = json!({
                    "eventType": "Download", "downloadId": job.download, "isUpgrade": true,
                    "movie": { "id": 1 }, "deletedFiles": [{ "id": id - 1, "path": "/tv/1.mkv" }],
                    "movieFile": { "id": id, "path": "/tv/1.mkv",
                        "sourcePath": format!("/mnt/completed-symlinks/tv/{}/1.mkv", job.folder) },
                });
                rig.deliver(arr, &event).await;
            }
            assert!(rig.exists(&new, 1).await, "{torrents} {now}");
            // With library folders the daily look decides about a path alone. The file between
            // the two waits for it, and here, where it is one of two, for a person.
            if now.contains(',') {
                assert!(rig.reconcile(arr).await);
                let id = if now.ends_with("new id") { 4 } else { 3 };
                assert_eq!(rig.owners(arr, &new).await, [Some(id)], "{torrents} {now}");
                rig.close().await;
                continue;
            }
            assert_eq!(rig.owners(arr, &new).await, [Some(3)]);
            assert!(!rig.exists(&old, 1).await && !rig.exists(&mid, 1).await);
            assert_eq!(rig.holds().await, []);
            rig.close().await;
        }
    }
}

/// One file of a download can replace another of it.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_replaced_by_its_own_download_goes() {
    for (profile, torrents) in [
        (Profile::Sonarr, false),
        (Profile::Radarr, false),
        (Profile::Sonarr, true),
        (Profile::Radarr, true),
    ] {
        for rig in Rig::all(profile).await {
            let arr = &rig.arr;
            rig.know(arr, true, torrents);
            let pack = rig.usenet("pack", 2).await;
            rig.import(arr, &pack, 1, 1, &[1], &[]).await;
            rig.import(arr, &pack, 2, 2, &[1], &[1]).await;
            assert!(!rig.exists(&pack, 1).await, "{profile:?} {torrents}");
            assert!(rig.exists(&pack, 2).await);
            rig.close().await;
        }
    }
}

/// A library link can outlive its item. It gives no id to what is gone, and the daily look goes on.
#[tokio::test(flavor = "multi_thread")]
async fn a_dead_link_does_not_stop_the_daily_look() {
    for rig in Rig::all(Profile::Sonarr).await {
        let arr = &rig.arr;
        let library = rig.full_library(arr).await;
        let (one, two) = (rig.usenet("one", 1).await, rig.usenet("two", 1).await);
        for (job, n) in [(&one, 1), (&two, 2)] {
            Rig::link(&library, &format!("{n}.mkv"), job, 1);
            rig.import(arr, job, 1, n, &[n], &[]).await;
        }
        assert!(rig.reconcile(arr).await);
        let first = infinidysk_db::OwnedFile::Path("/tv/1.mkv".into());
        rig.db.forget_owners(arr.arr.id, &first).await.unwrap();
        assert!(rig.db.delete_unowned(one.files[0]).await.unwrap());
        // The restored Arr lists the dead link as file 2.
        let held = arr.lib().files[&1].clone();
        arr.remove(1);
        arr.lib().files.insert(2, held);
        std::fs::remove_file(library.join("2.mkv")).unwrap();
        assert!(rig.reconcile(arr).await);
        assert_eq!(rig.db.item_owners(one.files[0]).await.unwrap(), []);
        rig.close().await;
    }
}

/// The first login is added while an Arr hangs. From then on what an event means depends on the
/// look that has not ended.
#[tokio::test(flavor = "multi_thread")]
async fn events_wait_from_the_first_login_on() {
    for rig in Rig::all(Profile::Sonarr).await {
        let arr = &rig.arr;
        rig.know(arr, true, false);
        let event = async || {
            let body = json!({ "eventType": "Grab" }).to_string();
            let pushed = rig.db.push_arr_event(arr.arr.id, body.as_bytes()).await;
            pushed.unwrap();
            rig.discovery.wake.notify_one();
        };
        let stored = async || !rig.db.arr_event_instances().await.unwrap().is_empty();
        let applied = async || {
            while stored().await {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        let (_instances, arrs) = watch::channel(vec![arr.arr.clone()]);
        let sequence = async {
            event().await;
            applied().await;
            rig.save(|settings| {
                settings.torrents.clients = vec![crate::config::TorrentClient {
                    account: None,
                    ..crate::qbit::tests::client(1, None)
                }];
            })
            .await;
            event().await;
            tokio::time::sleep(Duration::from_millis(200)).await;
            assert!(stored().await, "nobody looked yet");
            rig.discovery.discovered.send_replace(true);
            applied().await;
        };
        tokio::select! {
            () = rig.discovery.apply_events(arrs) => unreachable!("it runs on"),
            done = tokio::time::timeout(Duration::from_secs(20), sequence) => done.unwrap(),
        }
        rig.close().await;
    }
}

/// Without a torrent client the meaning of an event depends on no look at the Arrs, so events
/// do not wait for one that hangs. Many are applied in one turn, as the settings are then, also
/// while those are saved.
#[tokio::test(flavor = "multi_thread")]
async fn events_of_a_usenet_install_do_not_wait_for_the_first_look() {
    for rig in Rig::all(Profile::Sonarr).await {
        let arr = &rig.arr;
        rig.know(arr, true, false);
        let pack = rig.usenet("pack", 150).await;
        for n in 1..=150 {
            let file = i64::try_from(n).unwrap();
            for event in Rig::import_events(arr, &pack, n, file, &[file], &[]) {
                let body = event.to_string();
                let pushed = rig.db.push_arr_event(arr.arr.id, body.as_bytes()).await;
                pushed.unwrap();
            }
        }
        let (_instances, arrs) = watch::channel(vec![arr.arr.clone()]);
        let save = async || {
            for _ in 0..50 {
                let saving = rig.discovery.config.write().await;
                tokio::time::sleep(Duration::from_millis(1)).await;
                drop(saving);
                rig.discovery.wake.notify_one();
            }
        };
        let done = async {
            tokio::join!(save(), save());
            while !rig.db.arr_event_instances().await.unwrap().is_empty() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        tokio::select! {
            () = rig.discovery.apply_events(arrs) => unreachable!("it runs on"),
            done = tokio::time::timeout(Duration::from_mins(2), done) => done.unwrap(),
        }
        assert!(!rig.discovery.has_looked());
        assert!(rig.owners(arr, &pack).await.iter().all(Option::is_some));
        rig.close().await;
    }
}

/// A repair holds a file its Arr still has. A new numbering of the episodes takes neither.
#[tokio::test(flavor = "multi_thread")]
async fn a_forgotten_episode_does_not_take_the_file_a_repair_holds() {
    for rig in Rig::all(Profile::Sonarr).await {
        let arr = &rig.arr;
        let old = rig.usenet("old", 1).await;
        rig.import(arr, &old, 1, 1, &[1], &[]).await;
        let owner = rig.db.owners(arr.arr.id).await.unwrap().remove(0);
        let why = infinidysk_db::Superseded {
            kind: "episode",
            media: &[1],
            reason: HELD_BY_REPAIR,
            at: now_ms(),
        };
        let hold = rig.db.hold_before(arr.arr.id, &owner, None, &why).await;
        assert!(hold.unwrap().is_some());
        let status = |state| infinidysk_db::HealthStatus {
            state,
            ..Default::default()
        };
        let hidden = status(infinidysk_db::HealthState::Hidden);
        let set = async |status| {
            let recheck = infinidysk_db::Recheck::None;
            let set = rig.db.set_health(old.files[0], &status, recheck).await;
            set.unwrap();
        };
        set(hidden).await;
        arr.lib().media.clear();
        rig.settle(arr).await;
        assert_eq!(rig.holds().await.len(), 1);
        assert_eq!(rig.owners(arr, &old).await, [Some(1)]);
        set(status(infinidysk_db::HealthState::ActionNeeded)).await;
        rig.settle(arr).await;
        assert_eq!(rig.holds().await, [], "the Arr has the file itself");
        assert!(rig.exists(&old, 1).await);
        rig.close().await;
    }
}

/// A hold that waits for a file outside the library folders says so, until that changes.
#[tokio::test(flavor = "multi_thread")]
async fn a_hold_knows_that_it_cannot_see_the_new_file() {
    for rig in Rig::all(Profile::Sonarr).await {
        let arr = &rig.arr;
        let old = rig.usenet("old", 1).await;
        rig.import(arr, &old, 1, 1, &[1], &[]).await;
        let foreign = Job {
            download: "another-client".to_owned(),
            id: JobId::new(),
            folder: "x".to_owned(),
            files: Vec::new(),
        };
        rig.import(arr, &foreign, 1, 2, &[1], &[1]).await;
        let hold = rig
            .db
            .replacement_holds(None, None)
            .await
            .unwrap()
            .remove(0);
        let advice = || rig.discovery.advice(hold.id).unwrap_or_default();
        assert!(advice().contains("not in your library folders"));
        let library = rig.map_library().await;
        rig.settle(arr).await;
        assert!(advice().contains("mounted and readable"));
        std::fs::write(library.join("2.mkv"), "a real file").unwrap();
        rig.settle(arr).await;
        assert_eq!(rig.holds().await, []);
        rig.close().await;
    }
}

/// While an Arr does not answer, a change of the database waits for nothing.
#[tokio::test(flavor = "multi_thread")]
async fn no_write_permit_is_held_while_an_arr_is_asked() {
    for rig in Rig::all(Profile::Sonarr).await {
        let arr = &rig.arr;
        let (old, new) = (rig.usenet("old", 1).await, rig.hosted("new", 1, 1).await);
        rig.import(arr, &old, 1, 1, &[1], &[]).await;
        let events = Rig::import_events(arr, &new, 1, 2, &[1], &[1]);
        rig.deliver(arr, &events[0]).await;
        for call in 0..3 {
            let (release, stuck) = watch::channel(());
            arr.lib().stuck = Some(stuck);
            let asks = async {
                match call {
                    0 => rig.settle(arr).await,
                    1 => rig.deliver(arr, &events[1]).await,
                    _ => assert!(rig.reconcile(arr).await),
                }
            };
            let paused = async {
                tokio::time::sleep(Duration::from_millis(100)).await;
                let wait = Duration::from_secs(5);
                let paused = tokio::time::timeout(wait, rig.db.pause_writes());
                assert!(paused.await.is_ok(), "call {call}");
                arr.lib().stuck = None;
                drop(release);
            };
            tokio::join!(asks, paused);
        }
        assert_eq!(rig.owners(arr, &new).await, [Some(2)]);
        assert_eq!(rig.holds().await, []);
        rig.close().await;
    }
}

/// Events wait for the first look at the Arrs, keep their order within one Arr, and one Arr
/// that does not answer holds up no other.
#[tokio::test(flavor = "multi_thread")]
async fn an_arr_that_is_down_holds_up_its_own_events_alone() {
    for rig in Rig::all(Profile::Sonarr).await {
        let down = &rig.arr;
        let up = FakeArr::start("more series", Profile::Sonarr).await;
        rig.know(&up, true, true);
        let (first, second) = (
            rig.hosted("first", 1, 1).await,
            rig.hosted_for(Some(&up), "second", 2, 1).await,
        );
        for (arr, job) in [(down, &first), (&up, &second)] {
            let mut events = Rig::import_events(arr, job, 1, 1, &[1], &[]);
            events.push(json!({
                "eventType": "Rename",
                "renamedEpisodeFiles": [
                    { "id": 1, "path": "/tv/b.mkv", "previousPath": "/tv/1.mkv" },
                ],
            }));
            for event in events {
                let body = event.to_string();
                let pushed = rig.db.push_arr_event(arr.arr.id, body.as_bytes()).await;
                pushed.unwrap();
            }
        }
        down.lib().down = true;
        rig.save(|settings| {
            settings.torrents.clients = vec![crate::config::TorrentClient {
                account: None,
                ..crate::qbit::tests::client(1, None)
            }];
        })
        .await;
        let (_instances, arrs) = watch::channel(vec![down.arr.clone(), up.arr.clone()]);
        let waiting = async || rig.db.arr_event_instances().await.unwrap();
        let done = async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert_eq!(waiting().await.len(), 2, "nobody looked at them yet");
            rig.discovery.discovered.send_replace(true);
            while waiting().await.contains(&up.arr.id) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        tokio::select! {
            () = rig.discovery.apply_events(arrs) => unreachable!("it runs on"),
            done = tokio::time::timeout(Duration::from_secs(20), done) => done.unwrap(),
        }
        let owners = rig.db.owners(up.arr.id).await.unwrap();
        assert_eq!(
            (owners[0].item, &*owners[0].path),
            (second.files[0], "/tv/b.mkv")
        );
        assert_eq!(waiting().await, [down.arr.id]);
        assert_eq!(rig.owners(down, &first).await, [None]);
        down.lib().down = false;
        while !waiting().await.is_empty() {
            assert!(rig.step(down).await);
        }
        assert_eq!(rig.owners(down, &first).await, [Some(1)]);
        rig.close().await;
    }
}

/// An Arr that was removed and added again has another id. The links in its library tell whose
/// the torrents are that it got before. What the one that is gone still owns of them ends with
/// the daily look, whenever the new one got them.
#[tokio::test(flavor = "multi_thread")]
async fn an_arr_added_again_takes_over_its_torrents() {
    for before in [false, true] {
        for rig in Rig::all(Profile::Sonarr).await {
            let library = rig.map_library().await;
            let job = rig.hosted("pack", 1, 1).await;
            Rig::link(&library, "1.mkv", &job, 1);
            rig.import(&rig.arr, &job, 1, 1, &[1], &[]).await;
            assert_eq!(rig.owners(&rig.arr, &job).await, [Some(1)]);

            let again = FakeArr::start("series", Profile::Sonarr).await;
            rig.know(&again, false, true);
            again.import(&job.download, "/mnt/x/1.mkv", 7, "/tv/1.mkv", &[1]);
            if before {
                let (id, item) = (again.arr.id, job.files[0]);
                let own = rig.db.record_owner(id, item, Some(7), "/tv/1.mkv", None);
                own.await.unwrap();
            }
            assert!(rig.reconcile(&again).await);
            assert_eq!(rig.owners(&again, &job).await, [before.then_some(7)]);
            assert_eq!(
                rig.owners(&rig.arr, &job).await,
                [Some(1)],
                "the other one is still in the settings"
            );
            // Switched off is not gone.
            for (off, owner) in [(true, Some(1)), (false, None)] {
                let mut store = rig.discovery.config.write().await;
                let mut settings = store.settings().clone();
                settings.arr_instances = vec![again.instance()];
                if off {
                    let mut old = rig.arr.instance();
                    old.enabled = false;
                    settings.arr_instances.push(old);
                }
                store.save(settings).await.unwrap();
                drop(store);
                assert!(rig.reconcile(&again).await);
                assert_eq!(rig.owners(&rig.arr, &job).await, [owner]);
            }
            assert_eq!(rig.owners(&again, &job).await, [Some(7)]);
            assert_eq!(rig.handoff(&job, 1).await, HandoffState::Imported);
            let held = again.lib().files[&7].clone();
            again.remove(7);
            rig.deliver(&again, &deleted(&again, 7, &held, "manual"))
                .await;
            assert_eq!(rig.handoff(&job, 1).await, HandoffState::Released);
            rig.close().await;
        }
    }
}

/// Webhooks that never arrived are made up for by the daily look, for both kinds.
#[tokio::test(flavor = "multi_thread")]
async fn the_daily_look_finds_missed_imports_upgrades_and_removals() {
    for rig in Rig::all(Profile::Sonarr).await {
        let arr = &rig.arr;
        let mut jobs = Vec::new();
        for n in 1_u8..=4 {
            let job = rig.of(n % 2 == 0, &format!("job {n}"), n, 1).await;
            Rig::import_events(arr, &job, 1, n.into(), &[n.into()], &[]);
            jobs.push(job);
        }
        assert!(rig.reconcile(arr).await);
        for (n, job) in (1..).zip(&jobs) {
            assert_eq!(rig.owners(arr, job).await, [Some(n)]);
        }
        // Enough files that single losses stay below the 5 % that needs a person.
        let library = rig.usenet("library", 40).await;
        let hosted = rig.hosted("hosted library", 50, 40).await;
        for (job, base) in [(&library, 100), (&hosted, 200)] {
            for n in 1..=40 {
                let id = base + i64::try_from(n).unwrap();
                Rig::import_events(arr, job, n, id, &[id], &[]);
            }
        }
        assert!(rig.reconcile(arr).await);

        // Job 1 was upgraded, job 2 removed by hand, and job 4 went while its replacement is
        // still on its way.
        let upgrade = rig.usenet("upgrade", 1).await;
        Rig::import_events(arr, &upgrade, 1, 11, &[1], &[1]);
        arr.remove(2);
        arr.remove(4);
        arr.lib().queue = vec![json!({
            "id": 1, "title": "next", "downloadId": "another", "downloadClient": "torrents",
            "status": "downloading", "trackedDownloadState": "downloading", "episodeId": 4,
        })];
        assert!(rig.reconcile(arr).await);
        assert_eq!(rig.owners(arr, &upgrade).await, [Some(11)]);
        assert_eq!(rig.owners(arr, &jobs[0]).await, [None]);
        assert_eq!(rig.handoff(&jobs[0], 1).await, HandoffState::Released);
        assert!(!rig.exists(&jobs[1], 1).await, "removed from the library");
        assert_eq!(
            rig.holds().await,
            [(jobs[3].files[0], "missing".into(), vec![4])]
        );
        assert!(rig.exists(&jobs[3], 1).await);
        // The download it waited for is gone and brought nothing.
        arr.lib().queue.clear();
        rig.settle(arr).await;
        assert_eq!(rig.holds().await, []);
        assert!(!rig.exists(&jobs[3], 1).await);
        assert!(rig.discovery.held().await.is_empty());

        // Hosted files do not dilute the share of lost Usenet files: 3 of 41 are too many.
        for id in 101..=103 {
            arr.remove(id);
        }
        rig.reconcile(arr).await;
        let held = rig.discovery.held().await;
        assert_eq!((held.len(), held[0].files.len(), held[0].owned), (1, 3, 41));
        assert!(rig.exists(&library, 1).await);
        // Confirmed, all go but the one whose replacement is on its way.
        arr.lib().queue = vec![json!({
            "id": 2, "title": "next", "downloadId": "another", "downloadClient": "torrents",
            "status": "downloading", "trackedDownloadState": "downloading", "episodeId": 101,
        })];
        let confirmed = rig.discovery.confirm_held(arr.arr.id, held[0].at_ms);
        assert_eq!(confirmed.await, Ok(Some(2)));
        assert_eq!(
            rig.holds().await,
            [(library.files[0], "missing".into(), vec![101])]
        );
        assert!(rig.exists(&library, 1).await && !rig.exists(&library, 2).await);
        rig.close().await;
    }
}

/// An install that has no Usenet at all, and a library that came from another program, whose
/// downloads the Arr knows by ids and paths that mean nothing here.
#[tokio::test(flavor = "multi_thread")]
async fn an_arr_with_torrents_alone_gets_its_first_owners() {
    use std::os::unix::fs::symlink;
    for rig in Rig::all(Profile::Sonarr).await {
        let arr = &rig.arr;
        let missed = rig.hosted("missed", 1, 1).await;
        Rig::import_events(arr, &missed, 1, 1, &[1], &[]);
        let library = rig.map_library().await;
        let link = |job: &Job, file: i64| {
            let to = format!("/mnt/{}", job.files[0].ids_path());
            symlink(to, library.join(format!("{file}.mkv"))).unwrap();
        };
        let carried = rig.hosted_for(None, "carried over", 2, 1).await;
        arr.import(
            &carried.download,
            "/old/mount/x/1.mkv",
            2,
            "/tv/2.mkv",
            &[2],
        );
        link(&missed, 1);
        link(&carried, 2);
        // Without a client that is ours it could be anybody's.
        rig.know(arr, false, false);
        assert!(rig.reconcile(arr).await);
        assert_eq!(rig.db.owners(arr.arr.id).await.unwrap(), []);
        assert_eq!(arr.lib().calls, 0);

        rig.know(arr, false, true);
        assert!(rig.reconcile(arr).await);
        assert_eq!(rig.owners(arr, &missed).await, [Some(1)]);
        assert_eq!(rig.owners(arr, &carried).await, [Some(2)]);
        let jobs = rig.db.owner_jobs(carried.files[0]).await.unwrap();
        assert_eq!(jobs, [(arr.arr.id, carried.id)]);
        assert_eq!(rig.handoff(&carried, 1).await, HandoffState::Imported);
        rig.close().await;
    }
}

/// The other Arrs cannot be asked for one file, and several files make one album or book. So
/// their imports count as they say, and what they replace goes at once, as without torrents.
#[tokio::test(flavor = "multi_thread")]
async fn an_arr_with_many_files_for_one_work_holds_nothing() {
    for rig in Rig::all(Profile::Lidarr).await {
        let arr = &rig.arr;
        let (old, new) = (rig.usenet("old", 1).await, rig.hosted("new", 1, 1).await);
        let event = |job: &Job, file: i64, replaced: &[i64]| {
            let replaced: Vec<Value> = replaced
                .iter()
                .map(|id| json!({ "id": id, "path": format!("/tv/{id}.mkv") }))
                .collect();
            json!({
                "eventType": "Download", "downloadId": job.download, "album": { "id": 1 },
                "trackFiles": [{ "id": file, "path": format!("/tv/{file}.mkv"),
                    "sourcePath": format!("/mnt/completed-symlinks/tv/{}/1.mkv", job.folder) }],
                "deletedFiles": replaced,
            })
        };
        rig.deliver(arr, &event(&old, 1, &[])).await;
        rig.deliver(arr, &event(&new, 2, &[1])).await;
        assert_eq!(rig.owners(arr, &new).await, [Some(2)]);
        assert_eq!(rig.handoff(&new, 1).await, HandoffState::Imported);
        assert_eq!(rig.holds().await, []);
        assert!(!rig.exists(&old, 1).await);
        rig.close().await;
    }
}

/// Only a library entry that leads to the file proves the import, where it can be seen.
#[tokio::test(flavor = "multi_thread")]
async fn the_library_entry_must_lead_to_the_hosted_file() {
    use std::os::unix::fs::symlink;
    for rig in Rig::all(Profile::Sonarr).await {
        let arr = &rig.arr;
        let library = rig.map_library().await;
        let old = rig.usenet("old", 1).await;
        let new = rig.hosted("new", 1, 2).await;
        let link = |job: &Job, n: usize, file: i64| {
            let to = format!("/mnt/{}", job.files[n - 1].ids_path());
            let _ = std::fs::remove_file(library.join(format!("{file}.mkv")));
            symlink(to, library.join(format!("{file}.mkv"))).unwrap();
        };
        link(&old, 1, 1);
        rig.import(arr, &old, 1, 1, &[1], &[]).await;
        // The Arr takes the old entry away. The new one leads to another file of the pack, or
        // nothing is there yet.
        std::fs::remove_file(library.join("1.mkv")).unwrap();
        link(&new, 2, 2);
        let events = Rig::import_events(arr, &new, 1, 2, &[1], &[1]);
        for event in &events {
            rig.deliver(arr, event).await;
        }
        assert_eq!(rig.owners(arr, &new).await, [None, None]);
        assert_eq!(rig.holds().await.len(), 1);
        // It is looked at again by itself. The library as a whole is fine.
        let asked = rig.discovery.requested_reconciles();
        assert!(
            tokio::time::timeout(Duration::from_millis(20), asked)
                .await
                .is_err()
        );
        assert!(rig.reconcile(arr).await);
        assert_eq!(rig.discovery.unproved.lock().unwrap().len(), 1);
        let pause = || {
            let unproved = rig.discovery.unproved.lock().unwrap();
            unproved.values().next().unwrap().pause()
        };
        let first = pause();
        arr.lib().down = true;
        assert!(rig.step(arr).await);
        assert_eq!(pause(), first, "nobody looked");
        arr.lib().down = false;
        let calls = arr.lib().calls;
        assert!(rig.step(arr).await);
        assert_eq!(arr.lib().calls, calls + 1);
        assert_eq!(pause(), first * 2);
        assert_eq!(rig.owners(arr, &new).await, [None, None]);
        rig.settle(arr).await;
        assert_eq!(rig.holds().await.len(), 1);
        assert_eq!(
            rig.owners(arr, &new).await,
            [None, None],
            "a wrong link proves nothing"
        );
        link(&new, 1, 2);
        assert!(rig.step(arr).await);
        assert_eq!(rig.discovery.unproved.lock().unwrap().len(), 0);
        assert_eq!(rig.owners(arr, &new).await, [Some(2), None]);
        assert_eq!(rig.holds().await, []);
        assert!(!rig.exists(&old, 1).await);

        // A file somebody else brought counts once it can be read here and is not ours.
        std::fs::remove_file(library.join("2.mkv")).unwrap();
        let foreign = Job {
            download: "another-client".to_owned(),
            id: JobId::new(),
            folder: "x".to_owned(),
            files: Vec::new(),
        };
        rig.import(arr, &foreign, 1, 3, &[1], &[2]).await;
        assert_eq!(rig.holds().await.len(), 1, "nothing is there");
        std::fs::write(library.join("3.mkv"), "a real file").unwrap();
        rig.settle(arr).await;
        assert_eq!(rig.holds().await, []);
        assert_eq!(rig.handoff(&new, 1).await, HandoffState::Released);
        rig.close().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn what_a_person_deletes_goes_and_what_a_repair_deletes_stays() {
    for rig in Rig::all(Profile::Sonarr).await {
        let arr = &rig.arr;
        let (usenet, hosted) = (
            rig.usenet("usenet", 2).await,
            rig.hosted("hosted", 1, 1).await,
        );
        rig.import(arr, &usenet, 1, 1, &[1], &[]).await;
        rig.import(arr, &usenet, 2, 2, &[2], &[]).await;
        rig.import(arr, &hosted, 1, 3, &[3], &[]).await;
        // Our own repair wrote this before it asked the Arr to delete the file.
        let owner = rig.db.owners(arr.arr.id).await.unwrap();
        let owner = owner
            .into_iter()
            .find(|o| o.item == usenet.files[1])
            .unwrap();
        let why = infinidysk_db::Superseded {
            kind: "episode",
            media: &[2],
            reason: "repair",
            at: now_ms(),
        };
        let held = rig
            .db
            .hold_before(arr.arr.id, &owner, Some(usenet.id), &why);
        assert!(held.await.unwrap().is_some());
        for id in 1..=3 {
            let held = arr.lib().files[&id].clone();
            arr.remove(id);
            rig.deliver(arr, &deleted(arr, id, &held, "manual")).await;
        }
        assert!(!rig.exists(&usenet, 1).await);
        assert!(rig.exists(&usenet, 2).await && rig.exists(&hosted, 1).await);
        assert_eq!(rig.owners(arr, &usenet).await, [None, None]);
        assert_eq!(rig.handoff(&hosted, 1).await, HandoffState::Released);
        rig.settle(arr).await;
        assert_eq!(rig.holds().await.len(), 1);
        let next = rig.hosted("next", 2, 1).await;
        rig.import(arr, &next, 1, 4, &[2], &[]).await;
        assert_eq!(rig.holds().await, []);
        assert!(!rig.exists(&usenet, 2).await);

        // A series deleted with its files needs no replacement any more.
        let last = rig.usenet("last", 1).await;
        rig.import(arr, &last, 1, 5, &[5], &[]).await;
        let held = arr.lib().files[&5].clone();
        arr.remove(5);
        rig.deliver(arr, &deleted(arr, 5, &held, "upgrade")).await;
        assert!(rig.exists(&last, 1).await);
        let gone = json!({
            "eventType": "SeriesDelete", "deletedFiles": true, "series": { "path": "/tv" },
        });
        rig.deliver(arr, &gone).await;
        assert_eq!(rig.holds().await, []);
        assert!(!rig.exists(&last, 1).await);
        rig.close().await;
    }
}

/// A torrent the Arr does not import is shown and left alone.
#[tokio::test(flavor = "multi_thread")]
async fn a_stuck_torrent_is_reported_and_never_touched() {
    for rig in Rig::all(Profile::Sonarr).await {
        let (arr, names) = (&rig.arr, ["torrents".to_owned()]);
        let job = rig.hosted("pack", 1, 1).await;
        let again = rig.torrent(Some(arr), "pack", 2).await;
        let hash = |n: u8| {
            infinidysk_core::InfoHash([n; 20])
                .to_string()
                .to_uppercase()
        };
        let entry = |hash: String, client: &str| infinidysk_arr::queue::Entry {
            id: 1,
            title: "pack".into(),
            download_id: hash,
            client: client.into(),
            status: "completed".into(),
            state: "importBlocked".into(),
            messages: vec!["Not an upgrade for existing episode file(s)".into()],
            media: vec![("episode", 1)],
        };
        let entries = [entry(hash(1), "torrents"), entry(hash(2), "torrents")];
        let stuck = async |entries: &[infinidysk_arr::queue::Entry]| {
            let found = rig
                .discovery
                .stuck_torrents(&rig.db, &arr.arr, &names, entries);
            found.await.len()
        };
        assert_eq!(
            stuck(&entries).await,
            0,
            "one is off the list, one is not finished"
        );
        // Finished a while ago and still offered.
        let sql = "UPDATE torrent_jobs SET client_visible = TRUE, finished_at = 1";
        run(
            &rig,
            &format!("{sql} WHERE info_hash = '{}'", hash(1).to_lowercase()),
        )
        .await;
        assert_eq!(stuck(&entries).await, 1);
        assert_eq!(stuck(&[entry(hash(1), "another")]).await, 0);
        // The Arr keeps one that failed as a warning without a message, and never lets go of it.
        let broken = infinidysk_arr::queue::Entry {
            status: "warning".into(),
            state: "downloading".into(),
            messages: Vec::new(),
            ..entry(hash(3), "torrents")
        };
        let failed = rig.torrent(Some(arr), "lost pack", 3).await;
        assert_eq!(
            stuck(std::slice::from_ref(&broken)).await,
            0,
            "it may resume"
        );
        let stamp = rig.db.torrent_job(failed).await.unwrap().unwrap().stamp();
        let reason = "The service lost it.";
        let ended = rig.db.fail_torrent(&stamp, reason, false, now_ms()).await;
        assert!(ended.unwrap());
        let shown = rig
            .discovery
            .stuck_torrents(&rig.db, &arr.arr, &names, &[broken])
            .await;
        let issue = ArrQueueIssue::Download {
            title: "pack".into(),
            messages: vec![reason.into()],
        };
        assert_eq!(shown, [issue]);
        let acted = rig
            .discovery
            .settle(&rig.db, &arr.arr, &names, entries.to_vec(), None)
            .await;
        assert!(acted.is_empty(), "the rules for NZB downloads do not apply");
        assert_eq!(arr.lib().changes, [] as [&str; 0]);
        let state = rig.db.torrent_job(again).await.unwrap().unwrap().state;
        assert_eq!(state, TorrentState::Adding);
        assert!(rig.exists(&job, 1).await);
        rig.close().await;
    }
}

/// Runs `sql` beside the API under test.
async fn run(rig: &Rig, sql: &str) {
    let sql = AssertSqlSafe(sql.to_owned());
    if let Some((admin, name)) = &rig.postgres {
        let options = (*admin.connect_options()).clone().database(name);
        let pool = sqlx::PgPool::connect_with(options).await.unwrap();
        sqlx::raw_sql(sql).execute(&pool).await.unwrap();
        pool.close().await;
    } else {
        let url = format!("sqlite:{}", rig.dir.path().join("db.sqlite").display());
        let pool = sqlx::SqlitePool::connect(&url).await.unwrap();
        sqlx::raw_sql(sql).execute(&pool).await.unwrap();
        pool.close().await;
    }
}
