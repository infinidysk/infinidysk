//! The SQLite → PostgreSQL copy. Tests that need a server run when
//! `INFINIDYSK_TEST_POSTGRES_URL` points at one whose user may create databases.

use infinidysk_core::{
    BlobId, ByteRange, InfoHash, ItemId, ItemKind, JobId, PatchId,
    repair::{Patch, Source as Posted},
};
use infinidysk_db::torrents::{
    NewTorrentJob, PublishedFile, Reserved, TorrentChange, TorrentClaim, TorrentOrigin,
    TorrentOutput, TorrentStamp, TorrentStep, TorrentSubmission, TorrentWork,
};
use infinidysk_db::transfer::{self, Capture, PgConnection};
use infinidysk_db::{
    ArrOwner, Blocklisted, Conversion, Db, HELD_FOR_UPGRADE, Handoff, HealthCheck, HealthResult,
    HealthState, HealthStatus, HistoryEntry, Item, JobStatus, QueueEntry, Recheck, Repair,
    Superseded,
    repair::Owner,
    repair_bucket::{Mode, Object, RecoverySaved},
};
use sqlx::{AssertSqlSafe, SqlitePool};
use std::path::PathBuf;
use std::time::Duration;

/// Every table, as the copy lists them.
const ALL: [&str; 39] = [
    "blobs",
    "repair_patches",
    "repair_patch_copies",
    "repair_bucket",
    "repair_bucket_sets",
    "repair_bucket_recovery",
    "repair_bucket_inventory",
    "repair_bucket_history",
    "items",
    "queue",
    "repair_jobs",
    "repair_coverage",
    "legacy_repair_articles",
    "history",
    "health_checks",
    "media_probes",
    "rejected_releases",
    "rejected_articles",
    "arr_refresh",
    "search_reservations",
    "replacement_attempts",
    "replacement_media",
    "replacement_results",
    "replacement_imports",
    "replacement_reports",
    "arr_owners",
    "arr_events",
    "config",
    "accounts",
    "handoff_files",
    "library_files",
    "unlinked_files",
    "debrid_accounts",
    "torrent_manifests",
    "torrent_jobs",
    "torrent_sources",
    "torrent_files",
    "retired_hosted_items",
    "replacement_holds",
];

struct Sqlite {
    db: Db,
    raw: SqlitePool,
    path: PathBuf,
}

impl Sqlite {
    async fn open() -> Self {
        let path = std::env::temp_dir().join(format!("infinidysk-db-{}.sqlite", ItemId::new()));
        let url = format!("sqlite:{}", path.display());
        let db = Db::connect(&url).await.expect("connect");
        let raw = SqlitePool::connect(&url).await.expect("open");
        Self { db, raw, path }
    }

    async fn close(self) {
        self.raw.close().await;
        self.db.close().await;
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", self.path.display()));
        }
    }

    async fn exec(&self, sql: &str) {
        sqlx::raw_sql(AssertSqlSafe(sql.to_owned()))
            .execute(&self.raw)
            .await
            .expect(sql);
    }

    /// Tables with a row in the change table.
    async fn logged(&self) -> Vec<String> {
        sqlx::query_scalar("SELECT DISTINCT tbl FROM pg_sync_changes ORDER BY tbl")
            .fetch_all(&self.raw)
            .await
            .expect("query")
    }
}

fn sorted(mut tables: Vec<&str>) -> Vec<String> {
    tables.sort_unstable();
    tables.into_iter().map(str::to_owned).collect()
}

/// A throwaway PostgreSQL database.
struct Pg {
    admin: sqlx::PgPool,
    name: String,
    url: String,
}

