//! The worker against simulated services, on SQLite and, when `INFINIDYSK_TEST_POSTGRES_URL`
//! points at a server whose user may create databases, on PostgreSQL.
//!
//! A crash is a worker that stops for good at a [`Point`]. The next one starts with nothing
//! but the database, the files on disk and what the service holds.

mod crashes;
mod jobs;
mod publishing;

use std::fs;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::time::Instant;

use infinidysk_core::{ItemId, ItemKind};
use infinidysk_db::torrents::TorrentOrigin;
use infinidysk_db::{Handoff, Item};
use infinidysk_debrid::{AccountConfig, Endpoints, FileRef, ReadLimits, ReadMode};
use infinidysk_nntp::Client;
use infinidysk_testkit::debrid::{self as fake, FakeDebrid, Options, Pack, Supply};
use sqlx::AssertSqlSafe;
use tempfile::TempDir;
use tokio::io::{AsyncReadExt as _, AsyncSeekExt as _};

use super::*;
use crate::handoff::{
    Answer, Existing, HandoffContent, HandoffError, HandoffJob, HandoffPlan, HandoffWriter, Placed,
    PlannedFile, Written, fingerprint, is_subtitle,
};
use crate::names;

/// Where a worker can stop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Point {
    AddRecorded,
    AddAnswered,
    SelectRecorded,
    SelectAnswered,
    Reserved,
    Written,
    Committed,
    ReadBack,
}

/// Stops the worker at a chosen point, until it is let go or for good.
#[derive(Default)]
pub(super) struct Crash {
    armed: Mutex<Option<Point>>,
    reached: Notify,
    go_on: Notify,
    lost_commit: AtomicBool,
}

impl Crash {
    fn arm(&self, point: Point) {
        *self.armed.lock().unwrap() = Some(point);
    }

    pub(super) async fn at(&self, point: Point) {
        if self
            .armed
            .lock()
            .unwrap()
            .take_if(|p| *p == point)
            .is_some()
        {
            self.reached.notify_one();
            self.go_on.notified().await;
        }
    }

    /// The commit worked, but its answer got lost.
    pub(super) fn committed(&self) -> Result<(), Stop> {
        if !self.lost_commit.swap(false, Ordering::Relaxed) {
            return Ok(());
        }
        let lost = infinidysk_db::Error::Corrupt("the reply was lost");
        Err(Stop::Db(infinidysk_db::Error::CommitUnconfirmed(Box::new(
            lost,
        ))))
    }

    async fn reached(&self) {
        let reached = tokio::time::timeout(Duration::from_secs(20), self.reached.notified());
        reached.await.expect("the worker gets to the point");
    }
}

const QUICK: Timing = Timing {
    answer: Duration::from_secs(10),
    glance: Duration::from_millis(20),
    backoff: Duration::from_millis(20),
    backoff_most: Duration::from_millis(100),
    settle: Duration::from_secs(1),
    search: Duration::from_millis(700),
    stall: Duration::from_secs(20),
    held: Duration::from_millis(50),
    full: Duration::from_millis(300),
    between_adds: Duration::from_millis(20),
    sample: Duration::from_mins(2),
    copy: Duration::from_mins(5),
};

const ACCOUNT: Uuid = Uuid::from_u128(7);
const SONARR: Uuid = Uuid::from_u128(100);
const OTHER: Uuid = Uuid::from_u128(200);

/// A database of its own, dropped with [`Database::close`].
struct Database {
    db: Db,
    url: String,
    admin: Option<(sqlx::PgPool, String)>,
    _dir: TempDir,
}

/// One fresh database per backend.
async fn databases() -> Vec<Database> {
    let dir = tempfile::tempdir().unwrap();
    let url = format!("sqlite:{}", dir.path().join("db.sqlite").display());
    let mut all = vec![Database {
        db: Db::connect(&url).await.unwrap(),
        url,
        admin: None,
        _dir: dir,
    }];
    if let Ok(admin_url) = std::env::var("INFINIDYSK_TEST_POSTGRES_URL") {
        let name = format!("infinidysk_test_{}", ItemId::new().0.simple());
        let admin = sqlx::PgPool::connect(&admin_url).await.unwrap();
        let create = AssertSqlSafe(format!("CREATE DATABASE {name}"));
        sqlx::query(create).execute(&admin).await.unwrap();
        let (base, _) = admin_url.rsplit_once('/').unwrap();
        let url = format!("{base}/{name}");
        all.push(Database {
            db: Db::connect(&url).await.unwrap(),
            url,
            admin: Some((admin, name)),
            _dir: tempfile::tempdir().unwrap(),
        });
    } else {
        eprintln!("skipped on PostgreSQL: INFINIDYSK_TEST_POSTGRES_URL is not set");
    }
    all
}

