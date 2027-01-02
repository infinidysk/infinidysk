//! The looks at hosted files, against the simulated services and a clock the tests move, on
//! SQLite and, when `INFINIDYSK_TEST_POSTGRES_URL` is set, on PostgreSQL.

use std::io::Write;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};

use axum::Router;
use axum::routing::post;
use infinidysk_core::torrent::Metainfo;
use infinidysk_core::{ByteRange, ItemKind, JobId};
use infinidysk_db::torrents::{
    FailedRead, FaultKind, NewTorrentJob, PublishedFile, Reserved, TorrentOrigin, TorrentOutput,
    TorrentStep, TorrentSubmission, TorrentWork,
};
use infinidysk_db::{Item, now_ms};
use infinidysk_debrid::{Lookup, match_files};
use infinidysk_testkit::debrid::{
    ApiFault, Call, FakeDebrid, HostFault, ListChange, Options, Pack, Service as Fake, Stage,
    Supply, Target, When,
};
use sqlx::AssertSqlSafe;
use tokio_util::sync::CancellationToken;

use super::super::access::{AccessResult, MAX_READ, MAX_READS};
use super::super::verdict::{HostedAction, HostedFileState};
use super::super::{Look, SIMULATOR, endpoints};
use super::*;
use crate::config::{
    self, DebridService, NotificationDestination, NotificationEvent as Event, Secret, Settings,
};
use crate::notifications::adapters::Destination;

const MAIN: Uuid = Uuid::from_u128(1);
const CLIENT: Uuid = Uuid::from_u128(8);
const SECOND: i64 = 1000;

/// One account at one service, its database and everything that looks after its files.
struct Rig {
    fake: FakeDebrid,
    db: Db,
    settings: Settings,
    store: Store,
    /// How far the tests moved the clock.
    skew: Arc<AtomicI64>,
    busy: Arc<AtomicBool>,
    routine: watch::Sender<HealthSettings>,
    notifications: Arc<Notifications>,
    checks: Checks,
    /// What was logged on this thread since the last rig closed.
    log: Log,
    _logging: Rc<tracing::subscriber::DefaultGuard>,
}

enum Store {
    /// The folder goes with it.
    Sqlite {
        _dir: tempfile::TempDir,
    },
    Postgres {
        admin: sqlx::PgPool,
        name: String,
    },
}

#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);

impl Write for Log {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Log {
    fn count(&self, text: &str) -> usize {
        String::from_utf8_lossy(&self.0.lock().unwrap())
            .matches(text)
            .count()
    }

    /// The warnings of our own code. The database driver has some about a slow computer.
    fn warnings(&self) -> Vec<String> {
        let log = self.0.lock().unwrap().clone();
        let ours = |line: &&str| line.contains(" WARN infinidysk");
        let log = String::from_utf8_lossy(&log);
        log.lines().filter(ours).map(str::to_owned).collect()
    }
}

async fn stores() -> Vec<(Db, Store)> {
    let dir = tempfile::TempDir::new().unwrap();
    let url = format!("sqlite:{}", dir.path().join("db.sqlite").display());
    let mut all = vec![(
        Db::connect(&url).await.unwrap(),
        Store::Sqlite { _dir: dir },
    )];
    if let Ok(server) = std::env::var("INFINIDYSK_TEST_POSTGRES_URL") {
        let name = format!("infinidysk_test_{}", Uuid::now_v7().simple());
        let admin = sqlx::PgPool::connect(&server).await.unwrap();
        sqlx::query(AssertSqlSafe(format!("CREATE DATABASE {name}")))
            .execute(&admin)
            .await
            .unwrap();
        let (base, _) = server.rsplit_once('/').unwrap();
        let db = Db::connect(&format!("{base}/{name}")).await.unwrap();
        all.push((db, Store::Postgres { admin, name }));
    } else {
        eprintln!("skipped on PostgreSQL: INFINIDYSK_TEST_POSTGRES_URL is not set");
    }
    all
}

/// The accounts as the process sets them up, with the user confirmed.
async fn accounts(db: &Db, settings: &Settings, fake: &FakeDebrid) -> Arc<Debrid> {
    let vars = [(
        SIMULATOR.to_owned(),
        format!("torbox={0},real_debrid={0}", fake.url()),
    )];
    let debrid = Debrid::start(db.clone(), settings, None, endpoints(&vars).unwrap());
    let debrid = Arc::new(debrid.await.unwrap());
    let look = debrid.look(MAIN, true).await;
    assert!(
        matches!(look, Look::Serves | Look::Suspended(_)),
        "{look:?}"
    );
    debrid
}

impl Rig {
    /// The same rig on every database.
    async fn all(service: Fake) -> Vec<Self> {
        let mut rigs = Vec::new();
        let log = Log::default();
        let writer = log.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_max_level(tracing::Level::INFO)
            .with_writer(move || writer.clone())
            .finish();
        let logging = Rc::new(tracing::subscriber::set_default(subscriber));
        for (db, store) in stores().await {
            let mut options = Options::new(service);
            options.timings.appear = Duration::ZERO;
            let fake = FakeDebrid::start(options).await.unwrap();
            let settings = Settings {
                debrid: config::Debrid {
                    accounts: vec![config::DebridAccount {
                        id: MAIN,
                        name: "main".to_owned(),
                        service: match service {
                            Fake::TorBox => DebridService::TorBox,
                            Fake::RealDebrid => DebridService::RealDebrid,
                        },
                        token: Secret(fake.token()),
                        enabled: true,
                    }],
                },
                ..Settings::default()
            };
            let (skew, busy) = (Arc::default(), Arc::default());
            let routine = watch::Sender::new(HealthSettings::default());
            let notifications = Arc::new(Notifications::new(CancellationToken::new()));
            let debrid = accounts(&db, &settings, &fake).await;
            let checks = checks(&debrid, &db, &routine, &busy, &skew, &notifications);
            rigs.push(Self {
                fake,
                db,
                settings,
                store,
                skew,
                busy,
                routine,
                notifications,
                checks,
                log: log.clone(),
                _logging: Rc::clone(&logging),
            });
        }
        rigs
    }