impl Pg {
    async fn create() -> Option<Self> {
        let Ok(admin_url) = std::env::var("INFINIDYSK_TEST_POSTGRES_URL") else {
            eprintln!("skipped: INFINIDYSK_TEST_POSTGRES_URL is not set");
            return None;
        };
        let name = format!("infinidysk_test_{}", ItemId::new().0.simple());
        let admin = sqlx::PgPool::connect(&admin_url)
            .await
            .expect("connect admin");
        sqlx::query(AssertSqlSafe(format!("CREATE DATABASE {name}")))
            .execute(&admin)
            .await
            .expect("create");
        let (base, _) = admin_url.rsplit_once('/').expect("url has a database path");
        let url = format!("{base}/{name}");
        Some(Self { admin, name, url })
    }

    /// A migrated transfer connection.
    async fn target(&self) -> PgConnection {
        let mut conn = transfer::connect(&self.url, Duration::from_secs(5))
            .await
            .expect("connect");
        transfer::migrate(&mut conn).await.expect("migrate");
        conn
    }

    async fn drop(self) {
        sqlx::query(AssertSqlSafe(format!(
            "DROP DATABASE {} WITH (FORCE)",
            self.name
        )))
        .execute(&self.admin)
        .await
        .expect("drop");
        self.admin.close().await;
    }
}

struct Seeded {
    dir: Item,
    sub: Item,
    inner: Item,
    file: Item,
    meta: BlobId,
    history: JobId,
    /// A queued import waiting for `waiting`, its PAR2 repair.
    queued: JobId,
    waiting: uuid::Uuid,
}

/// A torrent of `client` on `account`, submitted at `at`.
fn torrent(id: JobId, client: uuid::Uuid, account: uuid::Uuid, at: i64) -> NewTorrentJob<'static> {
    NewTorrentJob {
        id,
        created_at: at,
        origin: TorrentOrigin::Client,
        client: Some(client),
        arr_instance: None,
        info_hash: InfoHash([7; 20]),
        account,
        downloads: true,
        category: "tv",
        name: "Pack",
        selection: Some(&[0, 1]),
        total_bytes: 20,
        source: b"source",
    }
}

/// Submits [`torrent`] with an add that has no answer yet, so it holds the claim.
async fn claim_torrent(db: &Db, new: &NewTorrentJob<'_>) -> TorrentStamp {
    let TorrentSubmission::Created(job) = db.submit_torrent(new).await.expect("submit") else {
        panic!("not created")
    };
    let add = TorrentChange::Add { known: &["other"] };
    let stamp = job.stamp();
    let begun = db.begin_torrent_change(&stamp, add, new.created_at);
    match begun.await.expect("begin") {
        TorrentClaim::Taken(stamp) => stamp,
        other => panic!("not claimed: {other:?}"),
    }
}

/// Submits [`torrent`] and reserves folder `name` below `parent` for it.
async fn reserve_torrent(
    db: &Db,
    new: &NewTorrentJob<'_>,
    parent: &Item,
    name: &str,
) -> (TorrentStamp, Item) {
    let stamp = claim_torrent(db, new).await;
    let step = TorrentStep {
        remote_id: Some("remote"),
        manifest: Some(b"layout"),
        ..TorrentStep::to(TorrentWork::Verifying)
    };
    let stamp = db
        .advance_torrent(&stamp, &step, new.created_at + 1)
        .await
        .expect("advance")
        .expect("current");
    let folder = Item::child(parent, name, ItemKind::Directory).expect("valid");
    match db
        .reserve_torrent_folder(&stamp, &folder, b"plan", new.created_at + 2)
        .await
        .expect("reserve")
    {
        Reserved::Done(stamp) => (stamp, folder),
        other => panic!("not reserved: {other:?}"),
    }
}