impl Database {
    /// Runs `sql` beside the API under test.
    async fn exec(&self, sql: &str) {
        let sql = AssertSqlSafe(sql.to_owned());
        if self.url.starts_with("sqlite:") {
            let pool = sqlx::SqlitePool::connect(&self.url).await.unwrap();
            sqlx::raw_sql(sql).execute(&pool).await.unwrap();
            pool.close().await;
        } else {
            let pool = sqlx::PgPool::connect(&self.url).await.unwrap();
            sqlx::raw_sql(sql).execute(&pool).await.unwrap();
            pool.close().await;
        }
    }

    async fn close(self) {
        self.db.close().await;
        if let Some((admin, name)) = self.admin {
            let drop = AssertSqlSafe(format!("DROP DATABASE {name} WITH (FORCE)"));
            sqlx::query(drop).execute(&admin).await.unwrap();
            admin.close().await;
        }
    }
}

/// Hands jobs off as links, or as pointers and copied subtitles below a folder.
struct Files(Mutex<Option<PathBuf>>);

impl Files {
    fn root(&self) -> Option<PathBuf> {
        self.0.lock().unwrap().clone()
    }

    fn holds(output: &Placed) -> bool {
        let mut bytes = Vec::new();
        fs::File::open(&output.path)
            .and_then(|mut f| f.read_to_end(&mut bytes))
            .is_ok_and(|_| fingerprint(&bytes) == output.print)
    }
}

impl HandoffWriter for Files {
    fn taken<'a>(&'a self, category: &'a str, folder: &'a str) -> Answer<'a, bool> {
        let taken = self
            .root()
            .is_some_and(|r| r.join(category).join(folder).exists());
        Box::pin(std::future::ready(Ok(taken)))
    }

    fn copies(&self, _: &[media::Kind], name: &str) -> bool {
        self.root().is_some() && is_subtitle(name)
    }

    fn plan<'a>(&'a self, job: HandoffJob<'a>) -> Answer<'a, HandoffPlan> {
        let plan = match self.root() {
            None => HandoffPlan {
                storage: format!("/mnt/completed-symlinks/{}/{}", job.category, job.folder),
                ..HandoffPlan::default()
            },
            Some(root) => {
                let storage = root.join(job.category).join(job.folder);
                let files = job.files.iter().filter_map(|f| {
                    let HandoffContent::Hosted(copy) = f.content else {
                        // An NZB job of these tests holds videos only.
                        return Some((f, None));
                    };
                    let video = names::is_video(f.path.last()?);
                    (video || copy.is_some()).then_some((f, copy))
                });
                let files = files.map(|(f, copy)| {
                    let path = f.path.iter().fold(storage.clone(), |p, part| p.join(part));
                    let path = if copy.is_none() {
                        path.with_extension("strm")
                    } else {
                        path
                    };
                    PlannedFile {
                        handoff: Handoff {
                            path: path.display().to_string(),
                            item: f.item,
                            job: Some(job.job),
                            size: copy.map(|bytes| bytes.len() as u64),
                        },
                        bytes: copy.map_or_else(|| f.item.to_string().into_bytes(), <[u8]>::to_vec),
                    }
                });
                HandoffPlan {
                    files: files.collect(),
                    storage: storage.display().to_string(),
                    root: root.display().to_string(),
                }
            }
        };
        Box::pin(std::future::ready(Ok(plan)))
    }

    fn write(&self, plan: HandoffPlan, existing: Existing) -> Answer<'_, Written, HandoffError> {
        let mut files = Vec::new();
        for file in plan.files {
            let output = file.placed();
            let path = Path::new(&output.path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            if existing == Existing::Replace || !path.exists() {
                fs::write(path, &file.bytes).unwrap();
            } else if !Self::holds(&output) {
                return Box::pin(std::future::ready(Err(HandoffError::Occupied(output.path))));
            }
            files.push(file.handoff);
        }
        Box::pin(std::future::ready(Ok(Written {
            storage: plan.storage,
            root: plan.root,
            files,
        })))
    }

    fn discard(&self, _: &Written) {}

    fn withdraw(&self, root: String, outputs: Vec<Placed>) -> Answer<'_, ()> {
        for output in outputs.iter().filter(|o| Self::holds(o)) {
            let path = Path::new(&output.path);
            fs::remove_file(path).unwrap();
            // The category folder stays, and so does one that is not empty.
            let folders = path.ancestors().skip(1);
            for dir in folders.take_while(|d| d.parent() != Some(Path::new(&root))) {
                if fs::remove_dir(dir).is_err() {
                    break;
                }
            }
        }
        Box::pin(std::future::ready(Ok(())))
    }
}

