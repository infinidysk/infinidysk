//! Torrent jobs and hosted files, on SQLite and, when `INFINIDYSK_TEST_POSTGRES_URL` points
//! at a server whose user may create databases, on PostgreSQL.

use infinidysk_core::{InfoHash, ItemId, ItemKind, JobId};
use infinidysk_db::torrents::{
    NewTorrentJob, PublishedFile, Reserved, TorrentChange, TorrentClaim, TorrentJob, TorrentOrigin,
    TorrentOutput, TorrentStamp, TorrentState, TorrentStep, TorrentSubmission, TorrentWork,
};
use infinidysk_db::{
    ArrOwner, Db, HELD_FOR_UPGRADE, Handoff, HistoryEntry, Item, JobStatus, ReplacementHold,
    Superseded,
};
use sqlx::AssertSqlSafe;
use std::path::PathBuf;
use uuid::Uuid;

mod access;
mod cleanup;
mod clients;
mod health;
mod holds;
mod jobs;
mod publish;
mod races;
mod schema;

/// A database of its own, removed by [`Fixture::close`].
struct Fixture {
    db: Db,
    url: String,
    kind: Kind,
}

enum Kind {
    Sqlite(PathBuf),
    Postgres { admin: sqlx::PgPool, name: String },
}

/// One fresh database per backend.
async fn fixtures() -> Vec<Fixture> {
    let path = std::env::temp_dir().join(format!("infinidysk-db-{}.sqlite", ItemId::new()));
    let url = format!("sqlite:{}", path.display());
    let db = Db::connect(&url).await.expect("connect");
    let mut all = vec![Fixture {
        db,
        url,
        kind: Kind::Sqlite(path),
    }];
    if let Ok(admin_url) = std::env::var("INFINIDYSK_TEST_POSTGRES_URL") {
        let name = format!("infinidysk_test_{}", ItemId::new().0.simple());
        let admin = sqlx::PgPool::connect(&admin_url).await.expect("admin");
        sqlx::query(AssertSqlSafe(format!("CREATE DATABASE {name}")))
            .execute(&admin)
            .await
            .expect("create");
        let (base, _) = admin_url.rsplit_once('/').expect("url has a database path");
        let url = format!("{base}/{name}");
        let db = Db::connect(&url).await.expect("connect");
        all.push(Fixture {
            db,
            url,
            kind: Kind::Postgres { admin, name },
        });
    } else {
        eprintln!("skipped on PostgreSQL: INFINIDYSK_TEST_POSTGRES_URL is not set");
    }
    all
}

impl Fixture {
    /// Runs `sql` beside the API under test.
    async fn exec(&self, sql: &str) {
        let sql = AssertSqlSafe(sql.to_owned());
        if self.url.starts_with("sqlite:") {
            let pool = sqlx::SqlitePool::connect(&self.url).await.expect("open");
            sqlx::raw_sql(sql).execute(&pool).await.expect("sql");
            pool.close().await;
        } else {
            let pool = sqlx::PgPool::connect(&self.url).await.expect("open");
            sqlx::raw_sql(sql).execute(&pool).await.expect("sql");
            pool.close().await;
        }
    }

    async fn count(&self, sql: &str) -> i64 {
        let sql = AssertSqlSafe(sql.to_owned());
        if self.url.starts_with("sqlite:") {
            let pool = sqlx::SqlitePool::connect(&self.url).await.expect("open");
            let n = sqlx::query_scalar(sql).fetch_one(&pool).await.expect("sql");
            pool.close().await;
            n
        } else {
            let pool = sqlx::PgPool::connect(&self.url).await.expect("open");
            let n = sqlx::query_scalar(sql).fetch_one(&pool).await.expect("sql");
            pool.close().await;
            n
        }
    }

    async fn close(self) {
        self.db.close().await;
        match self.kind {
            Kind::Sqlite(path) => {
                for suffix in ["", "-wal", "-shm"] {
                    let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
                }
            }
            Kind::Postgres { admin, name } => {
                sqlx::query(AssertSqlSafe(format!("DROP DATABASE {name} WITH (FORCE)")))
                    .execute(&admin)
                    .await
                    .expect("drop");
                admin.close().await;
            }
        }
    }
}