/// Publishes a reserved torrent with two files and deletes the first of them.
async fn publish_torrent(db: &Db, stamp: &TorrentStamp, folder: Item) -> ItemId {
    let mut items = vec![folder];
    let mut files = Vec::new();
    for name in ["a.mkv", "b.mkv"] {
        let mut item = Item::child(&items[0], name, ItemKind::TorrentFile).expect("valid");
        item.size = Some(10);
        files.push(PublishedFile {
            item: item.id,
            index: None,
            path: name.to_owned(),
            info_hash: InfoHash([7; 20]),
            remote_id: "remote".to_owned(),
            remote_file_id: name.to_owned(),
            proof: Some("etag".to_owned()),
        });
        items.push(item);
    }
    let output = TorrentOutput {
        items: &items,
        files: &files,
        handoffs: &[],
        storage: "/mnt/tv/Pack",
    };
    assert!(
        db.publish_torrent(stamp, &output, 1)
            .await
            .expect("publish")
    );
    assert!(db.finish_torrent(stamp, 2).await.expect("finish"));
    db.delete_item(items[1].id).await.expect("delete");
    items[2].id
}

/// One row or more in every table.
async fn seed(s: &Sqlite) -> Seeded {
    let db = &s.db;
    let content = db
        .item_by_path("/content")
        .await
        .expect("query")
        .expect("seeded");
    let nzb = BlobId::new();
    let meta = BlobId::new();
    let mut dir = Item::child(&content, "job", ItemKind::Directory).expect("valid");
    dir.nzb_blob = Some(nzb);
    let mut file = Item::child(&dir, "b.mkv", ItemKind::NzbFile).expect("valid");
    file.meta_blob = Some(meta);
    file.nzb_blob = Some(nzb);
    file.size = Some(5 << 32);
    let mut other = Item::child(&dir, "a.mkv", ItemKind::Multipart).expect("valid");
    other.encrypted = true;
    let sub = Item::child(&dir, "sub", ItemKind::Directory).expect("valid");
    let inner = Item::child(&sub, "c.mkv", ItemKind::NzbFile).expect("valid");
    db.insert(
        &[dir.clone(), file.clone(), other, sub.clone(), inner.clone()],
        &[(nzb, b"nzb"), (meta, b"meta")],
    )
    .await
    .expect("insert");
    let repairing = HealthStatus {
        state: HealthState::Repairing,
        ..HealthStatus::default()
    };
    db.set_health(inner.id, &repairing, Recheck::None)
        .await
        .expect("health");
    let marker = Blocklisted {
        arr: uuid::Uuid::now_v7(),
        since: 7,
    };
    assert!(
        db.set_blocklisted(inner.id, Some(marker))
            .await
            .expect("marker")
    );
    let source = db
        .repair_source(Owner::Item(file.id))
        .await
        .expect("source")
        .expect("exists");
    let patch = Patch {
        id: PatchId::new(),
        source: Posted {
            set: [1; 16],
            file: [2; 16],
            range: ByteRange { start: 0, end: 3 },
            file_length: 3,
            message_id: Some("patch@loopback".into()),
            part: None,
            total: None,
        },
        sha256: [3; 32],
    };
    assert!(
        db.publish_patches((), &source, &[patch])
            .await
            .expect("publish")
    );
    let bucket = db
        .bind_repair_bucket([7; 32], "v1/marker/1", [8; 32], Mode::Active, 1)
        .await
        .expect("bind")
        .expect("unbound");
    let stored = |kind: &str| Object {
        key: format!(
            "{kind}x{}{}",
            if kind == "v1/index/" { '/' } else { '.' },
            "05".repeat(32)
        ),
        sha256: [5; 32],
        encoded_bytes: 9,
    };
    let work = db
        .pending_patch_copies(&bucket, None, 0, 1)
        .await
        .expect("pending");
    assert!(
        db.plan_patch_copy(&bucket, &work[0], &stored("v1/patch/"))
            .await
            .expect("plan")
    );
    assert!(
        db.confirm_patch_copy(&bucket, &work[0], &stored("v1/patch/"), 2)
            .await
            .expect("confirm")
    );
    assert!(
        db.save_bucket_index(&bucket, &source, [1; 16], 4, &stored("v1/index/"), 2)
            .await
            .expect("index")
    );
    assert_eq!(
        db.save_bucket_recovery(&bucket, &source, [1; 16], 4, 0, &stored("v1/recovery/"), 2)
            .await
            .expect("recovery"),
        RecoverySaved::Saved
    );
    assert!(
        db.record_set_inventory(&bucket, &source, &[[1; 16], [9; 16]])
            .await
            .expect("inventory")
    );
    let queued = JobId::new();
    db.enqueue(
        &QueueEntry {
            id: queued,
            created_at: 1,
            file_name: "job.nzb".into(),
            job_name: "job".into(),
            category: "tv".into(),
            priority: 0,
            post_processing: 3,
            nzb_blob: BlobId::new(),
            nzb_size: 3,
            total_bytes: 5 << 32,
            paused: true,
            retry_at: Some(10),
            attempts: 2,
            stuck_count: 0,
            last_error: Some("busy".into()),
            content_hash: None,
        },
        b"queued nzb",
    )
    .await
    .expect("enqueue");
    let history = JobId::new();
    for (id, dir) in [(history, Some(dir.id)), (JobId::new(), None)] {
        db.add_history(
            &HistoryEntry {
                id,
                created_at: 2,
                file_name: "job.nzb".into(),
                job_name: "job".into(),
                category: "tv".into(),
                status: JobStatus::Completed,
                total_bytes: 10,
                download_seconds: 3,
                fail_message: None,
                download_dir: dir,
                nzb_blob: None,
                storage: Some("/mnt/job".into()),
            },
            &[],
            &[],
        )
        .await
        .expect("history");
    }
    db.record_health_check(&HealthCheck {
        created_at: 7,
        item_id: file.id,
        path: file.path.clone(),
        result: HealthResult::Missing,
        repair: Repair::ActionNeeded,
        message: Some("gone".into()),
    })
    .await
    .expect("health");
    db.request_media_probe(file.id, 5).await.expect("probe");
    db.reject_release("release", &["<a@b>", "<c@d>"], 0, i64::MAX / 2)
        .await
        .expect("reject");
    s.exec("INSERT INTO arr_refresh (category, generation) VALUES ('movies', 1)")
        .await;
    let instance = uuid::Uuid::now_v7();
    assert!(
        db.reserve_searches(instance, "movie", &[1, 2], 10)
            .await
            .expect("reserve")
    );
    // Another file this one replaced, so its outcome is reported once.
    db.begin_replacement(
        ItemId::new(),
        "/movies/a.mkv",
        instance,
        "movie",
        &[1],
        false,
        10,
    )
    .await
    .expect("replacement");
    db.link_replacement(instance, "movie", &[1], file.id, 11, "job")
        .await
        .expect("import");
    // The first check of a file is kept for a late import.
    db.report_replacement(
        file.id,
        HealthResult::Healthy,
        |_| "passed".to_owned(),
        file.created_at,
    )
    .await
    .expect("replacement result");
    db.record_owner(instance, file.id, Some(7), "/tv/b.mkv", None)
        .await
        .expect("owner");
    db.push_arr_event(instance, b"{}").await.expect("event");
    db.write_config(&[("a", "1"), ("b", "2")], &[])
        .await
        .expect("config");
    assert!(db.create_admin("admin", "hash").await.expect("admin"));
    db.record_handoffs(&[Handoff {
        path: "/library/b.mkv".into(),
        item: file.id,
        job: None,
        size: None,
    }])
    .await
    .expect("handoff");
    db.note_unlinked(&[file.id], &[file.id], 5, 0)
        .await
        .expect("unlinked");
    db.put_conversion(&Conversion {
        source: "/library/x.mkv".into(),
        target: "/library/y.strm".into(),
        item: file.id,
        state: 1,
        from_link: true,
        to_link: false,
        original: "o".into(),
        written: "w".into(),
        owners: "[]".into(),
        reason: None,
    })
    .await
    .expect("conversion");
    db.request_par2(Owner::Item(file.id), false, 7)
        .await
        .expect("repair request");
    db.claim_par2(7)
        .await
        .expect("claim with file coverage")
        .expect("queued repair");
    let waiting = db
        .request_par2(Owner::Queue(queued), false, 8)
        .await
        .expect("import repair request")
        .expect("import repair");
    db.retry_job_after_par2(queued, waiting, 1_000, "Waiting for PAR2 repair.")
        .await
        .expect("park");
    {
        use sha2::{Digest as _, Sha256};
        db.stage_legacy_repair(
            &"A".repeat(64),
            b"{}",
            b"candidate",
            &Sha256::digest(b"candidate"),
            |_, _| true,
        )
        .await
        .expect("legacy candidate");
    }
    let account = uuid::Uuid::now_v7();
    db.verify_debrid_account(account, "torbox", &"a".repeat(64), &"f".repeat(64), 1)
        .await
        .expect("account");
    let new = torrent(JobId::new(), uuid::Uuid::now_v7(), account, 100);
    let (stamp, folder) = reserve_torrent(db, &new, &content, "Pack").await;
    publish_torrent(db, &stamp, folder).await;
    let owner = ArrOwner {
        item: file.id,
        file_id: Some(7),
        path: "/tv/b.mkv".to_owned(),
        remap_pending: false,
    };
    let why = Superseded {
        kind: "episode",
        media: &[1, 2],
        reason: HELD_FOR_UPGRADE,
        at: 9,
    };
    db.hold_before(instance, &owner, None, &why)
        .await
        .expect("hold");
    Seeded {
        dir,
        sub,
        inner,
        file,
        meta,
        history,
        queued,
        waiting,
    }
}