/// Reads committed files through the debrid client, as the application will through its own
/// paths. Refuses what a consumer could not reach.
struct Reads {
    db: Db,
    files: Arc<Files>,
    accounts: Arc<Accounts>,
    packs: Arc<Mutex<Vec<Pack>>>,
    /// The path and whether it was offered, of every file read.
    seen: Mutex<Vec<(String, bool)>>,
}

impl CommittedReader for Reads {
    fn read_back<'a>(&'a self, file: Committed<'a>) -> Answer<'a, (), ReadBackError> {
        Box::pin(async move {
            let lost = |why: &str| ReadBackError::Path(why.to_owned());
            let item = self.db.item_by_path(file.path).await.unwrap();
            let item = item.ok_or_else(|| lost("no such path"))?;
            assert_eq!((item.id, item.size), (file.item, Some(file.size)));
            let strms = self.files.root().is_some();
            assert_eq!(
                file.strm.is_some(),
                strms,
                "it shows nothing about the rest"
            );
            if let Some(strm) = file.strm {
                assert!(Path::new(strm.path).starts_with(strm.root), "{strm:?}");
                assert!(Path::new(strm.path).exists(), "{strm:?}");
            }
            let hosted = self.db.torrent_file(file.item).await.unwrap().unwrap();
            // One service lists the top folder and the other does not.
            let parts: Vec<&str> = hosted.path.split('/').collect();
            let below = parts.iter().skip(usize::from(parts.len() > 1));
            let path = below.map(|&part| part.to_owned()).collect();
            let account = self.accounts.get(hosted.account).unwrap();
            let bound = FileRef {
                hash: hosted.info_hash,
                remote: hosted.remote_id.into(),
                file: hosted.remote_file_id.into(),
                path,
                size: hosted.size,
            };
            let mut reader = account.open(bound, ReadMode::Probe, None)?;
            reader.set_end(file.range.end);
            let mut bytes = vec![0; usize::try_from(file.range.end - file.range.start).unwrap()];
            let start = std::io::SeekFrom::Start(file.range.start);
            let read = match reader.seek(start).await {
                Ok(_) => reader.read_exact(&mut bytes).await.map(drop),
                Err(error) => Err(error),
            };
            drop(reader);
            read.map_err(|e| infinidysk_debrid::Error::of(&e).unwrap().clone())?;
            let hash = hosted.info_hash.to_string();
            let known = self.packs.lock().unwrap().clone();
            let pack = known.iter().find(|p| p.hash() == hash).unwrap();
            // Without the torrent's own list the file is found by its path.
            let index = hosted.index.unwrap_or_else(|| {
                let ends = |f: &&fake::PackFile| hosted.path.ends_with(&f.joined());
                pack.visible().find(ends).unwrap().index
            });
            assert!(pack.matches(index, file.range.start, &bytes), "other bytes");
            self.seen
                .lock()
                .unwrap()
                .push((file.path.to_owned(), file.offered));
            Ok(())
        })
    }
}

/// An installation: a database, a service with one account, and a folder for handoffs. The
/// worker comes and goes.
struct Rig {
    database: Database,
    fake: FakeDebrid,
    packs: Arc<Mutex<Vec<Pack>>>,
    dir: TempDir,
    /// Whether jobs are handed off as files, and below which folder.
    files: Arc<Files>,
    /// What the application was told for its notifications.
    reports: Arc<Mutex<Vec<Report>>>,
}