/// Info hash number `n`.
fn hash(n: u8) -> InfoHash {
    InfoHash([n; 20])
}

/// A torrent submitted at `at` in category `tv` on `account`.
fn torrent(client: Option<Uuid>, account: Uuid, n: u8, at: i64) -> NewTorrentJob<'static> {
    NewTorrentJob {
        id: JobId::new(),
        created_at: at,
        origin: if client.is_some() {
            TorrentOrigin::Client
        } else {
            TorrentOrigin::Manual
        },
        client,
        arr_instance: None,
        info_hash: hash(n),
        account,
        downloads: true,
        category: "tv",
        name: "Pack",
        selection: None,
        total_bytes: 0,
        source: b"source",
    }
}

async fn created(db: &Db, new: &NewTorrentJob<'_>) -> TorrentJob {
    match db.submit_torrent(new).await.expect("submit") {
        TorrentSubmission::Created(job) => job,
        other => panic!("not created: {other:?}"),
    }
}

async fn job(db: &Db, id: JobId) -> TorrentJob {
    db.torrent_job(id).await.expect("query").expect("stored")
}

async fn begin(db: &Db, stamp: &TorrentStamp, now: i64) -> TorrentStamp {
    let change = TorrentChange::Add { known: &[] };
    match db
        .begin_torrent_change(stamp, change, now)
        .await
        .expect("begin")
    {
        TorrentClaim::Taken(stamp) => stamp,
        other => panic!("no claim: {other:?}"),
    }
}

/// Folder `/content/<name>`, created when missing.
async fn category(db: &Db, name: &str) -> Item {
    let path = format!("/content/{name}");
    if let Some(found) = db.item_by_path(&path).await.expect("query") {
        return found;
    }
    let content = db
        .item(ItemId::CONTENT)
        .await
        .expect("query")
        .expect("root");
    let dir = Item::child(&content, name, ItemKind::Directory).expect("valid");
    db.insert(std::slice::from_ref(&dir), &[])
        .await
        .expect("insert");
    dir
}

/// A publication: its folder, what is in it and its records.
struct Publication {
    items: Vec<Item>,
    files: Vec<PublishedFile>,
    handoffs: Vec<Handoff>,
    storage: String,
}

impl Publication {
    /// `folder` below `category` with a 10 byte file at each of `paths`, one folder deep at
    /// most, handed off below `/mnt/<category>/<folder>`.
    fn new(category: &Item, folder: &str, job: JobId, paths: &[&str]) -> Self {
        let dir = Item::child(category, folder, ItemKind::Directory).expect("valid");
        let storage = format!("/mnt/{}/{folder}", category.name);
        let (mut items, mut files, mut handoffs) = (vec![dir.clone()], Vec::new(), Vec::new());
        for (n, path) in paths.iter().enumerate() {
            let parent = if let Some((sub, _)) = path.split_once('/') {
                if let Some(found) = items.iter().find(|i| i.name == sub) {
                    found.clone()
                } else {
                    let sub = Item::child(&dir, sub, ItemKind::Directory).expect("valid");
                    items.push(sub.clone());
                    sub
                }
            } else {
                dir.clone()
            };
            let name = path.rsplit('/').next().expect("a name");
            let mut item = Item::child(&parent, name, ItemKind::TorrentFile).expect("valid");
            item.size = Some(10);
            files.push(PublishedFile {
                item: item.id,
                index: u32::try_from(n).ok(),
                path: format!("Pack/{path}"),
                info_hash: hash(0xee),
                remote_id: "remote".to_owned(),
                remote_file_id: n.to_string(),
                proof: Some("etag".to_owned()),
            });
            handoffs.push(Handoff {
                path: format!("{storage}/{path}.strm"),
                item: item.id,
                job: Some(job),
                size: None,
            });
            items.push(item);
        }
        Self {
            items,
            files,
            handoffs,
            storage,
        }
    }