#[tokio::test]
async fn capture_logs_every_table() {
    let s = Sqlite::open().await;
    s.db.start_capture().await.expect("capture");
    seed(&s).await;
    assert_eq!(s.logged().await, sorted(ALL.to_vec()), "inserts");
    assert!(s.db.pending_changes().await.expect("count") > 0);

    s.exec("DELETE FROM pg_sync_changes").await;
    for table in ALL {
        let first: String =
            sqlx::query_scalar("SELECT name FROM pragma_table_info($1) ORDER BY cid LIMIT 1")
                .bind(table)
                .fetch_one(&s.raw)
                .await
                .expect("column");
        s.exec(&format!("UPDATE {table} SET {first} = {first}"))
            .await;
    }
    assert_eq!(s.logged().await, sorted(ALL.to_vec()), "updates");

    s.exec("DELETE FROM pg_sync_changes").await;
    for table in ALL.iter().rev() {
        s.exec(&format!("DELETE FROM {table}")).await;
    }
    assert_eq!(s.logged().await, sorted(ALL.to_vec()), "deletes");
    s.close().await;
}

#[tokio::test]
async fn capture_state_follows_objects() {
    let s = Sqlite::open().await;
    assert_eq!(s.db.capture().await.expect("capture"), Capture::Off);
    assert_eq!(s.db.pending_changes().await.expect("count"), 0);
    s.db.start_capture().await.expect("start");
    assert_eq!(s.db.capture().await.expect("capture"), Capture::Intact);
    s.exec(
        "CREATE TABLE config_new (key TEXT PRIMARY KEY NOT NULL, value TEXT NOT NULL); \
         INSERT INTO config_new SELECT key, value FROM config; \
         DROP TABLE config; ALTER TABLE config_new RENAME TO config;",
    )
    .await;
    assert_eq!(s.db.capture().await.expect("capture"), Capture::Broken);
    s.db.start_capture().await.expect("restart");
    assert_eq!(s.db.capture().await.expect("capture"), Capture::Intact);
    s.db.stop_capture().await.expect("stop");
    assert_eq!(s.db.capture().await.expect("capture"), Capture::Off);
    s.db.stop_capture().await.expect("stop is idempotent");
    s.close().await;
}