    async fn close(self) {
        self.log.0.lock().unwrap().clear();
        self.db.close().await;
        if let Store::Postgres { admin, name } = self.store {
            sqlx::query(AssertSqlSafe(format!("DROP DATABASE {name} WITH (FORCE)")))
                .execute(&admin)
                .await
                .unwrap();
        }
    }

    /// As a restart of the process: only the database is left.
    async fn restart(&mut self) {
        let debrid = accounts(&self.db, &self.settings, &self.fake).await;
        self.checks = checks(
            &debrid,
            &self.db,
            &self.routine,
            &self.busy,
            &self.skew,
            &self.notifications,
        );
    }

    fn now(&self) -> i64 {
        now_ms() + self.skew.load(Ordering::Relaxed)
    }

    fn advance(&self, ms: i64) {
        self.skew.fetch_add(ms, Ordering::Relaxed);
        self.fake.advance(Duration::from_millis(ms.unsigned_abs()));
    }

    /// Lets the looks do everything that is due, at their own pace.
    async fn settle(&self) {
        for _ in 0..2000 {
            let wait = self.checks.step().await;
            if wait >= TICK {
                return;
            }
            self.advance(millis(wait));
        }
        panic!("there is always something due");
    }

    /// Lets `ms` pass with everything that falls due in it, looking every `every`.
    async fn pass(&self, ms: i64, every: i64) {
        let end = self.now() + ms;
        while self.now() < end {
            self.settle().await;
            self.advance(every);
        }
        self.settle().await;
    }

    /// Publishes `pack`, which the account has, as a finished job of a client does.
    async fn publish(&self, pack: &Pack) -> Vec<ItemId> {
        self.fake.hold(pack, Supply::Cached);
        let id = self.fake.users_item(pack, Stage::Ready);
        let account = self.checks.debrid.accounts().get(MAIN).unwrap();
        let Lookup::Found(remote) = account.remote(&id.into()).await.unwrap() else {
            panic!("the item is gone")
        };
        let tv = if let Some(tv) = self.db.item_by_path("/content/tv").await.unwrap() {
            tv
        } else {
            let content = self.db.item(ItemId::CONTENT).await.unwrap().unwrap();
            let tv = Item::child(&content, "tv", ItemKind::Directory).unwrap();
            self.db
                .insert(std::slice::from_ref(&tv), &[])
                .await
                .unwrap();
            tv
        };
        let folder = Item::child(&tv, pack.name(), ItemKind::Directory).unwrap();
        let (mut items, mut files) = (vec![folder.clone()], Vec::new());
        let layout = Metainfo::parse(pack.torrent()).unwrap().files;
        for (file, id) in layout.iter().zip(match_files(&remote, &layout).unwrap()) {
            let mut item =
                Item::child(&folder, file.path.last().unwrap(), ItemKind::TorrentFile).unwrap();
            item.size = Some(file.size);
            files.push(PublishedFile {
                item: item.id,
                index: Some(file.index),
                path: file.path.join("/"),
                info_hash: remote.hash,
                remote_id: remote.id.to_string(),
                remote_file_id: id.to_string(),
                proof: Some(format!("{}/{id}", remote.id)),
            });
            items.push(item);
        }
        let now = self.now();
        let new = NewTorrentJob {
            id: JobId::new(),
            created_at: now,
            origin: TorrentOrigin::Client,
            client: Some(CLIENT),
            arr_instance: None,
            info_hash: pack.hash().parse().unwrap(),
            account: MAIN,
            downloads: false,
            category: "tv",
            name: pack.name(),
            selection: None,
            total_bytes: pack.size(),
            source: b"",
        };
        let TorrentSubmission::Created(job) = self.db.submit_torrent(&new).await.unwrap() else {
            panic!("not created")
        };
        let step = TorrentStep {
            manifest: Some(b"layout"),
            ..TorrentStep::to(TorrentWork::Verifying)
        };
        let stamp = self.db.advance_torrent(&job.stamp(), &step, now).await;
        let stamp = stamp.unwrap().unwrap();
        let reserved = self
            .db
            .reserve_torrent_folder(&stamp, &items[0], b"", now)
            .await;
        let Reserved::Done(stamp) = reserved.unwrap() else {
            panic!("not reserved")
        };
        let output = TorrentOutput {
            items: &items,
            files: &files,
            handoffs: &[],
            storage: "/mnt/tv/pack",
        };
        assert!(self.db.publish_torrent(&stamp, &output, now).await.unwrap());
        assert!(self.db.finish_torrent(&stamp, now).await.unwrap());
        files.iter().map(|f| f.item).collect()
    }

    async fn file(&self, id: ItemId) -> TorrentFile {
        self.db.torrent_file(id).await.unwrap().unwrap()
    }

    /// The remote item of a file.
    async fn remote(&self, id: ItemId) -> String {
        self.file(id).await.remote_id
    }

    async fn states(&self, ids: &[ItemId]) -> Vec<HostedFileState> {
        let mut states = Vec::new();
        for id in ids {
            states.push(self.checks.hosted_file(*id).await.unwrap().state);
        }
        states
    }

    /// No check may look like use to the service: no link, no byte, no add, no change.
    fn assert_harmless(&self) {
        assert_eq!(self.fake.calls(Call::Link), 0);
        self.assert_changed_nothing();
        assert_eq!(self.fake.host().requests().len(), 0);
    }