type Report = (JobId, String, Result<usize, &'static str>);

impl Rig {
    async fn new(database: Database, mut options: Options) -> Self {
        options.timings.resolve = Duration::from_millis(30);
        options.timings.finish = Duration::from_millis(30);
        options.timings.appear = Duration::from_millis(10);
        let rig = Self {
            fake: FakeDebrid::start(options).await.unwrap(),
            database,
            packs: Arc::default(),
            dir: tempfile::tempdir().unwrap(),
            files: Arc::new(Files(Mutex::new(None))),
            reports: Arc::default(),
        };
        let service = rig.service().as_str();
        let digest = "0123456789abcdef".repeat(4);
        let bound = rig
            .db()
            .verify_debrid_account(ACCOUNT, service, &digest, &digest, now_ms());
        bound.await.unwrap();
        rig
    }

    /// One installation for each service and database.
    async fn all() -> Vec<Self> {
        let mut all = Vec::new();
        for options in [Options::torbox, Options::real_debrid] {
            for database in databases().await {
                all.push(Self::new(database, options()).await);
            }
        }
        all
    }

    /// The same for one service.
    async fn each(options: fn() -> Options) -> Vec<Self> {
        let mut all = Vec::new();
        for database in databases().await {
            all.push(Self::new(database, options()).await);
        }
        all
    }

    fn db(&self) -> &Db {
        &self.database.db
    }

    fn service(&self) -> Service {
        match self.fake.service() {
            fake::Service::TorBox => Service::TorBox,
            fake::Service::RealDebrid => Service::RealDebrid,
        }
    }

    fn is_torbox(&self) -> bool {
        self.service() == Service::TorBox
    }

    /// Hands later jobs off as files below `<dir>/<name>`, or as links.
    fn hand_off_to(&self, name: Option<&str>) {
        let root = name.map(|name| self.dir.path().join(name));
        if let Some(root) = &root {
            fs::create_dir_all(root).unwrap();
        }
        *self.files.0.lock().unwrap() = root;
    }

    fn hold(&self, pack: &Pack, supply: Supply) {
        self.packs.lock().unwrap().push(pack.clone());
        self.fake.hold(pack, supply);
    }

    /// Starts the application anew.
    fn boot(&self) -> Arc<Torrents> {
        self.boot_with(Client::new([]))
    }

    fn boot_with(&self, client: Client) -> Arc<Torrents> {
        let url = |path: &str| format!("{}/{path}", self.fake.url()).parse().unwrap();
        let endpoints = Endpoints::simulated(url(""), url("rest/1.0/"));
        let accounts = Arc::new(Accounts::new(ReadLimits::BALANCED, endpoints).unwrap());
        accounts.apply(vec![AccountConfig {
            id: ACCOUNT,
            service: self.service(),
            token: self.fake.token(),
            enabled: true,
        }]);
        assert!(accounts.get(ACCOUNT).unwrap().resume());
        let reports = Arc::clone(&self.reports);
        let queue = Queue::new(self.db().clone(), Arc::new(client));
        let queue = Arc::new(queue.with_import_observer(move |report| {
            let ended = (report.id, report.name.to_owned(), report.result);
            reports.lock().unwrap().push(ended);
        }));
        queue.set_handoff(Arc::clone(&self.files) as _);
        let reader = Arc::new(Reads {
            db: self.db().clone(),
            files: Arc::clone(&self.files),
            accounts: Arc::clone(&accounts),
            packs: Arc::clone(&self.packs),
            seen: Mutex::default(),
        });
        let mut torrents = Torrents::new(queue, accounts, reader);
        torrents.timing = QUICK;
        Arc::new(torrents)
    }

    /// Every file below the handoff folders, without the folder they are in.
    fn on_disk(&self) -> Vec<String> {
        let mut found = Vec::new();
        let mut dirs = vec![self.dir.path().to_path_buf()];
        while let Some(dir) = dirs.pop() {
            for entry in fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    dirs.push(path);
                } else {
                    let below = path.strip_prefix(self.dir.path()).unwrap();
                    found.push(below.display().to_string());
                }
            }
        }
        found.sort();
        found
    }

    /// Everything below `/content`, directories with a `/` at the end.
    async fn tree(&self) -> Vec<String> {
        let mut found = Vec::new();
        let mut dirs = vec![ItemId::CONTENT];
        while let Some(dir) = dirs.pop() {
            for item in self.children(dir).await {
                let mut path = item.path["/content/".len()..].to_owned();
                if item.kind == ItemKind::Directory {
                    path.push('/');
                    dirs.push(item.id);
                }
                found.push(path);
            }
        }
        found.sort();
        found
    }

    async fn children(&self, dir: ItemId) -> Vec<Item> {
        self.db().children(dir).await.unwrap()
    }

    async fn job(&self, id: JobId) -> TorrentJob {
        self.db().torrent_job(id).await.unwrap().unwrap()
    }
}