#[tokio::test]
async fn capture_ignores_other_pg_sync_objects() {
    let s = Sqlite::open().await;
    s.exec("CREATE TABLE pg_sync_notes (note TEXT); INSERT INTO pg_sync_notes VALUES ('kept')")
        .await;
    assert_eq!(s.db.capture().await.expect("capture"), Capture::Off);
    s.db.start_capture().await.expect("start");
    assert_eq!(s.db.capture().await.expect("capture"), Capture::Intact);
    s.db.stop_capture().await.expect("stop");
    let kept: String = sqlx::query_scalar("SELECT note FROM pg_sync_notes")
        .fetch_one(&s.raw)
        .await
        .expect("still there");
    assert_eq!(kept, "kept");
    s.close().await;
}

#[tokio::test]
async fn copy_needs_capture() {
    let s = Sqlite::open().await;
    let Some(pg) = Pg::create().await else {
        s.close().await;
        return;
    };
    let mut target = pg.target().await;
    assert!(matches!(
        s.db.copy_all(&mut target, |_| {}).await,
        Err(infinidysk_db::Error::NotCapturing)
    ));
    drop(target);
    pg.drop().await;
    s.close().await;
}

async fn sorted_ids(db: &Db) -> Vec<ItemId> {
    let mut ids = db.item_ids().await.expect("ids");
    ids.sort_unstable_by_key(|id| id.0);
    ids
}