    fn assert_changed_nothing(&self) {
        assert_eq!(self.fake.downloads_started(), Vec::<String>::new());
        assert_eq!(self.fake.created(), Vec::<String>::new());
        assert_eq!(self.fake.deleted(), Vec::<String>::new());
        assert_eq!(self.fake.touched(), []);
    }

    /// Sends every notification to the returned list.
    async fn webhook(&self) -> Arc<Mutex<Vec<serde_json::Value>>> {
        let seen: Arc<Mutex<Vec<serde_json::Value>>> = Arc::default();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/hook", listener.local_addr().unwrap());
        let app = Router::new().route(
            "/hook",
            post({
                let seen = Arc::clone(&seen);
                move |body: axum::Json<serde_json::Value>| async move {
                    seen.lock().unwrap().push(body.0);
                }
            }),
        );
        tokio::spawn(async move { axum::serve(listener, app).await });
        self.notifications.configure(&[NotificationDestination {
            id: Uuid::now_v7(),
            name: "hook".to_owned(),
            enabled: true,
            allow_private: true,
            events: vec![
                Event::ActionNeeded,
                Event::HealthRecovered,
                Event::ProviderUnavailable,
                Event::ProviderRecovered,
            ],
            service: Destination::Webhook {
                url,
                secret: String::new(),
            },
        }]);
        seen
    }
}

fn checks(
    debrid: &Arc<Debrid>,
    db: &Db,
    routine: &watch::Sender<HealthSettings>,
    busy: &Arc<AtomicBool>,
    skew: &Arc<AtomicI64>,
    notifications: &Arc<Notifications>,
) -> Checks {
    let (busy, skew) = (Arc::clone(busy), Arc::clone(skew));
    Checks::new(
        Arc::clone(debrid),
        db.clone(),
        routine.subscribe(),
        move || busy.load(Ordering::Relaxed),
        Arc::clone(notifications),
    )
    .with_clock(
        move || now_ms() + skew.load(Ordering::Relaxed),
        Duration::from_secs(3),
    )
}

/// Waits until `want` notifications came and returns their events and messages.
async fn told(seen: &Mutex<Vec<serde_json::Value>>, want: usize) -> Vec<(String, String)> {
    for _ in 0..250 {
        if seen.lock().unwrap().len() >= want {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let seen = seen.lock().unwrap().clone();
    let text = |v: &serde_json::Value| v.as_str().unwrap().to_owned();
    let told = seen
        .iter()
        .map(|n| (text(&n["event"]), text(&n["message"])));
    told.collect()
}

/// A torrent of so many videos.
fn season(files: u32) -> Pack {
    let pack = Pack::builder("placeholder-pack");
    let file = |pack: infinidysk_testkit::debrid::PackBuilder, n: u32| {
        pack.file(&format!("{n}.mkv"), 1_000_000 + u64::from(n))
    };
    (0..files).fold(pack, file).build()
}

use HostedFileState as S;

#[tokio::test]
async fn an_item_that_vanishes_is_missing_after_two_answers_and_told_once() {
    for service in [Fake::TorBox, Fake::RealDebrid] {
        for rig in Rig::all(service).await {
            let hook = rig.webhook().await;
            let ids = rig.publish(&season(3)).await;
            rig.settle().await;
            assert_eq!(rig.states(&ids).await, [S::Available; 3]);
            assert!(rig.file(ids[0]).await.access.listed_at.is_some());
            // Real-Debrid lists no files, so its list checks none.
            let listed = if service == Fake::TorBox { 3 } else { 0 };
            assert_eq!(rig.checks.stats().healthy, listed);

            rig.fake.remove_item(&rig.remote(ids[0]).await);
            rig.settle().await;
            assert_eq!(
                rig.states(&ids).await,
                [S::Available; 3],
                "nobody looked since"
            );
            rig.advance(LIST_EVERY);
            let before = rig.fake.calls(Call::Item);
            rig.settle().await;
            assert_eq!(rig.states(&ids).await, [S::Suspected; 3]);
            assert_eq!(
                rig.fake.calls(Call::Item) - before,
                1,
                "one answer covers the whole item"
            );
            assert_eq!(rig.log.count("no longer serves files"), 0);
            rig.advance(10 * MINUTE);
            rig.settle().await;
            assert_eq!(rig.states(&ids).await, [S::Suspected; 3], "too soon");
            rig.advance(6 * MINUTE);
            rig.settle().await;
            assert_eq!(rig.states(&ids).await, [S::Missing; 3]);
            let counted = rig.checks.stats();
            assert_eq!((counted.healthy, counted.unhealthy), (listed, 6));
            let health = rig.checks.hosted_file(ids[0]).await.unwrap();
            assert_eq!(health.action, HostedAction::Review, "no Arr has it");
            assert!(health.summary.contains("no longer has"), "{health:?}");

            // It costs nothing more, and nobody is told again.
            let calls = rig.fake.calls(Call::Item);
            rig.pass(3 * DAY, 6 * HOUR).await;
            assert_eq!(rig.states(&ids).await, [S::Missing; 3]);
            assert_eq!(rig.fake.calls(Call::Item), calls);
            assert_eq!(rig.log.count("no longer serves files"), 1);
            let told = told(&hook, 1).await;
            assert_eq!(told.len(), 1, "{told:?}");
            assert_eq!(told[0].0, "health.action_needed");
            assert!(told[0].1.contains("and 2 more files"), "{told:?}");
            rig.assert_harmless();
            rig.close().await;
        }
    }
}

#[tokio::test]
async fn a_missing_file_that_comes_back_needs_a_read() {
    for rig in Rig::all(Fake::TorBox).await {
        let hook = rig.webhook().await;
        let ids = rig.publish(&season(1)).await;
        rig.settle().await;
        // Two answers said that it is gone.
        for _ in 0..2 {
            let file = rig.file(ids[0]).await;
            let settled = rig.checks.settle(&[(file, Found::Absent)], rig.now()).await;
            settled.unwrap();
            rig.advance(16 * MINUTE);
        }
        assert_eq!(rig.states(&ids).await, [S::Missing]);
        rig.advance(LIST_EVERY);
        rig.settle().await;
        assert_eq!(
            rig.states(&ids).await,
            [S::Returned],
            "the list made it ask again, and the item's own page answered"
        );
        rig.assert_harmless();
        rig.settle().await;
        assert_eq!(told(&hook, 1).await.len(), 1, "no recovery without a read");

        let report = rig.checks.check_access(ids[0]).await.unwrap();
        assert_eq!(report.result, AccessResult::Works, "{report:?}");
        assert_eq!(rig.states(&ids).await, [S::Available]);
        rig.checks.step().await;
        let told = told(&hook, 2).await;
        assert_eq!(told[1].0, "health.recovered");
        assert!(told[1].1.contains("TorBox has it again"), "{told:?}");
        rig.close().await;
    }
}

#[tokio::test]
async fn a_list_that_shifts_while_it_is_read_loses_nothing() {
    for service in [Fake::TorBox, Fake::RealDebrid] {
        for rig in Rig::all(service).await {
            let ids = rig.publish(&season(2)).await;
            // Newest first, so ours are on the last page.
            for n in 0..150 {
                let pack = Pack::single(&format!("placeholder-other-{n}.mkv"), 1000);
                rig.fake.users_item(&pack, Stage::Ready);
            }
            let new = Pack::single("placeholder-new.mkv", 1000);
            for change in [ListChange::RemoveFirst, ListChange::AddFirst(new)] {
                rig.fake.change_list_after(1, change);
                let pages = rig.fake.calls(Call::List);
                rig.settle().await;
                assert!(rig.fake.calls(Call::List) - pages >= 2);
                assert_eq!(rig.states(&ids).await, [S::Available; 2]);
                let row = rig.db.debrid_account(MAIN).await.unwrap().unwrap();
                assert!(row.listing_started_at.is_none() && row.listed_at.is_some());
                rig.advance(LIST_EVERY);
            }
            // Left out altogether, and still not missed.
            rig.fake.hide_from_list(&rig.remote(ids[0]).await, true);
            rig.settle().await;
            assert_eq!(rig.states(&ids).await, [S::Available; 2]);
            assert_eq!(rig.log.warnings(), Vec::<String>::new());
            rig.assert_harmless();
            rig.close().await;
        }
    }
}

#[tokio::test]
async fn an_outage_changes_no_evidence_and_is_told_once() {
    for rig in Rig::all(Fake::TorBox).await {
        let ids = rig.publish(&season(2)).await;
        rig.settle().await;
        rig.fake.remove_item(&rig.remote(ids[0]).await);
        rig.advance(LIST_EVERY);
        rig.settle().await;
        assert_eq!(rig.states(&ids).await, [S::Suspected; 2]);
        let first = rig.file(ids[0]).await.access;

        // The service goes down before the second answer.
        for call in [Call::Item, Call::List] {
            rig.fake.fault(call, When::Always, ApiFault::Status(502));
        }
        let before = rig.fake.log().len();
        rig.pass(12 * HOUR, 10 * MINUTE).await;
        let tried = rig.fake.log().len() - before;
        assert!((2..=12).contains(&tried), "{tried} requests in half a day");
        assert_eq!(rig.states(&ids).await, [S::Suspected; 2]);
        let known = rig.file(ids[0]).await.access;
        assert_eq!(
            (known.presence, known.missed_at),
            (Presence::Suspected, first.missed_at)
        );
        assert!(known.check_reason.is_some());
        let overview = rig.checks.overview().await.unwrap();
        let shown = serde_json::to_value(&overview).unwrap();
        assert!(shown["accounts"][0]["failed"].is_string(), "{shown}");
        assert_eq!(rig.log.count("could not check the files"), 1);

        rig.fake.clear_faults();
        rig.pass(DAY, HOUR).await;
        assert_eq!(rig.states(&ids).await, [S::Missing; 2]);
        assert_eq!(rig.log.count("can be checked again"), 1);
        rig.assert_harmless();
        rig.close().await;
    }
}

#[tokio::test]
async fn a_revoked_account_is_one_problem_and_not_one_per_file() {
    for rig in Rig::all(Fake::RealDebrid).await {
        let hook = rig.webhook().await;
        let ids = rig.publish(&season(3)).await;
        rig.settle().await;
        let before = rig.file(ids[0]).await;
        rig.fake.revoke_token();
        rig.advance(LIST_EVERY);
        rig.settle().await;
        assert_eq!(rig.states(&ids).await, [S::AccountDown; 3]);
        assert_eq!(rig.file(ids[0]).await, before, "no file is charged");
        let calls = rig.fake.log().len();
        rig.pass(DAY, 6 * HOUR).await;
        assert_eq!(rig.fake.log().len(), calls, "nobody asks for its files");
        let health = rig.checks.hosted_file(ids[0]).await.unwrap();
        assert_eq!(health.action, HostedAction::Reconnect);
        let shown = serde_json::to_value(rig.checks.overview().await.unwrap()).unwrap();
        let account = &shown["accounts"][0];
        assert_eq!(account["serves"], false);
        assert_eq!(account["files"]["total"], 3);
        assert_eq!(account["action"], "reconnect");
        let told = told(&hook, 1).await;
        assert_eq!(told.len(), 1, "{told:?}");
        assert_eq!(told[0].0, "provider.unavailable");
        assert!(told[0].1.starts_with("main cannot be used"), "{told:?}");
        let report = rig.checks.check_access(ids[0]).await.unwrap();
        assert_eq!(report.result, AccessResult::AccountDown);
        assert_eq!(rig.fake.log().len(), calls);
        rig.assert_harmless();
        rig.close().await;
    }
}

/// A refusal the first look after a start finds is news. One from before the start is not.
#[tokio::test]
async fn a_refusal_is_told_once_whatever_restarts() {
    for mut rig in Rig::all(Fake::RealDebrid).await {
        let hook = rig.webhook().await;
        rig.fake.revoke_token();
        for _ in 0..2 {
            rig.restart().await;
            rig.checks.step().await;
            assert_eq!(told(&hook, 1).await.len(), 1);
        }
        rig.fake.log_in(&rig.fake.token(), 1);
        rig.restart().await;
        rig.checks.step().await;
        rig.advance(STEADY);
        rig.checks.step().await;
        let told = told(&hook, 2).await;
        let events: Vec<&str> = told.iter().map(|(event, _)| event.as_str()).collect();
        assert_eq!(events, ["provider.unavailable", "provider.recovered"]);
        rig.close().await;
    }
}

#[tokio::test]
async fn a_restart_goes_on_where_the_list_and_the_doubts_were() {
    for mut rig in Rig::all(Fake::TorBox).await {
        let ids = rig.publish(&season(2)).await;
        for n in 0..250 {
            let pack = Pack::single(&format!("placeholder-other-{n}.mkv"), 1000);
            rig.fake.users_item(&pack, Stage::Ready);
        }
        rig.checks.step().await;
        let row = rig.db.debrid_account(MAIN).await.unwrap().unwrap();
        assert!(row.listing_cursor.is_some());
        assert_eq!(rig.fake.calls(Call::List), 1);
        rig.restart().await;
        rig.settle().await;
        assert_eq!(rig.fake.calls(Call::List), 3, "no page was read twice");
        assert_eq!(rig.states(&ids).await, [S::Available; 2]);
        assert_eq!(
            rig.fake.calls(Call::Item),
            1,
            "only the one of the publication"
        );

        rig.fake.expire_item(&rig.remote(ids[0]).await);
        rig.advance(LIST_EVERY);
        rig.settle().await;
        assert_eq!(rig.states(&ids).await, [S::Suspected; 2]);
        rig.restart().await;
        rig.settle().await;
        assert_eq!(rig.states(&ids).await, [S::Suspected; 2]);
        rig.advance(16 * MINUTE);
        rig.settle().await;
        assert_eq!(
            rig.states(&ids).await,
            [S::Missing; 2],
            "an expired item is still listed, and its files are gone"
        );
        rig.assert_harmless();
        rig.close().await;
    }
}

/// The code of a lost file counts after a second look, one that can be an outage after a day.
#[tokio::test]
async fn a_dead_link_shows_behind_an_item_that_says_downloaded() {
    for (code, why) in [("24", "no longer has"), ("19", "for a day")] {
        for rig in Rig::all(Fake::RealDebrid).await {
            dead_links(rig, code, why).await;
        }
    }
}

async fn dead_links(rig: Rig, code: &str, why: &str) {
    let ids = rig.publish(&season(2)).await;
    rig.settle().await;
    rig.fake
        .fault(Call::Check, When::Always, ApiFault::error(code));
    // The list goes on to name it, which proves nothing.
    rig.pass(5 * DAY, 6 * HOUR).await;
    assert_eq!(rig.states(&ids).await, [S::Available; 2]);
    assert_eq!(rig.fake.calls(Call::Check), 0, "not due yet");
    rig.pass(6 * DAY, 6 * HOUR).await;
    let states = rig.states(&ids).await;
    assert!(
        states.contains(&S::Unavailable) || states.contains(&S::Missing),
        "{states:?}"
    );
    rig.pass(3 * DAY, 6 * HOUR).await;
    assert_eq!(rig.states(&ids).await, [S::Missing; 2]);
    let health = rig.checks.hosted_file(ids[0]).await.unwrap();
    assert!(health.summary.contains(why), "{}", health.summary);
    assert_eq!(rig.log.count("no longer serves files"), 1);
    rig.assert_harmless();
    rig.close().await;
}

/// The links of one torrent die together. One scan of them answers for all of its files, and
/// one message tells of them.
#[tokio::test]
async fn a_dead_pack_costs_one_scan_for_each_try() {
    for rig in Rig::all(Fake::RealDebrid).await {
        let hook = rig.webhook().await;
        let ids = rig.publish(&season(24)).await;
        rig.settle().await;
        rig.fake.expire_item(&rig.remote(ids[0]).await);
        rig.advance(LINK_EVERY);
        let from = rig.fake.log().len();
        rig.settle().await;
        assert_eq!(rig.states(&ids).await, [S::Suspected; 24]);
        assert_eq!(rig.fake.calls(Call::Check), 24, "one for each link");
        // The next try is due within the day. This one comes after it.
        rig.advance(25 * HOUR);
        rig.settle().await;
        assert_eq!(rig.states(&ids).await, [S::Missing; 24]);
        assert_eq!(rig.fake.calls(Call::Check), 48);
        let all = rig.fake.log().len() - from;
        assert!(all <= 2 * 25 + 4, "{all} requests for two tries");
        let told = told(&hook, 1).await;
        assert_eq!(told.len(), 1, "{told:?}");
        assert!(told[0].1.contains("and 23 more files"), "{told:?}");

        // All that the account has is lost, and still somebody asks when one plays again.
        rig.advance(HOUR);
        let looked = rig.fake.calls(Call::Item);
        rig.fake.remove_item(&rig.remote(ids[0]).await);
        rig.db
            .request_torrent_check(ids[3], rig.now())
            .await
            .unwrap();
        rig.settle().await;
        assert_eq!(rig.fake.calls(Call::Item), looked + 1);
        rig.assert_harmless();
        rig.close().await;
    }
}

/// A day of answers that say "not now" is a loss, a shorter one is not.
#[tokio::test]
async fn a_link_that_recovers_within_a_day_was_never_lost() {
    for rig in Rig::all(Fake::RealDebrid).await {
        let ids = rig.publish(&season(1)).await;
        rig.settle().await;
        rig.fake
            .fault(Call::Check, When::Always, ApiFault::error("19"));
        rig.advance(LINK_EVERY);
        rig.settle().await;
        assert_eq!(rig.states(&ids).await, [S::Unavailable]);
        rig.pass(23 * HOUR, HOUR).await;
        assert_eq!(rig.states(&ids).await, [S::Unavailable]);
        let asked = rig.fake.calls(Call::Check);
        assert!((4..=9).contains(&asked), "{asked} lookups in a day");
        rig.fake.clear_faults();
        rig.pass(7 * HOUR, HOUR).await;
        assert_eq!(rig.states(&ids).await, [S::Available]);
        assert_eq!(rig.log.count("no longer serves files"), 0);
        rig.close().await;
    }
}

/// The pace fits every file into a week, and stays far below what the services allow.
#[test]
fn a_cycle_fits_into_its_week_at_any_size() {
    let pace = |files| Pace {
        files,
        ..Pace::default()
    };
    for (files, gap, busy) in [
        (1, 10_000, MINUTE),
        (5_000, 10_000, MINUTE),
        (20_000, 10_000, 24_192),
        (50_000, 4_032, 9_676),
        (100_000, 2_016, 4_838),
        (1_000_000, 2_000, 4_000),
    ] {
        let pace = pace(files);
        assert_eq!(
            (pace.request_gap(), pace.busy_gap()),
            (gap, busy),
            "{files}"
        );
        if files <= 100_000 {
            assert!(pace.link_gap() * files < LINK_EVERY, "{files}");
            assert!(2 * pace.request_gap() <= pace.link_gap(), "{files}");
            // Also while something plays all week.
            let busy = pace.busy_gap().max(2 * pace.request_gap());
            assert!(files > 5_000 || busy * files < LINK_EVERY, "{files}");
            assert!(
                files <= 5_000 || busy * files <= LINK_EVERY / 10 * 8,
                "{files}"
            );
        }
    }
}

/// A service that drops one torrent after the other is one message, then one an hour.
#[tokio::test]
async fn losses_are_told_together_for_an_hour() {
    for rig in Rig::all(Fake::TorBox).await {
        let hook = rig.webhook().await;
        let mut ids = Vec::new();
        for n in 0..4 {
            let pack = Pack::single(&format!("placeholder-{n}.mkv"), 1000);
            ids.extend(rig.publish(&pack).await);
        }
        rig.settle().await;
        for id in &ids {
            rig.fake.remove_item(&rig.remote(*id).await);
        }
        rig.advance(LIST_EVERY);
        rig.settle().await;
        rig.advance(16 * MINUTE);
        rig.settle().await;
        assert_eq!(rig.states(&ids).await, [S::Missing; 4]);
        assert_eq!(told(&hook, 1).await.len(), 1);
        rig.pass(3 * HOUR, 30 * MINUTE).await;
        let told = told(&hook, 2).await;
        assert_eq!(told.len(), 2, "{told:?}");
        assert!(told[1].1.contains("and 2 more files"), "{told:?}");
        assert_eq!(rig.log.count("no longer serves files"), 2);
        rig.close().await;
    }
}

/// What a person finds is told as well, also when nothing looks by itself.
#[tokio::test]
async fn losses_a_person_finds_are_told_without_routine_checks() {
    for rig in Rig::all(Fake::TorBox).await {
        rig.routine.send_modify(|s| s.enabled = false);
        let mut ids = Vec::new();
        for n in 0..2 {
            let pack = Pack::single(&format!("placeholder-{n}.mkv"), 1000);
            ids.extend(rig.publish(&pack).await);
        }
        for id in &ids {
            rig.fake.remove_item(&rig.remote(*id).await);
        }
        for _ in 0..2 {
            for id in &ids {
                rig.checks.check_access(*id).await.unwrap();
            }
            rig.advance(16 * MINUTE);
        }
        assert_eq!(rig.states(&ids).await, [S::Missing; 2]);
        assert_eq!(rig.log.count("no longer serves files"), 1);
        rig.advance(TELL_EVERY);
        rig.checks.step().await;
        assert_eq!(rig.log.count("no longer serves files"), 2);
        rig.close().await;
    }
}

/// Requests in the busiest hour of the clock, by the times the service saw.
fn busiest_hour(rig: &Rig, from: usize) -> usize {
    let log = rig.fake.log();
    let at: Vec<Duration> = log[from..].iter().map(|r| r.at).collect();
    at.iter()
        .map(|start| {
            let end = *start + Duration::from_hours(1);
            at.iter().filter(|t| **t >= *start && **t < end).count()
        })
        .max()
        .unwrap_or(0)
}

#[tokio::test]
async fn links_are_checked_once_a_week_without_a_burst_after_a_long_stop() {
    for mut rig in Rig::all(Fake::RealDebrid).await {
        let mut ids = Vec::new();
        for n in 0..14 {
            let pack = Pack::single(&format!("placeholder-{n}.mkv"), 1000);
            ids.extend(rig.publish(&pack).await);
        }
        rig.settle().await;
        // Off for a month.
        rig.advance(30 * DAY);
        rig.restart().await;
        let from = rig.fake.log().len();
        rig.pass(DAY, 3 * HOUR).await;
        let day = rig.fake.calls(Call::Check);
        assert!((2..=4).contains(&day), "{day} of 14 links in a day");
        assert!(
            busiest_hour(&rig, from) <= 6,
            "{}",
            busiest_hour(&rig, from)
        );
        rig.pass(7 * DAY, 3 * HOUR).await;
        for id in &ids {
            let checked = rig.file(*id).await.access.checked_at.unwrap();
            assert!(checked > rig.now() - 9 * DAY, "every link had its turn");
        }
        let all = rig.fake.calls(Call::Check);
        assert!(
            (14..=18).contains(&all),
            "{all} checks of 14 links in 8 days"
        );
        assert_eq!(rig.states(&ids).await, [S::Available; 14]);
        rig.assert_harmless();
        rig.close().await;
    }
}

#[tokio::test]
async fn checks_keep_their_distance_and_give_way() {
    for rig in Rig::all(Fake::TorBox).await {
        rig.publish(&season(1)).await;
        for n in 0..450 {
            let pack = Pack::single(&format!("placeholder-other-{n}.mkv"), 1000);
            rig.fake.users_item(&pack, Stage::Ready);
        }
        let gap = rig.checks.step().await;
        assert!(gap >= Duration::from_secs(9), "{gap:?}");
        assert_eq!(rig.fake.calls(Call::List), 1);
        rig.advance(5 * SECOND);
        rig.checks.step().await;
        assert_eq!(rig.fake.calls(Call::List), 1, "too soon");
        rig.advance(6 * SECOND);
        rig.checks.step().await;
        assert_eq!(rig.fake.calls(Call::List), 2);
        // Somebody plays: a minute between two requests, but not none for ever.
        rig.busy.store(true, Ordering::Relaxed);
        rig.advance(11 * SECOND);
        rig.checks.step().await;
        rig.advance(50 * SECOND);
        rig.checks.step().await;
        assert_eq!(rig.fake.calls(Call::List), 3);
        rig.advance(11 * SECOND);
        rig.checks.step().await;
        assert_eq!(rig.fake.calls(Call::List), 4);
        rig.close().await;
    }
}

#[tokio::test]
async fn without_routine_checks_files_or_accounts_no_service_is_asked() {
    for mut rig in Rig::all(Fake::TorBox).await {
        let calls = rig.fake.log().len();
        rig.pass(2 * DAY, 12 * HOUR).await;
        assert_eq!(
            rig.fake.log().len(),
            calls,
            "there is no file to look after"
        );
        let ids = rig.publish(&season(1)).await;
        rig.routine.send_modify(|s| s.enabled = false);
        let calls = rig.fake.log().len();
        rig.pass(2 * DAY, 12 * HOUR).await;
        assert_eq!(rig.fake.log().len(), calls);
        assert_eq!(rig.states(&ids).await, [S::Available]);
        // A person can still ask.
        rig.fake.remove_item(&rig.remote(ids[0]).await);
        let report = rig.checks.check_access(ids[0]).await.unwrap();
        assert_eq!(report.result, AccessResult::NotThere);
        assert_eq!(report.health.state, S::Suspected);
        assert_eq!(report.health.action, HostedAction::CheckAccess);
        rig.advance(16 * MINUTE);
        let report = rig.checks.check_access(ids[0]).await.unwrap();
        assert_eq!(report.health.state, S::Missing);

        rig.settings.debrid.accounts.clear();
        rig.checks.debrid.apply(&rig.settings, Vec::new()).await;
        let calls = rig.fake.log().len();
        assert!(rig.checks.debrid.roster().await.is_empty());
        rig.routine.send_modify(|s| s.enabled = true);
        rig.settle().await;
        assert_eq!(rig.fake.log().len(), calls);
        assert_eq!(rig.states(&ids).await, [S::AccountDown]);
        rig.close().await;
    }
}

/// The loop itself: it sleeps without an account, and a save wakes it.
#[tokio::test]
async fn the_loop_wakes_for_a_new_account_and_not_before() {
    for mut rig in Rig::all(Fake::TorBox).await {
        rig.publish(&season(1)).await;
        let with = rig.settings.clone();
        rig.settings.debrid.accounts.clear();
        rig.checks.debrid.apply(&rig.settings, Vec::new()).await;
        let debrid = Arc::clone(&rig.checks.debrid);
        let looks = Arc::new(checks(
            &debrid,
            &rig.db,
            &rig.routine,
            &rig.busy,
            &rig.skew,
            &rig.notifications,
        ));
        let calls = rig.fake.log().len();
        let task = tokio::spawn(Arc::clone(&looks).run());
        tokio::task::yield_now().await;
        // Our clock jumps; sockets and the database work in real time.
        let skip = async |by| {
            tokio::time::pause();
            tokio::time::advance(by).await;
            tokio::time::resume();
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        skip(STARTUP_DELAY).await;
        skip(Duration::from_hours(1)).await;
        assert_eq!(rig.fake.log().len(), calls, "there is nothing to do");
        assert!(looks.paces().is_empty());

        debrid.apply(&with, Vec::new()).await;
        assert_eq!(debrid.look(MAIN, true).await, Look::Serves);
        rig.routine.send_modify(|_| ());
        for _ in 0..100 {
            if rig.fake.calls(Call::List) == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(rig.fake.calls(Call::List), 1);
        task.abort();
        rig.close().await;
    }
}

/// Two files of one name and size cannot be told apart by asking. Reading one still works.
#[tokio::test]
async fn a_file_nobody_can_ask_about_is_read_all_the_same() {
    for rig in Rig::all(Fake::RealDebrid).await {
        let ids = rig.publish(&season(1)).await;
        rig.settle().await;
        rig.failed(ids[0], Some(ByteRange { start: 0, end: 10 }))
            .await;
        rig.fake
            .fault(Call::Check, When::Always, ApiFault::error("17"));
        let report = rig.checks.check_access(ids[0]).await.unwrap();
        assert_eq!(report.result, AccessResult::Works, "{report:?}");
        assert!(rig.file(ids[0]).await.fault.is_none());
        // Not one that may be lost: an old link can outlive the file.
        let file = rig.file(ids[0]).await;
        rig.advance(SECOND);
        let settled = rig.checks.settle(&[(file, Found::Absent)], rig.now()).await;
        settled.unwrap();
        rig.advance(SECOND);
        let reads = rig.fake.host().requests().len();
        let report = rig.checks.check_access(ids[0]).await.unwrap();
        assert_eq!(report.result, AccessResult::Unknown, "{report:?}");
        assert_eq!(rig.fake.host().requests().len(), reads);
        rig.close().await;
    }
}

impl Rig {
    /// A player waited for these bytes in vain.
    async fn failed(&self, id: ItemId, range: Option<ByteRange>) {
        let failed = FailedRead {
            generation: self.file(id).await.generation,
            range,
            proof: None,
            kind: FaultKind::Unavailable,
            reason: "the file host did not answer",
            at: self.now(),
        };
        assert!(self.db.record_torrent_fault(id, &failed).await.unwrap());
        self.advance(SECOND);
    }
}

#[tokio::test]
async fn check_access_reads_what_failed_and_goes_on_the_next_time() {
    for service in [Fake::TorBox, Fake::RealDebrid] {
        for mut rig in Rig::all(service).await {
            let pack = Pack::single("placeholder-film.mkv", 40_000_000);
            let ids = rig.publish(&pack).await;
            let id = ids[0];
            rig.failed(
                id,
                Some(ByteRange {
                    start: 10_000_000,
                    end: 20_000_000,
                }),
            )
            .await;
            assert_eq!(rig.states(&ids).await, [S::ReadFailed]);
            let report = rig.checks.check_access(id).await.unwrap();
            assert_eq!(report.result, AccessResult::Partial, "{report:?}");
            assert_eq!(report.reads, MAX_READS);
            assert_eq!(report.read_bytes, MAX_READS as u64 * MAX_READ);
            assert_eq!(report.left_bytes, 2_000_000);
            let usage = rig.checks.debrid.accounts().get(MAIN).unwrap().usage();
            assert!(usage.check_bytes >= report.read_bytes, "{usage:?}");
            assert_eq!(usage.import_bytes, 0, "a check is no import");
            assert!(report.message.contains("Check again"), "{}", report.message);
            assert!(rig.fake.host().requests().len() <= MAX_READS + 1);
            assert_eq!(rig.states(&ids).await, [S::ReadFailed]);

            rig.restart().await;
            let report = rig.checks.check_access(id).await.unwrap();
            assert_eq!(report.result, AccessResult::Works, "{report:?}");
            assert_eq!((report.reads, report.left_bytes), (2, 0));
            assert_eq!(rig.states(&ids).await, [S::Available]);
            let ranges = rig.fake.host().ranges(&pack, 0);
            assert!(
                ranges
                    .iter()
                    .all(|r| r.start >= 10_000_000 && r.end <= 20_000_000),
                "{ranges:?}"
            );
            rig.assert_changed_nothing();
            rig.close().await;
        }
    }
}

#[tokio::test]
async fn check_access_tells_a_bad_file_from_an_absent_one_and_from_an_outage() {
    for rig in Rig::all(Fake::TorBox).await {
        let pack = Pack::single("placeholder-film.mkv", 5_000_000);
        let ids = rig.publish(&pack).await;
        let id = ids[0];
        // Nobody knows which bytes failed, so all three places have to work.
        rig.failed(id, None).await;
        let report = rig.checks.check_access(id).await.unwrap();
        assert_eq!((report.result, report.reads), (AccessResult::Works, 3));
        assert_eq!(rig.states(&ids).await, [S::Available]);

        // Another file in its place: a wrong size on every answer.
        rig.fake
            .host()
            .fault(Target::default(), When::Always, HostFault::WrongTotal(7));
        let report = rig.checks.check_access(id).await.unwrap();
        assert_eq!(report.result, AccessResult::ReadFailed, "{report:?}");
        assert_eq!(rig.states(&ids).await, [S::ReadFailed]);
        assert!(report.message.starts_with("Reading this file failed"));
        rig.fake.host().clear_faults();

        // A host that delivers to nobody says nothing about this file.
        let before = rig.file(id).await.fault;
        rig.fake.host().fault(
            Target::default(),
            When::Always,
            HostFault::Status {
                code: 503,
                retry_after: None,
            },
        );
        let report = rig.checks.check_access(id).await.unwrap();
        assert_eq!(report.result, AccessResult::Unknown, "{report:?}");
        assert_eq!(rig.file(id).await.fault, before);
        rig.fake.host().clear_faults();

        // No answer about the file: nothing is read and nothing changes.
        rig.fake
            .fault(Call::Item, When::Always, ApiFault::Status(502));
        let requests = rig.fake.host().requests().len();
        let report = rig.checks.check_access(id).await.unwrap();
        assert_eq!(report.result, AccessResult::Unknown);
        assert_eq!(
            report.message,
            "The service did not answer. Nothing new is known about this file. Try again later."
        );
        assert_eq!(
            report.health.state,
            S::ReadFailed,
            "the older finding stands"
        );
        rig.fake.clear_faults();
        rig.fake.expire_item(&rig.remote(id).await);
        let report = rig.checks.check_access(id).await.unwrap();
        assert_eq!(report.result, AccessResult::NotThere);
        assert_eq!(report.health.state, S::Suspected);
        assert_eq!(rig.fake.host().requests().len(), requests);
        rig.close().await;
    }
}