/// Two episodes in a folder of their own, subtitles, and what no import publishes.
fn season(name: &str) -> Pack {
    Pack::builder(name)
        .file("Season 1/Part One.mkv", 900_000)
        .file("Season 1/Part Two.mkv", 900_001)
        .file("Season 1/Subs/Part One.srt", 5_000)
        .file("Info.nfo", 10)
        .build()
}

/// A torrent file as Sonarr adds it.
fn grab(pack: &Pack) -> NewTorrent<'_> {
    NewTorrent {
        input: Input::File(pack.torrent()),
        origin: TorrentOrigin::Client,
        client: Some(SONARR),
        arr_instance: None,
        account: Some(ACCOUNT),
        downloads: Some(true),
        category: "tv",
        selection: None,
    }
}

impl Torrents {
    /// Stores a job without asking the service for it, as if the application stopped right
    /// after.
    async fn store(self: &Arc<Self>, new: NewTorrent<'_>) -> TorrentJob {
        self.paused.store(true, Ordering::Relaxed);
        let submitted = self.submit(new).await.unwrap();
        self.paused.store(false, Ordering::Relaxed);
        submitted.job
    }

    /// As if the process started long ago: no earlier one can have used the turn.
    fn running_for_long(&self) {
        self.turns.lock().unwrap().insert(ACCOUNT, 0);
    }

    /// Works on a job until it ended, without waiting for the times it is due.
    async fn finish_job(self: &Arc<Self>, id: JobId) -> TorrentJob {
        let started = Instant::now();
        loop {
            let job = self.db.torrent_job(id).await.unwrap().unwrap();
            if !job.state.is_active() || job.paused {
                return job;
            }
            assert!(
                started.elapsed() < Duration::from_secs(20),
                "stuck: {job:?}"
            );
            // The submission may still be at it.
            if let Some(working) = self.busy.take([id]) {
                working.run(self.drive(job, None, None)).await;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// Works on a job until it is in `state`.
    async fn bring_to(self: &Arc<Self>, id: JobId, state: TorrentState) -> TorrentJob {
        let reached = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                self.at_rest().await;
                let job = self.db.torrent_job(id).await.unwrap().unwrap();
                if job.state == state {
                    return job;
                }
                self.drive(job, None, None).await;
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        });
        let Ok(job) = reached.await else {
            panic!(
                "not {state:?}: {:?}",
                self.db.torrent_job(id).await.unwrap()
            );
        };
        job
    }

    /// Waits until no task works on a job any more.
    async fn at_rest(&self) {
        while !self.busy.jobs().is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// Works on a job in a task that stops at `point`, and ends that task there.
    async fn crash_at(self: Arc<Self>, id: JobId, point: Point) {
        self.crash.arm(point);
        let worker = tokio::spawn({
            let torrents = Arc::clone(&self);
            async move { torrents.finish_job(id).await }
        });
        self.crash.reached().await;
        worker.abort();
        assert!(worker.await.unwrap_err().is_cancelled());
    }

    /// Settles what ended jobs left open, as the worker does in its rounds.
    async fn settle_all(&self) {
        let started = Instant::now();
        loop {
            // A change that was just sent has a minute to be answered.
            let open = self.db.unsettled_torrents(i64::MAX).await.unwrap();
            if open.is_empty() {
                return;
            }
            assert!(started.elapsed() < Duration::from_secs(10), "{open:?}");
            self.settle_ended(open).await;
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
}