#[tokio::test]
async fn copy_then_verify_matches() {
    let Some(pg) = Pg::create().await else { return };
    let s = Sqlite::open().await;
    let seeded = seed(&s).await;
    s.db.start_capture().await.expect("capture");
    let mut target = pg.target().await;
    let reports = std::sync::Mutex::new(Vec::new());
    s.db.copy_all(&mut target, |p| reports.lock().expect("lock").push(p))
        .await
        .expect("copy");
    assert!(
        reports
            .lock()
            .expect("lock")
            .iter()
            .any(|p| p.table == "items" && p.done == p.total && p.total > 0)
    );
    assert_eq!(s.db.sync(&mut target, true, |_| {}).await.expect("sync"), 0);
    drop(target);
    let copy = Db::connect(&pg.url).await.expect("open target");
    assert_eq!(
        copy.config().await.expect("config"),
        s.db.config().await.expect("config")
    );
    assert_eq!(sorted_ids(&copy).await, sorted_ids(&s.db).await);
    let health = |db: &Db| {
        let db = db.clone();
        async move {
            let (_, status) = db
                .health(seeded.inner.id)
                .await
                .expect("health")
                .expect("exists");
            status
        }
    };
    let copied = health(&copy).await;
    assert!(
        copied.blocklisted.is_some(),
        "the blocklist marker is copied"
    );
    assert_eq!(copied, health(&s.db).await);
    assert_eq!(
        copy.admin().await.expect("admin"),
        s.db.admin().await.expect("admin")
    );
    // The import keeps its wait, and ending the repair on the copy ends it.
    let retry_at = |db: &Db| {
        let db = db.clone();
        async move {
            db.queue()
                .await
                .expect("queue")
                .into_iter()
                .find(|job| job.id == seeded.queued)
                .expect("queued")
                .retry_at
        }
    };
    assert_eq!(retry_at(&copy).await, Some(1_000));
    copy.cancel_par2(seeded.waiting, 9).await.expect("cancel");
    assert_eq!(retry_at(&copy).await, None);
    copy.close().await;
    pg.drop().await;
    s.close().await;
}