    fn output(&self) -> TorrentOutput<'_> {
        TorrentOutput {
            items: &self.items,
            files: &self.files,
            handoffs: &self.handoffs,
            storage: &self.storage,
        }
    }

    fn dir(&self) -> &Item {
        &self.items[0]
    }

    /// The hosted items, in the order of the paths.
    fn hosted(&self) -> Vec<ItemId> {
        self.files.iter().map(|f| f.item).collect()
    }
}

/// Takes `job` from submission to a reserved folder; returns the stamp to publish with.
async fn reserved(db: &Db, job: &TorrentJob, folder: &Item, now: i64) -> TorrentStamp {
    let stamp = begin(db, &job.stamp(), now).await;
    let step = TorrentStep {
        remote_id: Some("remote"),
        manifest: Some(b"layout"),
        total_bytes: Some(20),
        ..TorrentStep::to(TorrentWork::Verifying)
    };
    let stamp = db
        .advance_torrent(&stamp, &step, now)
        .await
        .expect("advance")
        .expect("current");
    match db
        .reserve_torrent_folder(&stamp, folder, b"plan", now)
        .await
        .expect("reserve")
    {
        Reserved::Done(stamp) => stamp,
        other => panic!("not reserved: {other:?}"),
    }
}

/// Submits a torrent of `client` and commits it as `folder`; not completed yet.
async fn published(
    db: &Db,
    new: &NewTorrentJob<'_>,
    folder: &str,
    paths: &[&str],
) -> (TorrentStamp, Publication) {
    let tv = category(db, new.category).await;
    let job = created(db, new).await;
    let publication = Publication::new(&tv, folder, job.id, paths);
    let stamp = reserved(db, &job, publication.dir(), new.created_at + 1).await;
    assert!(
        db.publish_torrent(&stamp, &publication.output(), new.created_at + 2)
            .await
            .expect("publish")
    );
    (stamp, publication)
}

/// [`published`], then completed.
async fn completed(
    db: &Db,
    new: &NewTorrentJob<'_>,
    folder: &str,
    paths: &[&str],
) -> (TorrentJob, Publication) {
    let (stamp, publication) = published(db, new, folder, paths).await;
    assert!(
        db.finish_torrent(&stamp, new.created_at + 3)
            .await
            .expect("finish")
    );
    let job = job(db, stamp.id).await;
    assert_eq!(job.state, TorrentState::Completed);
    (job, publication)
}

/// A completed NZB download `folder` in `category` with one file, in history.
async fn nzb_download(db: &Db, category: &Item, folder: &str) -> (HistoryEntry, Vec<Item>) {
    let mut dir = Item::child(category, folder, ItemKind::Directory).expect("valid");
    dir.created_at = 1;
    let mut file = Item::child(&dir, "episode.mkv", ItemKind::NzbFile).expect("valid");
    file.created_at = 1;
    file.size = Some(10);
    let entry = HistoryEntry {
        id: JobId::new(),
        created_at: 1,
        file_name: format!("{folder}.nzb"),
        job_name: folder.to_owned(),
        category: category.name.clone(),
        status: JobStatus::Completed,
        total_bytes: 10,
        download_seconds: 1,
        fail_message: None,
        download_dir: Some(dir.id),
        nzb_blob: None,
        storage: None,
    };
    let items = vec![dir, file];
    db.add_history(&entry, &items, &[]).await.expect("history");
    (entry, items)
}

/// Holds `item`, the file of `arr` at `path`; `None` when there is no such item.
async fn held(db: &Db, arr: Uuid, item: ItemId, path: &str) -> Option<ReplacementHold> {
    let owner = ArrOwner {
        item,
        file_id: Some(7),
        path: path.to_owned(),
        remap_pending: false,
    };
    let why = Superseded {
        kind: "episode",
        media: &[11, 12],
        reason: HELD_FOR_UPGRADE,
        at: 5,
    };
    db.hold_before(arr, &owner, None, &why).await.expect("hold")
}

async fn exists(db: &Db, id: ItemId) -> bool {
    db.item(id).await.expect("query").is_some()
}