#[tokio::test]
async fn changes_during_capture_reach_target() {
    let Some(pg) = Pg::create().await else { return };
    let s = Sqlite::open().await;
    let seeded = seed(&s).await;
    s.db.start_capture().await.expect("capture");
    let mut target = pg.target().await;
    s.db.copy_all(&mut target, |_| {}).await.expect("copy");

    let added = Item::child(&seeded.dir, "d.mkv", ItemKind::NzbFile).expect("valid");
    s.db.insert(&[added], &[]).await.expect("insert");
    s.db.update_blob(seeded.meta, b"meta2").await.expect("blob");
    assert_eq!(
        s.db.delete_history(&[seeded.history])
            .await
            .expect("history"),
        1
    );
    // Rename a folder, then move its child out and delete the folder.
    let (sub, inner) = (seeded.sub.id.0, seeded.inner.id.0);
    let renamed = format!("{}2", seeded.sub.path);
    sqlx::query("UPDATE items SET name = 'sub2', path = $1 WHERE id = $2")
        .bind(&renamed)
        .bind(sub)
        .execute(&s.raw)
        .await
        .expect("rename");
    sqlx::query("UPDATE items SET path = $1 WHERE id = $2")
        .bind(format!("{renamed}/c.mkv"))
        .bind(inner)
        .execute(&s.raw)
        .await
        .expect("rename child");
    sqlx::query("UPDATE items SET parent_id = $1, path = $2 WHERE id = $3")
        .bind(seeded.dir.id.0)
        .bind(format!("{}/c.mkv", seeded.dir.path))
        .bind(inner)
        .execute(&s.raw)
        .await
        .expect("move");
    s.db.delete_item(seeded.sub.id)
        .await
        .expect("delete folder");
    // Swap two paths: only parking keeps the unique index happy.
    let mut tx = s.raw.begin().await.expect("begin");
    for (path, id) in [
        ("/swap".to_owned(), seeded.file.id.0),
        (seeded.file.path.clone(), inner),
        (format!("{}/c.mkv", seeded.dir.path), seeded.file.id.0),
    ] {
        sqlx::query("UPDATE items SET path = $1 WHERE id = $2")
            .bind(path)
            .bind(id)
            .execute(&mut *tx)
            .await
            .expect("swap");
    }
    tx.commit().await.expect("commit");
    s.db.set_admin("root", "hash2").await.expect("admin");
    s.db.write_config(&[("c", "3")], &["a"])
        .await
        .expect("config");

    let applied = s.db.sync(&mut target, true, |_| {}).await.expect("sync");
    assert!(applied > 0);
    assert_eq!(s.db.pending_changes().await.expect("count"), 0);
    assert_eq!(
        s.db.sync(&mut target, true, |_| {}).await.expect("again"),
        0
    );
    drop(target);
    let copy = Db::connect(&pg.url).await.expect("open target");
    assert_eq!(
        copy.admin().await.expect("admin"),
        s.db.admin().await.expect("admin")
    );
    assert_eq!(
        copy.item(seeded.inner.id)
            .await
            .expect("item")
            .map(|i| i.path),
        Some(seeded.file.path.clone())
    );
    assert!(copy.item(seeded.sub.id).await.expect("item").is_none());
    copy.close().await;
    pg.drop().await;
    s.close().await;
}

/// A torrent that was removed and added again, twice between two passes, hands its unique
/// places to a row that is copied before the old one. A hosted file that goes meanwhile
/// is retired once, by the source or by the target's own trigger.
#[tokio::test]
async fn a_torrent_added_again_between_two_passes_reaches_the_target() {
    let Some(pg) = Pg::create().await else { return };
    let s = Sqlite::open().await;
    let db = &s.db;
    let content = db
        .item(ItemId::CONTENT)
        .await
        .expect("query")
        .expect("seeded");
    let (client, account) = (uuid::Uuid::now_v7(), uuid::Uuid::now_v7());
    // Ids fall, so the copy meets the newest job first.
    let id = |n| JobId(uuid::Uuid::from_u128(n));
    let first = torrent(id(30), client, account, 100);
    let (stamp, folder) = reserve_torrent(db, &first, &content, "Pack").await;
    db.start_capture().await.expect("capture");
    let mut target = pg.target().await;
    db.copy_all(&mut target, |_| {}).await.expect("copy");

    let mut last = (stamp, folder);
    for (n, at) in [(20, 200), (10, 300)] {
        let removed = db
            .detach_torrents(client, &[last.0.id], at)
            .await
            .expect("detach");
        db.clear_torrent_reservation(&removed[0].stamp(), at)
            .await
            .expect("clear")
            .expect("reserved");
        let again = torrent(id(n), client, account, at + 1);
        last = reserve_torrent(db, &again, &content, "Pack").await;
        // An open claim moves on as well.
        let add = TorrentChange::Add { known: &[] };
        assert!(matches!(
            db.begin_torrent_change(&last.0, add, at + 5)
                .await
                .expect("begin"),
            TorrentClaim::Stale
        ));
    }
    assert!(db.sync(&mut target, true, |_| {}).await.expect("sync") > 0);

    let kept = publish_torrent(db, &last.0, last.1).await;
    db.sync(&mut target, true, |_| {}).await.expect("sync");
    let dir = db
        .job_dir(last.0.id)
        .await
        .expect("query")
        .expect("a folder");
    let dir = db
        .item_by_path(&dir)
        .await
        .expect("query")
        .expect("a folder");
    db.delete_item(dir.id).await.expect("delete");
    db.sync(&mut target, true, |_| {}).await.expect("sync");
    drop(target);
    let copy = Db::connect(&pg.url).await.expect("open target");
    let sorted = |mut ids: Vec<ItemId>| {
        ids.sort_unstable_by_key(|id| id.0);
        ids
    };
    let retired = sorted(copy.retired_hosted_items().await.expect("query"));
    assert_eq!(
        retired,
        sorted(db.retired_hosted_items().await.expect("query"))
    );
    assert!(retired.contains(&kept) && retired.len() == 2);
    assert_eq!(
        copy.client_torrents(client).await.expect("query"),
        db.client_torrents(client).await.expect("query")
    );
    copy.close().await;
    pg.drop().await;
    s.close().await;
}

#[tokio::test]
async fn sync_detects_divergence() {
    let Some(pg) = Pg::create().await else { return };
    let s = Sqlite::open().await;
    seed(&s).await;
    s.db.start_capture().await.expect("capture");
    let mut target = pg.target().await;
    s.db.copy_all(&mut target, |_| {}).await.expect("copy");
    sqlx::query("UPDATE config SET value = 'changed' WHERE key = 'a'")
        .execute(&mut target)
        .await
        .expect("diverge");
    let error =
        s.db.sync(&mut target, true, |_| {})
            .await
            .expect_err("mismatch");
    assert!(matches!(error, infinidysk_db::Error::Mismatch("config")));
    assert!(error.needs_full_copy());
    drop(target);
    pg.drop().await;
    s.close().await;
}

#[tokio::test]
async fn check_target_reports_foreign_and_used_tables() {
    let Some(pg) = Pg::create().await else { return };
    let empty = transfer::check_target(&pg.url).await.expect("check");
    assert!(empty.foreign_tables.is_empty() && empty.used.is_empty());
    assert!(empty.can_create);
    assert!(!empty.version.is_empty() && !empty.collation.is_empty());

    let mut conn = pg.target().await;
    let migrated = transfer::check_target(&pg.url).await.expect("check");
    assert_eq!(migrated.used, Vec::<&str>::new());
    sqlx::query("INSERT INTO blobs (id, data) VALUES ($1, $2)")
        .bind(uuid::Uuid::now_v7())
        .bind(&b"x"[..])
        .execute(&mut conn)
        .await
        .expect("blob");
    assert_eq!(
        transfer::check_target(&pg.url).await.expect("check").used,
        ["blobs"]
    );
    sqlx::query("CREATE TABLE other (x int)")
        .execute(&mut conn)
        .await
        .expect("create");
    assert_eq!(
        transfer::check_target(&pg.url)
            .await
            .expect("check")
            .foreign_tables,
        ["other"]
    );
    drop(conn);
    pg.drop().await;
}
