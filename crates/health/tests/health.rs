//! A healthy file is rescheduled; a file with a missing article is confirmed twice,
//! replaced through Sonarr, hidden until the replacement lands, and its release is refused
//! on re-import.
#![allow(clippy::unwrap_used)] // Test helpers outside `#[test]` fns; panics are the assertions.

use std::fmt::Write as _;
use std::future::Future;
use std::panic::{AssertUnwindSafe, resume_unwind};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Json;
use axum::extract::{Request, State};
use futures_util::FutureExt as _;
use infinidysk_core::{BlobId, ItemId, JobId};
use infinidysk_db::{Db, Defect, HealthResult, HealthState, Item, JobStatus, Recheck, Repair};
use infinidysk_health::{Arr, CategoryMatch, Health, Profile, Settings, Stats, Unverified};
use infinidysk_nntp::{
    Articles, Client, Downloads, Endpoint, Pool, PoolConfig, Provider, TlsMode, Workload,
};
use infinidysk_queue::import::{self, Output, Verifier};
use infinidysk_queue::{Queue, Submission};
use infinidysk_testkit::{Article, LoopbackServer, post};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::{Notify, watch};

const ARTICLE: usize = 16 << 10;

fn client(server: &LoopbackServer) -> Arc<Client> {
    client_with_timeout(server, Duration::from_secs(5))
}

fn client_with_timeout(server: &LoopbackServer, timeout: Duration) -> Arc<Client> {
    let endpoint = Endpoint::new(
        "127.0.0.1",
        server.addr().port(),
        TlsMode::Plain,
        None,
        timeout,
    )
    .unwrap();
    let config = PoolConfig {
        max_connections: 4,
        pipeline_depth: 4,
        idle_timeout: Duration::from_secs(5),
        min_connections: 0,
    };
    let pool = Pool::new(endpoint, config, Downloads::new(32)).unwrap();
    Arc::new(Client::new([Provider {
        pool,
        key: String::new(),
        name: String::new(),
        priority: 0,
        backbone: None,
    }]))
}

fn nzb(articles: &[Article], len: usize, name: &str) -> Vec<u8> {
    let mut xml = format!(
        "<?xml version=\"1.0\"?><nzb><file poster=\"p\" date=\"0\" subject=\"{name}\">\
         <groups><group>a.b</group></groups><segments>",
    );
    for (i, a) in articles.iter().enumerate() {
        let payload = ARTICLE.min(len - i * ARTICLE);
        let bytes = payload + payload / 50 + 1;
        let id = &a.message_id;
        write!(
            xml,
            "<segment bytes=\"{bytes}\" number=\"{}\">{id}</segment>",
            i + 1
        )
        .unwrap();
    }
    xml.push_str("</segments></file></nzb>");
    xml.into_bytes()
}

type Log = Arc<(Mutex<Vec<String>>, AtomicBool)>;

/// A repair patch for the first article of a file.
fn patch(articles: &[Article], len: usize) -> infinidysk_core::repair::Patch {
    infinidysk_core::repair::Patch {
        id: infinidysk_core::PatchId::new(),
        source: infinidysk_core::repair::Source {
            set: [1; 16],
            file: [2; 16],
            range: infinidysk_core::ByteRange {
                start: 0,
                end: ARTICLE as u64,
            },
            file_length: len as u64,
            message_id: Some(articles[0].message_id.clone()),
            part: Some(1),
            total: Some(u32::try_from(articles.len()).unwrap()),
        },
        sha256: [3; 32],
    }
}

#[tokio::test]
async fn a_check_discards_observations_when_repairs_change_during_provider_reads() {
    use infinidysk_core::{FileMeta, blob};
    for metadata_change in [true, false] {
        let (articles, len) = mkv("health-publication");
        let server = LoopbackServer::start(articles.clone()).await.unwrap();
        let (db, item, _) = import(&server, &articles, len).await;
        let (_arr_tx, arr) = watch::channel(Vec::new());
        let (_settings_tx, settings) = watch::channel(Settings::default());
        let health = Health::new(db.clone(), client(&server), arr, settings)
            .unwrap()
            .with_par2();
        let (_, mut status) = db.health(item.id).await.unwrap().unwrap();
        status.state = HealthState::Unchecked;
        status.last_check = None;
        status.next_check = Some(0);
        db.set_health(item.id, &status, Recheck::None)
            .await
            .unwrap();
        let (arrived, release) = server.hold_article(&articles[0].message_id);
        let checking = tokio::spawn(async move { health.step().await.unwrap() });
        tokio::time::timeout(Duration::from_secs(2), arrived)
            .await
            .unwrap()
            .unwrap();
        let paused = tokio::time::timeout(Duration::from_secs(1), db.pause_writes())
            .await
            .unwrap();
        let meta_id = item.meta_blob.unwrap();
        let raw = db.blob(meta_id).await.unwrap().unwrap();
        let mut metadata = blob::decode_meta(&raw).unwrap();
        let FileMeta::Nzb(file) = &mut metadata else {
            panic!("plain file")
        };
        if metadata_change {
            file.segments.items[0]
                .fallbacks
                .push("after-publication@loopback".into());
            db.update_blob(meta_id, &blob::encode_meta(&metadata).unwrap())
                .await
                .unwrap();
        } else {
            let source = db
                .repair_source(infinidysk_db::repair::Owner::Item(item.id))
                .await
                .unwrap()
                .unwrap();
            // Only the SQL publication boundary is exercised; this client never reads the patch.
            let patch = patch(&articles, len);
            assert!(db.publish_patches((), &source, &[patch]).await.unwrap());
        }
        drop(paused);
        assert!(
            !checking.is_finished(),
            "provider read remains held through publication"
        );
        release.send(()).unwrap();
        assert!(checking.await.unwrap());
        let (_, result) = db.health(item.id).await.unwrap().unwrap();
        assert_eq!(
            result.last_check, None,
            "an old observation must not become a current check"
        );
        assert_eq!(result.state, HealthState::Unchecked);
        // A discarded result stays due; the error path would postpone it.
        assert!(
            result
                .next_check
                .is_none_or(|due| due <= infinidysk_db::now_ms()),
            "{:?}",
            result.next_check
        );
        assert_eq!(
            blob::decode_meta(&db.blob(meta_id).await.unwrap().unwrap()).unwrap(),
            metadata
        );
    }
}

#[tokio::test]
async fn a_check_keeps_its_result_when_another_blob_changes_during_provider_reads() {
    let (articles, len) = mkv("unrelated-write");
    let server = LoopbackServer::start(articles.clone()).await.unwrap();
    let (db, item, _) = import(&server, &articles, len).await;
    let queued = Queue::new(db.clone(), client(&server));
    let job = Submission {
        file_name: "other.nzb",
        category: "tv",
        priority: 0,
        post_processing: 0,
    };
    queued
        .enqueue(&job, &nzb(&articles, len, "other.mkv"))
        .await
        .unwrap();
    let other = db
        .blob_ids()
        .await
        .unwrap()
        .into_iter()
        .find(|id| Some(*id) != item.meta_blob && Some(*id) != item.nzb_blob)
        .unwrap();
    let (_arr_tx, arr) = watch::channel(Vec::new());
    let (_settings_tx, settings) = watch::channel(Settings::default());
    let health = Health::new(db.clone(), client(&server), arr, settings).unwrap();
    let (_, mut status) = db.health(item.id).await.unwrap().unwrap();
    status.state = HealthState::Unchecked;
    status.last_check = None;
    status.next_check = Some(0);
    db.set_health(item.id, &status, Recheck::None)
        .await
        .unwrap();
    let (arrived, release) = server.hold_article(&articles[0].message_id);
    let checking = tokio::spawn(async move { health.step().await.unwrap() });
    tokio::time::timeout(Duration::from_secs(2), arrived)
        .await
        .unwrap()
        .unwrap();
    let raw = db.blob(other).await.unwrap().unwrap();
    db.update_blob(other, &raw).await.unwrap();
    release.send(()).unwrap();
    assert!(checking.await.unwrap());
    let (_, result) = db.health(item.id).await.unwrap().unwrap();
    assert_eq!(result.state, HealthState::Healthy);
    assert!(result.last_check.is_some());
}

/// Runs on SQLite. The PostgreSQL case needs `INFINIDYSK_TEST_POSTGRES_URL`.
#[tokio::test]
async fn a_check_cannot_clear_a_new_or_repeated_playback_report() {
    for par2 in [false, true] {
        let path = std::env::temp_dir().join(format!("infinidysk-health-{}.sqlite", ItemId::new()));
        let url = format!("sqlite:{}", path.display());
        let outcome = playback_race_with_reopen(&url, par2).await;
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
        if let Err(panic) = outcome {
            resume_unwind(panic);
        }
    }
}

/// Runs when `INFINIDYSK_TEST_POSTGRES_URL` points at a server whose user may create databases.
#[tokio::test]
async fn postgres_a_check_cannot_clear_a_new_or_repeated_playback_report() {
    let Ok(admin_url) = std::env::var("INFINIDYSK_TEST_POSTGRES_URL") else {
        eprintln!("skipped: INFINIDYSK_TEST_POSTGRES_URL is not set");
        return;
    };
    // The URL and a raw connect error can hold the password, so failures print neither.
    infinidysk_db::check_postgres_url(&admin_url).unwrap();
    for par2 in [false, true] {
        let name = format!("infinidysk_test_{}", ItemId::new().0.simple());
        let url = test_database_url(&admin_url, &name);
        let Ok(admin) = sqlx::PgPool::connect(&admin_url).await else {
            panic!("cannot connect to the server INFINIDYSK_TEST_POSTGRES_URL names");
        };
        sqlx::query(sqlx::AssertSqlSafe(format!("CREATE DATABASE {name}")))
            .execute(&admin)
            .await
            .expect("create the test database");
        let outcome = playback_race_with_reopen(&url, par2).await;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DROP DATABASE {name} WITH (FORCE)"
        )))
        .execute(&admin)
        .await
        .expect("drop the test database");
        admin.close().await;
        if let Err(panic) = outcome {
            resume_unwind(panic);
        }
    }
}

/// `admin_url` with its other options, naming database `name`. Panics if the driver would
/// open another database, so a case never migrates the admin one.
fn test_database_url(admin_url: &str, name: &str) -> String {
    let mut url =
        reqwest::Url::parse(admin_url).expect("INFINIDYSK_TEST_POSTGRES_URL must be a valid URL");
    assert!(
        matches!(url.scheme(), "postgres" | "postgresql"),
        "INFINIDYSK_TEST_POSTGRES_URL must use postgres:// or postgresql://"
    );
    url.set_path(&format!("/{name}"));
    let url = String::from(url);
    assert!(
        url.parse::<sqlx::postgres::PgConnectOptions>()
            .is_ok_and(|options| options.get_database() == Some(name)),
        "INFINIDYSK_TEST_POSTGRES_URL must not name a database in its query"
    );
    url
}

/// Runs [`playback_race`] on the empty database at `url` for at most a minute. Returns its
/// panic, so the caller can delete the database first.
async fn playback_race_with_reopen(url: &str, par2: bool) -> std::thread::Result<()> {
    AssertUnwindSafe(async {
        tokio::time::timeout(Duration::from_mins(1), Box::pin(playback_race(url, par2)))
            .await
            .expect("the case timed out");
    })
    .catch_unwind()
    .await
}

/// The missing indices stored in the metadata `id` of a plain file.
async fn stored_holes(db: &Db, id: BlobId) -> Vec<u32> {
    let raw = db.blob(id).await.unwrap().unwrap();
    let meta = infinidysk_core::blob::decode_meta(&raw).unwrap();
    meta.segment_lists()[0].missing.clone()
}

/// Reports land while checks read the file, then the database reopens. Only a good BODY
/// clears the reported hole.
async fn playback_race(url: &str, par2: bool) {
    let (mut articles, len) = mkv("playback-race");
    // Playback reports the fourth article. A routine sample skips it, so only the stored
    // hole makes a check read it.
    let hole = articles[3].message_id.clone();
    let (_arr, arr) = watch::channel(Vec::new());
    let (_settings, settings) = watch::channel(Settings::default());
    let percent = settings.borrow().sample_percent;
    assert!(!infinidysk_core::media::sample(articles.len(), percent).contains(&3));
    let checker = |db: &Db, server: &LoopbackServer| {
        let health = Health::new(db.clone(), client(server), arr.clone(), settings.clone())
            .unwrap()
            .with_analyzer(Arc::new(|_| panic!("playback recheck must run first")));
        if par2 { health.with_par2() } else { health }
    };

    let server = LoopbackServer::start(articles.clone()).await.unwrap();
    let db = Db::connect(url).await.unwrap();
    let queue = Queue::new(db.clone(), client(&server));
    let (item, _) = import_through(&queue, &db, &articles, len, "a.mkv").await;
    drop(queue);
    let health = Arc::new(checker(&db, &server));
    db.request_recheck(item.id, Recheck::User).await.unwrap();
    let (meta, generation) = db.item_meta_generation(item.id).await.unwrap().unwrap();
    // First a clean check, then a check that would clear the same hole.
    let mut first_miss = None;
    for _ in 0..2 {
        let (arrived, release) = server.hold_article(&articles[0].message_id);
        let worker = Arc::clone(&health);
        let checking = tokio::spawn(async move { worker.step().await.unwrap() });
        tokio::time::timeout(Duration::from_secs(2), arrived)
            .await
            .unwrap()
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), health.report(item.id, &[3], &[]))
            .await
            .expect("a provider read must not hold the database write lock")
            .unwrap();
        let reported = db.health(item.id).await.unwrap().unwrap().1;
        assert_eq!(reported.state, HealthState::Suspect);
        assert_eq!(reported.recheck, Recheck::Playback);
        let since = reported.suspect_since.unwrap();
        assert_eq!(*first_miss.get_or_insert(since), since);
        release.send(()).unwrap();
        assert!(
            tokio::time::timeout(Duration::from_secs(5), checking)
                .await
                .unwrap()
                .unwrap()
        );
        assert_eq!(db.health(item.id).await.unwrap().unwrap().1, reported);
        assert_eq!(db.item_checks(item.id, 1).await.unwrap(), []);
        assert_eq!(
            db.item_meta_generation(item.id).await.unwrap(),
            Some((meta, generation + 1))
        );
        assert_eq!(health.stats().healthy, 0);
        assert_eq!(db.media_probe(item.id).await.unwrap().requested_at, None);
    }

    // Restart before anything answers the report.
    let reported = db.health(item.id).await.unwrap().unwrap().1;
    drop(health);
    db.close().await;
    drop((db, server));
    let db = Db::connect(url).await.unwrap();
    assert_eq!(db.health(item.id).await.unwrap().unwrap().1, reported);
    assert_eq!(stored_holes(&db, meta).await, [3]);

    // The new provider's STAT claims the missing article. Its BODY does not have it.
    let full = LoopbackServer::start(articles.clone()).await.unwrap();
    articles.remove(3);
    let partial = LoopbackServer::start_stat_present(articles).await.unwrap();
    let direct = client(&partial);
    direct.stat(&hole, Workload::Health, None).await.unwrap();
    assert!(matches!(
        direct.body(&hole, Workload::Health, None).await,
        Err(infinidysk_nntp::Error::NotFound)
    ));
    let reads = partial.body_counts()[&hole];

    // The stored report alone makes the file due.
    let miss = checker(&db, &partial);
    assert!(miss.step().await.unwrap());
    assert!(partial.body_counts()[&hole] > reads);
    assert_eq!(
        miss.stats(),
        Stats {
            unhealthy: 1,
            ..Stats::default()
        }
    );
    let (_, status) = db.health(item.id).await.unwrap().unwrap();
    assert_eq!(
        (status.state, status.recheck, status.suspect_since),
        (HealthState::Suspect, Recheck::None, reported.suspect_since)
    );
    assert_eq!(
        status.next_check,
        reported.suspect_since.map(|since| since + 15 * 60 * 1000),
        "a miss this early waits to be confirmed"
    );
    assert_eq!(stored_holes(&db, meta).await, [3]);
    assert_eq!(db.item_checks(item.id, 1).await.unwrap(), []);
    assert_eq!(db.media_probe(item.id).await.unwrap().requested_at, None);

    // Only a read of the article clears the hole.
    let health = checker(&db, &full);
    assert!(health.request_check(item.id).await.unwrap());
    assert!(health.step().await.unwrap());
    assert!(full.body_counts().contains_key(&hole));
    assert_eq!(stored_holes(&db, meta).await, [] as [u32; 0]);
    assert_eq!(
        db.item_meta_generation(item.id).await.unwrap(),
        Some((meta, generation + 2))
    );
    let (_, status) = db.health(item.id).await.unwrap().unwrap();
    assert_eq!(
        (status.state, status.recheck),
        (HealthState::Healthy, Recheck::None)
    );

    // A later report holds the pending media analysis back until the file recovers.
    assert!(db.next_media_probe().await.unwrap().is_some());
    health.report(item.id, &[3], &[]).await.unwrap();
    assert!(db.next_media_probe().await.unwrap().is_none());
    assert!(miss.step().await.unwrap());
    let (_, status) = db.health(item.id).await.unwrap().unwrap();
    assert_eq!(
        (status.state, status.recheck),
        (HealthState::Suspect, Recheck::None)
    );
    assert!(db.next_media_probe().await.unwrap().is_none());
    assert!(health.request_check(item.id).await.unwrap());
    assert!(health.step().await.unwrap());
    assert!(db.next_media_probe().await.unwrap().is_some());
    db.close().await;
}

/// A repair the user asks for while a check reads the file wins over the check's older
/// result: the file stays repairing, and the request keeps its grant.
#[tokio::test]
async fn a_repair_requested_during_a_check_is_not_undone_by_it() {
    let (articles, len) = mkv("requested-during-check");
    let server = LoopbackServer::start(articles.clone()).await.unwrap();
    let (db, item, _) = import(&server, &articles, len).await;
    let (_arr_tx, arr) = watch::channel(Vec::new());
    let (_settings_tx, settings) = watch::channel(Settings::default());
    let health = Health::new(db.clone(), client(&server), arr, settings).unwrap();
    let (_, mut status) = db.health(item.id).await.unwrap().unwrap();
    status.state = HealthState::Unchecked;
    status.next_check = Some(0);
    db.set_health(item.id, &status, Recheck::None)
        .await
        .unwrap();
    let checks = db.item_checks(item.id, 10).await.unwrap().len();
    let (arrived, release) = server.hold_article(&articles[0].message_id);
    let checking = tokio::spawn(async move { health.step().await.unwrap() });
    tokio::time::timeout(Duration::from_secs(2), arrived)
        .await
        .unwrap()
        .unwrap();
    assert!(
        db.request_repair(item.id, infinidysk_db::now_ms())
            .await
            .unwrap()
    );
    release.send(()).unwrap();
    assert!(checking.await.unwrap());
    let (_, after) = db.health(item.id).await.unwrap().unwrap();
    assert_eq!(after.state, HealthState::Repairing);
    assert_eq!(db.item_checks(item.id, 10).await.unwrap().len(), checks);
    assert!(
        !db.grant_replacement(item.id, &item.path, infinidysk_db::now_ms())
            .await
            .unwrap(),
        "the request keeps its grant"
    );
}

#[tokio::test]
async fn a_degraded_item_queues_par2_without_asking_arr_to_replace_it() {
    let (mut articles, len) = mkv("degraded-repair");
    let full = LoopbackServer::start(articles.clone()).await.unwrap();
    let (db, item, _) = import(&full, &articles, len).await;
    articles.pop().unwrap();
    let missing = articles.len();
    let partial = LoopbackServer::start(articles).await.unwrap();
    let (calls, arr) = fake_sonarr().await;
    let (_settings_tx, settings) = watch::channel(Settings::default());
    let health = Health::new(db.clone(), client(&partial), arr, settings)
        .unwrap()
        .with_par2();

    health.report(item.id, &[missing], &[]).await.unwrap();
    assert!(health.step().await.unwrap());
    let (_, status) = db.health(item.id).await.unwrap().unwrap();
    assert_eq!(status.state, HealthState::Degraded);
    assert_eq!(
        status.recheck,
        Recheck::None,
        "the queued job clears the retry kept until it was requested"
    );
    assert!(
        status.next_check.unwrap() - status.last_check.unwrap() > 50 * 60 * 1000,
        "the queued job restores the routine date"
    );
    assert!(calls.0.lock().unwrap().is_empty());
    assert_eq!(
        db.par2_result(infinidysk_db::repair::Owner::Item(item.id), false)
            .await
            .unwrap()
            .unwrap()
            .state,
        0
    );
}

#[tokio::test]
async fn new_damage_after_a_par2_success_queues_it_again_but_an_unavailable_result_stands() {
    for (finished, rerun) in [(3, true), (5, false)] {
        let (mut articles, len) = mkv("degraded-again");
        let full = LoopbackServer::start(articles.clone()).await.unwrap();
        let (db, item, _) = import(&full, &articles, len).await;
        let owner = infinidysk_db::repair::Owner::Item(item.id);
        db.request_par2(owner, false, 1).await.unwrap().unwrap();
        let claim = db.claim_par2(1).await.unwrap().unwrap().claim();
        db.finish_par2(claim, finished, "", 0, 0, 2, None, 0)
            .await
            .unwrap();
        articles.pop().unwrap();
        let missing = articles.len();
        let partial = LoopbackServer::start(articles).await.unwrap();
        let (_calls, arr) = fake_sonarr().await;
        let (_settings_tx, settings) = watch::channel(Settings::default());
        let health = Health::new(db.clone(), client(&partial), arr, settings)
            .unwrap()
            .with_par2();

        health.report(item.id, &[missing], &[]).await.unwrap();
        assert!(health.step().await.unwrap());
        let job = db.par2_result(owner, false).await.unwrap().unwrap();
        assert_eq!(job.pending(), rerun, "after state {finished}");
    }
}

#[tokio::test]
async fn exhausted_arr_attempts_fall_back_to_par2() {
    let (articles, len) = mkv("spent-repair-budget");
    let server = LoopbackServer::start(articles.clone()).await.unwrap();
    let (db, item, _) = import(&server, &articles, len).await;
    let (calls, arr) = fake_sonarr().await;
    let (_settings_tx, settings) = watch::channel(Settings::default());
    let health = Health::new(db.clone(), client(&server), arr, settings)
        .unwrap()
        .with_repair_delay(|_, _| Some(Duration::from_mins(15)))
        .with_par2();
    let (_, mut status) = db.health(item.id).await.unwrap().unwrap();
    status.state = HealthState::Repairing;
    status.repair_attempts = 3;
    status.next_check = Some(0);
    db.set_health(item.id, &status, Recheck::None)
        .await
        .unwrap();
    assert!(health.step().await.unwrap());
    assert!(calls.0.lock().unwrap().is_empty());
    assert_eq!(
        db.health(item.id).await.unwrap().unwrap().1.state,
        HealthState::Repairing
    );
    assert_eq!(
        db.par2_result(infinidysk_db::repair::Owner::Item(item.id), false)
            .await
            .unwrap()
            .unwrap()
            .state,
        0
    );
}

#[tokio::test]
async fn exhausted_arr_attempts_give_up_without_par2_even_while_open() {
    let (articles, len) = mkv("spent-no-par2");
    let server = LoopbackServer::start(articles.clone()).await.unwrap();
    let (db, item, _) = import(&server, &articles, len).await;
    let (calls, arr) = fake_sonarr().await;
    let (_settings_tx, settings) = watch::channel(Settings::default());
    let health = Health::new(db.clone(), client(&server), arr, settings)
        .unwrap()
        .with_repair_delay(move |id, _| (id == item.id).then_some(Duration::from_mins(15)));
    let (_, mut status) = db.health(item.id).await.unwrap().unwrap();
    status.state = HealthState::Repairing;
    status.repair_attempts = 3;
    status.next_check = Some(0);
    db.set_health(item.id, &status, Recheck::None)
        .await
        .unwrap();
    assert!(health.step().await.unwrap());
    assert!(calls.0.lock().unwrap().is_empty());
    assert_eq!(
        db.health(item.id).await.unwrap().unwrap().1.state,
        HealthState::ActionNeeded
    );
}

#[tokio::test]
async fn unavailable_arr_falls_back_to_par2_and_releases_write_admission() {
    let (articles, len) = mkv("par2-health");
    let server = LoopbackServer::start(articles.clone()).await.unwrap();
    let (db, item, _) = import(&server, &articles, len).await;
    let (_arr_tx, arr) = watch::channel(Vec::new());
    let (_settings_tx, settings) = watch::channel(Settings::default());
    let health = Health::new(db.clone(), client(&server), arr, settings)
        .unwrap()
        .with_par2();
    let (_, mut status) = db.health(item.id).await.unwrap().unwrap();
    status.state = HealthState::Repairing;
    status.next_check = Some(0);
    db.set_health(item.id, &status, Recheck::None)
        .await
        .unwrap();
    assert!(health.step().await.unwrap());
    let (_, status) = db.health(item.id).await.unwrap().unwrap();
    assert_eq!(status.state, HealthState::Repairing);
    assert_eq!(
        db.par2_result(infinidysk_db::repair::Owner::Item(item.id), false)
            .await
            .unwrap()
            .unwrap()
            .state,
        0
    );
    let _paused = tokio::time::timeout(Duration::from_secs(1), db.pause_writes())
        .await
        .unwrap();
}

/// A 100 KB MKV posted under `prefix`.
fn mkv(prefix: &str) -> (Vec<Article>, usize) {
    let mut data: Vec<u8> = (0..100_000u32)
        .map(|i| u8::try_from(i % 251).unwrap())
        .collect();
    data[..4].copy_from_slice(&[0x1A, 0x45, 0xDF, 0xA3]);
    (post(prefix, "a.mkv", &data, ARTICLE), data.len())
}

/// A fresh database holding `articles` imported as `/content/tv/job/job.mkv`.
async fn import(
    server: &LoopbackServer,
    articles: &[Article],
    len: usize,
) -> (TestDb, Item, JobId) {
    import_at(server, articles, len, "a.mkv", 5).await
}

type Checked<'a> = Pin<
    Box<dyn Future<Output = Result<Option<infinidysk_db::FirstCheck>, import::Error>> + Send + 'a>,
>;

/// Runs the first health check of a 100 % import, as the app does.
struct FirstCheck;

impl Verifier for FirstCheck {
    fn verify<'a>(
        &'a self,
        articles: &'a dyn Articles,
        output: &'a Output,
        posted: Option<i64>,
    ) -> Checked<'a> {
        Box::pin(async move {
            let name = output.path.last().unwrap();
            infinidysk_health::first_check(articles, &output.meta, name, posted, true)
                .await
                .map_err(|error| match error {
                    Unverified::Damaged(message) => import::Error::Missing(message),
                    Unverified::Inconclusive(error) => import::Error::Retry(error),
                })
        })
    }
}

/// A fresh database holding `articles` of file `name` imported at a `percent` sample as
/// `/content/tv/job/job.<ext>`.
async fn import_at(
    server: &LoopbackServer,
    articles: &[Article],
    len: usize,
    name: &str,
    percent: u8,
) -> (TestDb, Item, JobId) {
    let (db, queue) = checking_queue(server, percent).await;
    let (item, job) = import_through(&queue, &db, articles, len, name).await;
    (db, item, job)
}

/// A queue on a fresh database, sampling `percent` and running the first health check of
/// a 100 % import.
async fn checking_queue(server: &LoopbackServer, percent: u8) -> (TestDb, Queue) {
    let dir = temp_db_dir();
    let db = Db::connect(&format!("sqlite:{}", db_path(&dir).display()))
        .await
        .unwrap();
    let queue = Queue::new(db.clone(), client(server));
    queue.set_verifier(Arc::new(FirstCheck));
    queue.update_rules(|r| r.check_percent = percent);
    (TestDb { db, _dir: dir }, queue)
}

/// A test database and the temp folder that holds it. Dropping it removes the folder with
/// the database and its `-wal` and `-shm` files, also when the test panics.
struct TestDb {
    // Declared first so the pool drops before its folder is removed.
    db: Db,
    _dir: tempfile::TempDir,
}

impl std::ops::Deref for TestDb {
    type Target = Db;

    fn deref(&self) -> &Db {
        &self.db
    }
}

/// A new temp folder for one test database. [`db_path`] names the file inside it.
fn temp_db_dir() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("infinidysk-health-")
        .tempdir()
        .expect("the temp folder is writable")
}

fn db_path(dir: &tempfile::TempDir) -> std::path::PathBuf {
    dir.path().join("health.sqlite")
}

/// Imports `articles` of file `name` through `queue` as `/content/tv/job/job.<ext>`.
async fn import_through(
    queue: &Queue,
    db: &Db,
    articles: &[Article],
    len: usize,
    name: &str,
) -> (Item, JobId) {
    let job = Submission {
        file_name: "job.nzb",
        category: "tv",
        priority: 0,
        post_processing: 0,
    };
    let job = queue
        .enqueue(&job, &nzb(articles, len, name))
        .await
        .unwrap();
    assert!(queue.process_next().await);
    let ext = name.rsplit('.').next().unwrap();
    let item = db
        .item_by_path(&format!("/content/tv/job/job.{ext}"))
        .await
        .unwrap()
        .unwrap();
    (item, job)
}

#[tokio::test]
async fn a_full_import_is_the_first_health_check() {
    let (articles, len) = mkv("first");
    let server = LoopbackServer::start(articles.clone()).await.unwrap();
    let (db, item, _) = import_at(&server, &articles, len, "a.mkv", 5).await;
    let (_, status) = db.health(item.id).await.unwrap().unwrap();
    assert_eq!(
        status.state,
        HealthState::Unchecked,
        "a sample proves little"
    );
    assert_eq!(db.item_checks(item.id, 5).await.unwrap(), []);

    let (db, item, _) = import_at(&server, &articles, len, "a.mkv", 100).await;
    let (_, status) = db.health(item.id).await.unwrap().unwrap();
    assert_eq!(status.state, HealthState::Healthy);
    assert!(status.last_check.is_some() && status.next_check > status.last_check);
    let checks = db.item_checks(item.id, 5).await.unwrap();
    assert_eq!(checks.len(), 1);
    assert_eq!(checks[0].result, HealthResult::Healthy);
    assert!(
        db.media_probe(item.id)
            .await
            .unwrap()
            .requested_at
            .is_some()
    );
}

#[tokio::test]
async fn a_name_matched_import_is_the_first_health_check() {
    let (articles, len) = mkv("name-matched");
    let server = LoopbackServer::start(articles.clone()).await.unwrap();
    let (db, queue) = checking_queue(&server, 5).await;
    db.reject_release("job", &["replaced-0@loopback"], 0, i64::MAX)
        .await
        .unwrap();
    let (item, _) = import_through(&queue, &db, &articles, len, "a.mkv").await;
    let (_, status) = db.health(item.id).await.unwrap().unwrap();
    assert_eq!(
        status.state,
        HealthState::Healthy,
        "the name forced a full check"
    );
    assert!(status.last_check.is_some());
}

/// A running [`sonarr`], as the only Arr instance.
async fn fake_sonarr() -> (Log, watch::Receiver<Vec<Arr>>) {
    let log: Log = Arc::default();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let unknown = axum::routing::get(axum::http::StatusCode::NOT_FOUND);
    let app = axum::Router::new()
        .route("/api/v3/episodefile/9", unknown)
        .fallback(sonarr)
        .with_state(Arc::clone(&log));
    tokio::spawn(async move { axum::serve(listener, app).await });
    let (_tx, arr) = watch::channel(vec![Arr {
        id: uuid::Uuid::nil(),
        name: "sonarr".to_owned(),
        profile: Profile::Sonarr,
        url,
        api_key: "k".to_owned(),
    }]);
    (log, arr)
}

/// Answers like Sonarr for one episode imported from a handed-off STRM and logs every
/// call; its file has moved since import. Once the episode file is deleted, a
/// replacement (file 8) shows up.
async fn sonarr(State(state): State<Log>, req: Request) -> Json<Value> {
    let call = format!("{} {}", req.method(), req.uri());
    let event = req
        .uri()
        .query()
        .unwrap_or_default()
        .contains("eventType=3");
    state.0.lock().unwrap().push(call.clone());
    if call == "DELETE /api/v3/episodefile/7" {
        state.1.store(true, Ordering::Relaxed);
    }
    let replaced = state.1.load(Ordering::Relaxed);
    Json(match req.uri().path() {
        "/api" => json!({ "current": "v3", "deprecated": [] }),
        "/api/v3/history" if event => json!({ "records": [{
            "id": 21, "episodeId": 5,
            "data": { "droppedPath": "/data/strm/tv/job/job.strm", "importedPath": "/tv/Show/a.strm" },
        }]}),
        "/api/v3/history" => json!({ "records": [{ "id": 11, "episodeId": 5, "data": {} }] }),
        "/api/v3/episode/5" => json!({ "episodeFileId": if replaced { 8 } else { 7 } }),
        "/api/v3/episode" => json!([{ "id": 5 }]),
        "/api/v3/episodefile/7" => json!({ "id": 7, "path": "/tv/Show/S01E01.strm" }),
        "/api/v3/episodefile/8" => json!({ "id": 8, "path": "/tv/Show/b.mkv" }),
        "/api/v3/queue/details" => json!([]),
        _ => json!({}),
    })
}

#[tokio::test(flavor = "multi_thread")]
#[allow(clippy::significant_drop_tightening)] // False positive: `Arc`s moved into `Queue` and `Health`.
async fn missing_article_is_replaced_through_sonarr() {
    let mut data: Vec<u8> = (0..100_000u32)
        .map(|i| u8::try_from(i % 251).unwrap())
        .collect();
    data[..4].copy_from_slice(&[0x1A, 0x45, 0xDF, 0xA3]);
    let articles = post("a", "a.mkv", &data, ARTICLE);
    let full = LoopbackServer::start(articles.clone()).await.unwrap();
    let db_dir = temp_db_dir();
    let path = db_path(&db_dir);
    let db = Db::connect(&format!("sqlite:{}", path.display()))
        .await
        .unwrap();
    let queue = Queue::new(db.clone(), client(&full));
    let job = Submission {
        file_name: "job.nzb",
        category: "tv",
        priority: 0,
        post_processing: 0,
    };
    let job = queue
        .enqueue(&job, &nzb(&articles, data.len(), "a.mkv"))
        .await
        .unwrap();
    assert!(queue.process_next().await);
    assert_eq!(
        db.history_entry(job).await.unwrap().unwrap().status,
        JobStatus::Completed
    );
    let item = db
        .item_by_path("/content/tv/job/job.mkv")
        .await
        .unwrap()
        .unwrap();
    // The webhook recorded file 7; a rename since is not a replacement.
    db.record_owner(
        uuid::Uuid::nil(),
        item.id,
        Some(7),
        "/tv/Show/S01E01.strm",
        Some(job),
    )
    .await
    .unwrap();

    let log: Log = Arc::default();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let app = axum::Router::new()
        .fallback(sonarr)
        .with_state(Arc::clone(&log));
    tokio::spawn(async move { axum::serve(listener, app).await });
    let (_tx, arr) = watch::channel(vec![Arr {
        id: uuid::Uuid::nil(),
        name: "sonarr".to_owned(),
        profile: Profile::Sonarr,
        url,
        api_key: "k".to_owned(),
    }]);
    let (_settings_tx, settings) = watch::channel(Settings::default());

    let health = Health::new(db.clone(), client(&full), arr.clone(), settings.clone()).unwrap();
    assert!(health.step().await.unwrap());
    assert!(
        !health.step().await.unwrap(),
        "rescheduled after a healthy check"
    );
    let state = |db: Db| async move { db.health(item.id).await.unwrap().map(|(_, s)| s.state) };
    assert_eq!(state(db.clone()).await, Some(HealthState::Healthy));

    // Segment 1 is in every sample; 16 KB of 100 KB is too much to play through.
    let mut gone = articles.clone();
    gone.remove(1);
    let partial = LoopbackServer::start(gone).await.unwrap();
    let health = Health::new(db.clone(), client(&partial), arr, settings)
        .unwrap()
        .with_par2()
        .with_arr_wait(Duration::ZERO);
    assert!(health.request_check(item.id).await.unwrap());
    assert!(health.step().await.unwrap());
    assert_eq!(state(db.clone()).await, Some(HealthState::Suspect));
    assert!(!health.step().await.unwrap(), "the confirming check waits");
    assert!(log.0.lock().unwrap().is_empty(), "one miss changes nothing");
    // Health finds the owner from the download folder, not the SAB history row.
    assert_eq!(db.delete_history(&[job]).await.unwrap(), 1);

    // Playback hitting the hole rechecks at once, but confirms only 15 minutes after the
    // first miss.
    health.report(item.id, &[1], &[]).await.unwrap();
    assert!(health.step().await.unwrap());
    assert_eq!(state(db.clone()).await, Some(HealthState::Suspect));
    let (_, mut status) = db.health(item.id).await.unwrap().unwrap();
    status.suspect_since = Some(status.suspect_since.unwrap() - 15 * 60_000);
    status.next_check = Some(0);
    db.set_health(item.id, &status, Recheck::None)
        .await
        .unwrap();
    assert!(health.step().await.unwrap());
    assert_eq!(state(db.clone()).await, Some(HealthState::Repairing));
    assert!(health.step().await.unwrap());
    assert_eq!(state(db.clone()).await, Some(HealthState::Hidden));
    assert!(db.par2_jobs().await.unwrap().is_empty());
    assert_eq!(
        log.0.lock().unwrap().clone(),
        [
            "GET /api".to_owned(),
            format!("GET /api/v3/history?downloadId={job}&eventType=3&pageSize=1000"),
            "GET /api/v3/episode/5".to_owned(),
            "GET /api/v3/episodefile/7".to_owned(),
            "GET /api".to_owned(),
            "GET /api/v3/queue/details?episodeIds=5".to_owned(),
            format!("GET /api/v3/history?downloadId={job}&eventType=1&pageSize=1"),
            "POST /api/v3/history/failed/11".to_owned(),
            "DELETE /api/v3/episodefile/7".to_owned(),
            "POST /api/v3/command".to_owned(),
        ]
    );

    // Held for a replacement that is not proved, the file waits and nothing is recorded.
    let owner = infinidysk_db::ArrOwner {
        item: item.id,
        file_id: None,
        path: String::new(),
        remap_pending: false,
    };
    let why = infinidysk_db::Superseded {
        kind: "episode",
        media: &[5],
        reason: infinidysk_db::HELD_BY_REPAIR,
        at: 0,
    };
    let hold = db.hold_before(uuid::Uuid::now_v7(), &owner, None, &why);
    let hold = hold.await.unwrap().unwrap();
    let (_, mut status) = db.health(item.id).await.unwrap().unwrap();
    status.next_check = Some(0);
    db.set_health(item.id, &status, Recheck::None)
        .await
        .unwrap();
    assert!(health.step().await.unwrap());
    assert_eq!(state(db.clone()).await, Some(HealthState::Hidden));
    assert!(
        !health.step().await.unwrap(),
        "not due before the next hour"
    );
    let ended = db.end_hold(hold.id, true).await.unwrap();
    assert_eq!(ended, infinidysk_db::HoldEnd::Ended);

    // Hourly reconciliation sees the replacement and drops the broken file.
    let (_, mut status) = db.health(item.id).await.unwrap().unwrap();
    status.next_check = Some(0);
    db.set_health(item.id, &status, Recheck::None)
        .await
        .unwrap();
    assert!(health.step().await.unwrap());
    assert!(db.item(item.id).await.unwrap().is_none());

    let results: Vec<_> = db
        .health_checks(infinidysk_db::HealthFilter::default(), 10)
        .await
        .unwrap()
        .into_iter()
        .map(|(c, _)| (c.result, c.repair))
        .collect();
    assert_eq!(
        results,
        [
            (HealthResult::Missing, Repair::Replaced),
            (HealthResult::Missing, Repair::ReplacementRequested),
            (HealthResult::Missing, Repair::None),
            (HealthResult::Missing, Repair::None),
            (HealthResult::Healthy, Repair::None),
        ]
    );

    // The same articles under another name are refused at once, never queued.
    let copy = Submission {
        file_name: "copy.nzb",
        category: "tv",
        priority: 0,
        post_processing: 0,
    };
    let copy = queue
        .enqueue(&copy, &nzb(&articles, data.len(), "a.mkv"))
        .await
        .unwrap();
    assert!(!queue.process_next().await);
    assert_eq!(
        db.history_entry(copy).await.unwrap().unwrap().status,
        JobStatus::Failed
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn unreadable_file_does_not_block_the_next() {
    let mut data: Vec<u8> = (0..40_000u32)
        .map(|i| u8::try_from(i % 251).unwrap())
        .collect();
    data[..4].copy_from_slice(&[0x1A, 0x45, 0xDF, 0xA3]);
    let (bad, good) = (
        post("c", "c.mkv", &data, ARTICLE),
        post("d", "d.mkv", &data, ARTICLE),
    );
    let server = LoopbackServer::start([bad.clone(), good.clone()].concat())
        .await
        .unwrap();
    let db_dir = temp_db_dir();
    let path = db_path(&db_dir);
    let db = Db::connect(&format!("sqlite:{}", path.display()))
        .await
        .unwrap();
    let queue = Queue::new(db.clone(), client(&server));
    for (name, articles) in [("bad", &bad), ("good", &good)] {
        let job = Submission {
            file_name: &format!("{name}.nzb"),
            category: "tv",
            priority: 0,
            post_processing: 0,
        };
        queue
            .enqueue(&job, &nzb(articles, data.len(), "x.mkv"))
            .await
            .unwrap();
        assert!(queue.process_next().await);
    }
    drop(queue);
    let item = |name: &'static str| {
        let db = db.clone();
        async move {
            db.item_by_path(&format!("/content/tv/{name}/{name}.mkv"))
                .await
                .unwrap()
                .unwrap()
        }
    };
    let (bad, good) = (item("bad").await, item("good").await);
    db.update_blob(bad.meta_blob.unwrap(), b"not a blob")
        .await
        .unwrap();
    db.request_recheck(bad.id, Recheck::Playback).await.unwrap();
    let (_tx, arr) = watch::channel(Vec::new());
    let (_settings_tx, settings) = watch::channel(Settings::default());
    let health = Health::new(db.clone(), client(&server), arr, settings).unwrap();

    assert!(health.step().await.unwrap());
    assert!(health.step().await.unwrap());
    let status = |id| {
        let db = db.clone();
        async move { db.health(id).await.unwrap().unwrap().1 }
    };
    let bad = status(bad.id).await;
    assert_eq!(bad.state, HealthState::Unchecked);
    assert!(bad.next_check.unwrap() > infinidysk_db::now_ms());
    assert_eq!(status(good.id).await.state, HealthState::Healthy);
}

#[tokio::test(flavor = "multi_thread")]
async fn playback_misses_a_minute_apart_do_not_repair() {
    let (articles, len) = mkv("e");
    let full = LoopbackServer::start(articles.clone()).await.unwrap();
    let (db, item, _) = import(&full, &articles, len).await;
    let mut gone = articles;
    gone.remove(1);
    let partial = LoopbackServer::start(gone).await.unwrap();
    let (_tx, arr) = watch::channel(Vec::new());
    let (_settings_tx, settings) = watch::channel(Settings::default());
    let health = Health::new(db.clone(), client(&partial), arr, settings).unwrap();

    health.report(item.id, &[1], &[]).await.unwrap();
    let (_, mut status) = db.health(item.id).await.unwrap().unwrap();
    let first = status.suspect_since.unwrap() - 60_000;
    status.suspect_since = Some(first);
    db.set_health(item.id, &status, Recheck::None)
        .await
        .unwrap();
    health.report(item.id, &[1], &[]).await.unwrap();
    assert!(health.step().await.unwrap());
    let (_, status) = db.health(item.id).await.unwrap().unwrap();
    assert_eq!(status.state, HealthState::Suspect);
    assert_eq!(status.next_check, Some(first + 15 * 60_000));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_fallback_id_does_not_hide_a_hole_playback_hits() {
    let (articles, len) = mkv("g");
    let server = LoopbackServer::start(articles.clone()).await.unwrap();
    let (db, item, _) = import(&server, &articles, len).await;
    let blob = item.meta_blob.unwrap();
    let mut meta =
        infinidysk_core::blob::decode_meta(&db.blob(blob).await.unwrap().unwrap()).unwrap();
    let infinidysk_core::FileMeta::Nzb(f) = &mut meta else {
        panic!("a plain file")
    };
    // Segment 1 is in every sample.
    let segment = &mut f.segments.items[1];
    segment.fallbacks = vec![std::mem::replace(&mut segment.id, "absent@x".to_owned())];
    db.update_blob(blob, &infinidysk_core::blob::encode_meta(&meta).unwrap())
        .await
        .unwrap();
    let (_tx, arr) = watch::channel(Vec::new());
    let (_settings_tx, settings) = watch::channel(Settings::default());
    let health = Health::new(db.clone(), client(&server), arr, settings).unwrap();

    assert!(health.request_check(item.id).await.unwrap());
    assert!(health.step().await.unwrap());
    let (_, status) = db.health(item.id).await.unwrap().unwrap();
    assert_eq!(status.state, HealthState::Suspect);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_wrong_part_playback_rejects_stays_corrupt() {
    let (articles, len) = mkv("h");
    let full = LoopbackServer::start(articles.clone()).await.unwrap();
    let (db, item, _) = import(&full, &articles, len).await;
    let blob = item.meta_blob.unwrap();
    let meta = infinidysk_core::blob::decode_meta(&db.blob(blob).await.unwrap().unwrap()).unwrap();
    let infinidysk_core::FileMeta::Nzb(f) = &meta else {
        panic!("a plain file")
    };
    assert!(f.segments.sizes_trusted);
    // Segment 1's id serves segment 2's article: same size, decodes cleanly.
    let mut wrong = articles.clone();
    wrong[1] = Article {
        message_id: articles[1].message_id.clone(),
        ..articles[2].clone()
    };
    let wrong = LoopbackServer::start(wrong).await.unwrap();
    let (_tx, arr) = watch::channel(Vec::new());
    let (_settings_tx, settings) = watch::channel(Settings::default());
    let health = Health::new(db.clone(), client(&wrong), arr, settings).unwrap();

    health.report(item.id, &[], &[1]).await.unwrap();
    assert!(health.step().await.unwrap());
    let (_, status) = db.health(item.id).await.unwrap().unwrap();
    assert_eq!(status.state, HealthState::Suspect);
    let meta = infinidysk_core::blob::decode_meta(&db.blob(blob).await.unwrap().unwrap()).unwrap();
    let infinidysk_core::FileMeta::Nzb(f) = &meta else {
        panic!("a plain file")
    };
    assert_eq!(f.segments.corrupt, [1]);
}

#[tokio::test(flavor = "multi_thread")]
async fn open_file_is_not_repaired() {
    let (articles, len) = mkv("f");
    let server = LoopbackServer::start(articles.clone()).await.unwrap();
    let (db, item, _) = import(&server, &articles, len).await;
    let (log, arr) = fake_sonarr().await;
    let (_settings_tx, settings) = watch::channel(Settings::default());
    let health = Health::new(db.clone(), client(&server), arr, settings)
        .unwrap()
        .with_repair_delay(move |id, _| (id == item.id).then_some(Duration::from_mins(15)));

    assert!(health.request_repair(item.id).await.unwrap());
    assert!(health.step().await.unwrap());
    let (_, status) = db.health(item.id).await.unwrap().unwrap();
    assert_eq!(status.state, HealthState::Repairing);
    assert!(status.next_check.unwrap() > infinidysk_db::now_ms());
    assert!(log.0.lock().unwrap().is_empty(), "no Arr call");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_repair_waiting_on_the_arr_lets_compaction_pause_writes() {
    // `sonarr`, holding the blocklist response until `release` once it has `arrived`.
    async fn gated(
        State((log, arrived, release)): State<(Log, Arc<Notify>, Arc<Notify>)>,
        req: Request,
    ) -> Json<Value> {
        if req.uri().path() == "/api/v3/history/failed/11" {
            arrived.notify_one();
            release.notified().await;
        }
        sonarr(State(log), req).await
    }

    let (articles, len) = mkv("w");
    let server = LoopbackServer::start(articles.clone()).await.unwrap();
    let (db, item, job) = import(&server, &articles, len).await;
    db.record_owner(
        uuid::Uuid::nil(),
        item.id,
        Some(7),
        "/tv/Show/S01E01.strm",
        Some(job),
    )
    .await
    .unwrap();
    let (arrived, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let log = Log::default();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let app = axum::Router::new().fallback(gated).with_state((
        Arc::clone(&log),
        Arc::clone(&arrived),
        Arc::clone(&release),
    ));
    tokio::spawn(async move { axum::serve(listener, app).await });
    let (_arr_tx, arr) = watch::channel(vec![Arr {
        id: uuid::Uuid::nil(),
        name: "sonarr".to_owned(),
        profile: Profile::Sonarr,
        url,
        api_key: "k".to_owned(),
    }]);
    let (_settings_tx, settings) = watch::channel(Settings::default());
    let health = Health::new(db.clone(), client(&server), arr, settings)
        .unwrap()
        .with_arr_wait(Duration::ZERO);

    assert!(health.request_repair(item.id).await.unwrap());
    let mut repair = tokio::spawn(async move { health.step().await.unwrap() });
    tokio::time::timeout(Duration::from_secs(10), arrived.notified())
        .await
        .expect("the repair blocklists the grab");
    let paused = tokio::time::timeout(Duration::from_secs(1), db.pause_writes())
        .await
        .expect("a repair waiting on the Arr holds no write permit");
    release.notify_one();
    tokio::time::timeout(Duration::from_secs(10), async {
        while !log
            .0
            .lock()
            .unwrap()
            .iter()
            .any(|c| c == "POST /api/v3/command")
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the repair asks the Arr to search");
    assert!(
        tokio::time::timeout(Duration::from_secs(1), &mut repair)
            .await
            .is_err(),
        "the repair's result waits for the pause"
    );
    let (_, status) = db.health(item.id).await.unwrap().unwrap();
    assert_eq!(status.state, HealthState::Repairing);
    drop(paused);
    assert!(repair.await.unwrap());
    let (_, status) = db.health(item.id).await.unwrap().unwrap();
    assert_eq!(status.state, HealthState::Hidden);
}

/// Only one PAR2 repair runs at a time. The Arr repair of another file still hides that
/// file and requests its search while a provider reply holds the PAR2 repair up. The
/// replacement download itself is not part of this test.
#[tokio::test]
async fn an_arr_search_progresses_while_an_unrelated_par2_repair_waits_on_a_provider() {
    use infinidysk_db::repair::Owner;
    use infinidysk_queue::repair;

    // Bounds a hang; no assertion depends on how fast a step is.
    const LIVENESS: Duration = Duration::from_secs(30);

    // The two files the PAR2 fixture protects. The provider lost one article of the first.
    let data: Vec<u8> = (0..100_000_usize)
        .map(|i| ((i * 31 + i / 251) % 256).to_le_bytes()[0])
        .collect();
    let mut a = post("par2-a", "a.bin", &data, 7000);
    let b = post("par2-b", "b.bin", &data[..8192], 3000);
    let mut damaged_nzb = String::from("<nzb>");
    for (name, articles) in [("a.bin", &a), ("b.bin", &b)] {
        write!(damaged_nzb, "<file subject=\"{name}\"><segments>").unwrap();
        for (i, article) in articles.iter().enumerate() {
            write!(
                damaged_nzb,
                "<segment bytes=\"{}\" number=\"{}\">{}</segment>",
                article.wire.len(),
                i + 1,
                article.message_id
            )
            .unwrap();
        }
        damaged_nzb.push_str("</segments></file>");
    }
    damaged_nzb.push_str("</nzb>");

    let (articles, len) = mkv("arr-owned");
    let held = a[0].message_id.clone();
    let missing = a.remove(3);
    let server = LoopbackServer::start(a.into_iter().chain(b).chain(articles.iter().cloned()))
        .await
        .unwrap();
    // The reply timer is a third of this, so the held request outlasts `LIVENESS`.
    let client = client_with_timeout(&server, Duration::from_mins(5));
    let db = Db::connect("sqlite::memory:").await.unwrap();
    let queue = Queue::new(db.clone(), Arc::clone(&client));
    let (item, job) = import_through(&queue, &db, &articles, len, "a.mkv").await;
    db.record_owner(
        uuid::Uuid::nil(),
        item.id,
        Some(7),
        "/tv/Show/S01E01.strm",
        Some(job),
    )
    .await
    .unwrap();

    // The damaged NZB waits in the queue with its repair claimed, as the worker leaves it.
    let submission = Submission {
        file_name: "damaged.nzb",
        category: "tv",
        priority: 0,
        post_processing: 0,
    };
    let damaged = Owner::Queue(
        queue
            .enqueue(&submission, damaged_nzb.as_bytes())
            .await
            .unwrap(),
    );
    db.request_par2(damaged, false, 0).await.unwrap().unwrap();
    db.claim_par2_lane(0, false, false).await.unwrap().unwrap();

    let (log, arr) = fake_sonarr().await;
    let (_settings_tx, settings) = watch::channel(Settings::default());
    let health = Health::new(db.clone(), Arc::clone(&client), arr, settings)
        .unwrap()
        .with_gates(move || !queue.active().is_empty(), || false)
        .with_par2()
        .with_arr_wait(Duration::ZERO);

    let mut reader = infinidysk_par2::Reader::default();
    reader.push(include_bytes!("../../par2/tests/fixtures/set.par2"));
    reader.push(include_bytes!("../../par2/tests/fixtures/set.vol0+3.par2"));
    let set = reader.sets()[0];
    let cancel = tokio_util::sync::CancellationToken::new();
    let (arrived, release) = server.hold_article(&held);
    let mut execution = std::pin::pin!(repair::execute(
        &client,
        Arc::new(infinidysk_queue::nzb::parse(damaged_nzb.as_bytes()).unwrap()),
        Arc::new(reader),
        set,
        repair::Limits {
            requests: 1000,
            decoded_bytes: 512_000_000,
            memory_bytes: 64_000_000,
            comparisons: 1_000_000,
            retained_bytes: 1_000_000,
        },
        false,
        repair::Context::default(),
        &cancel,
    ));
    let while_held = async {
        arrived.await.unwrap();
        let status = repair_once(&db, &health, item.id).await;
        assert_eq!(status.state, HealthState::Hidden);
        let searches = log
            .0
            .lock()
            .unwrap()
            .iter()
            .filter(|call| *call == "POST /api/v3/command")
            .count();
        assert_eq!(searches, 1, "the Arr is asked to search once");
        assert!(
            db.par2_result(Owner::Item(item.id), false)
                .await
                .unwrap()
                .is_none(),
            "the Arr takes the request, so PAR2 is not asked"
        );
        assert_eq!(
            db.par2_result(damaged, false).await.unwrap().unwrap().state,
            1,
            "the PAR2 repair is still claimed"
        );
        assert_eq!(
            server.body_counts()[&held],
            1,
            "the first request is still held; a timeout would have sent another"
        );
    };
    tokio::select! {
        biased;
        result = &mut execution => {
            panic!("the PAR2 repair ended while its article was held: {:?}", result.err());
        }
        done = tokio::time::timeout(LIVENESS, while_held) => {
            done.expect("the Arr search is requested while the PAR2 repair waits");
        }
    }

    release.send(()).unwrap();
    let repaired = tokio::time::timeout(LIVENESS, execution)
        .await
        .expect("the PAR2 repair continues once the provider answers")
        .unwrap();
    let (_, bytes) = repaired
        .patches
        .iter()
        .find(|(patch, _)| patch.source.message_id.as_ref() == Some(&missing.message_id))
        .expect("the missing article is rebuilt");
    assert_eq!(bytes, &data[21_000..28_000]);
}

#[tokio::test(flavor = "multi_thread")]
async fn carried_over_file_is_repaired_through_its_recorded_download() {
    let (articles, len) = mkv("g");
    let server = LoopbackServer::start(articles.clone()).await.unwrap();
    let (source, item, job) = import(&server, &articles, len).await;
    // A copy into a fresh install, where the download folder has no job record.
    let db_dir = temp_db_dir();
    let path = db_path(&db_dir);
    let db = Db::connect(&format!("sqlite:{}", path.display()))
        .await
        .unwrap();
    let mut items = Vec::new();
    for p in ["/content/tv", "/content/tv/job", "/content/tv/job/job.mkv"] {
        items.push(source.item_by_path(p).await.unwrap().unwrap());
    }
    let mut blobs = Vec::new();
    for id in items
        .iter()
        .flat_map(|i| [i.meta_blob, i.nzb_blob])
        .flatten()
    {
        if !blobs.iter().any(|(b, _)| *b == id) {
            blobs.push((id, source.blob(id).await.unwrap().unwrap()));
        }
    }
    let blobs: Vec<_> = blobs.iter().map(|(id, b)| (*id, b.as_slice())).collect();
    db.insert(&items, &blobs).await.unwrap();
    assert_eq!(db.job_at("/content/tv/job").await.unwrap(), None);
    db.record_owner(
        uuid::Uuid::nil(),
        item.id,
        Some(7),
        "/tv/Show/S01E01.strm",
        Some(job),
    )
    .await
    .unwrap();
    let (log, arr) = fake_sonarr().await;
    let (_settings_tx, settings) = watch::channel(Settings::default());
    let health = Health::new(db.clone(), client(&server), arr, settings)
        .unwrap()
        .with_arr_wait(Duration::ZERO);

    assert!(health.request_repair(item.id).await.unwrap());
    assert!(health.step().await.unwrap());
    let (_, status) = db.health(item.id).await.unwrap().unwrap();
    assert_eq!(status.state, HealthState::Hidden);
    assert_eq!(
        log.0.lock().unwrap()[1],
        format!("GET /api/v3/history?downloadId={job}&eventType=3&pageSize=1000")
    );
}

/// Repairs a file that was adopted from a library link, so its Arr's file id `id` is known and no
/// download. `recorded` is where we know it. What became of it, and what the Arr was asked.
async fn repair_carried(
    id: Option<i64>,
    recorded: &str,
) -> (infinidysk_db::HealthStatus, Vec<String>) {
    let (articles, len) = mkv("g");
    let server = LoopbackServer::start(articles.clone()).await.unwrap();
    let (source, item, _) = import(&server, &articles, len).await;
    let db_dir = temp_db_dir();
    let path = db_path(&db_dir);
    let db = Db::connect(&format!("sqlite:{}", path.display()))
        .await
        .unwrap();
    let mut items = Vec::new();
    for p in ["/content/tv", "/content/tv/job", "/content/tv/job/job.mkv"] {
        items.push(source.item_by_path(p).await.unwrap().unwrap());
    }
    let mut blobs = Vec::new();
    for id in items
        .iter()
        .flat_map(|i| [i.meta_blob, i.nzb_blob])
        .flatten()
    {
        if !blobs.iter().any(|(b, _)| *b == id) {
            blobs.push((id, source.blob(id).await.unwrap().unwrap()));
        }
    }
    let blobs: Vec<_> = blobs.iter().map(|(id, b)| (*id, b.as_slice())).collect();
    db.insert(&items, &blobs).await.unwrap();
    db.record_owner(uuid::Uuid::nil(), item.id, id, recorded, None)
        .await
        .unwrap();
    // The Arrs were asked for their files before, so one that none of them has is unowned.
    db.write_config(&[(infinidysk_health::BACKFILLED_KEY, "1")], &[])
        .await
        .unwrap();
    let (log, arr) = fake_sonarr().await;
    let (_settings_tx, settings) = watch::channel(Settings::default());
    let health = Health::new(db.clone(), client(&server), arr, settings).unwrap();

    assert!(health.request_repair(item.id).await.unwrap());
    assert!(health.step().await.unwrap());
    let (_, status) = db.health(item.id).await.unwrap().unwrap();
    let asked = log.0.lock().unwrap().clone();
    (status, asked)
}

#[tokio::test(flavor = "multi_thread")]
async fn carried_over_file_without_a_download_is_replaced_by_search() {
    let (status, asked) = repair_carried(Some(7), "/tv/Show/S01E01.strm").await;
    assert_eq!(status.state, HealthState::Hidden);
    assert_eq!(
        asked,
        [
            "GET /api",
            "GET /api/v3/episodefile/7",
            "GET /api/v3/episode?episodeFileId=7",
            "GET /api",
            "GET /api/v3/queue/details?episodeIds=5",
            "DELETE /api/v3/episodefile/7",
            "POST /api/v3/command",
        ]
    );
}

/// An Arr with a new database numbers its files anew. The id we recorded is then of another
/// file, which nothing is wrong with, or of none, which does not make ours unowned. Nor does
/// an id that a reassignment cleared.
#[tokio::test(flavor = "multi_thread")]
async fn a_repair_never_deletes_a_file_because_its_id_moved() {
    for id in [Some(7), Some(9), None] {
        let (status, asked) = repair_carried(id, "/tv/Show/S01E09.strm").await;
        assert!(
            asked.iter().all(|call| call.starts_with("GET ")),
            "{asked:?}"
        );
        // A failed attempt, not an outage to wait for.
        assert_eq!(status.state, HealthState::Repairing);
        assert_eq!(status.repair_attempts, 1);
    }
}

/// Answers like Lidarr or Chaptarr (`/api/v1`) or Whisparr v3 (`/api/v3`) for one file
/// imported from `job/job.mkv`, and logs every call with its body.
async fn other_arr(State(log): State<Log>, req: Request) -> Json<Value> {
    let (parts, body) = req.into_parts();
    let body = axum::body::to_bytes(body, 1 << 16).await.unwrap();
    let mut call = format!("{} {}", parts.method, parts.uri);
    if !body.is_empty() {
        write!(call, " {}", String::from_utf8_lossy(&body)).unwrap();
    }
    log.0.lock().unwrap().push(call);
    let query = parts.uri.query().unwrap_or_default();
    let dropped = "/data/completed/tv/job/job.mkv";
    let path = parts.uri.path();
    let (root, path) = path.split_at(7);
    let v1 = root == "/api/v1";
    Json(match path {
        "/system/status" => json!({ "appName": "Whisparr", "version": "3.0.0.1" }),
        "/history" if query.contains("eventType=3") && v1 => json!({ "records": [{
            "id": 22, "trackId": 31, "albumId": 9, "bookId": 5,
            "data": { "droppedPath": dropped, "importedPath": "/music/A/01.mp4" },
        }]}),
        "/history" if query.contains("eventType=3") => json!({ "records": [{
            "id": 22, "movieId": 3,
            "data": { "droppedPath": dropped, "importedPath": "/movies/A/a.mkv" },
        }]}),
        "/history" => json!({ "records": [{ "id": 12, "data": {} }] }),
        "/track/31" => json!({ "trackFileId": 41 }),
        "/trackfile/41" => json!({ "id": 41, "albumId": 9, "path": "/music/A/01.mp4" }),
        // An ebook of the same book does not stand in for the broken file.
        "/bookfile" => json!([
            { "id": 52, "bookId": 5, "path": "/music/A/a.epub", "dateAdded": "2030-01-01T00:00:00Z" },
            { "id": 51, "bookId": 5, "path": "/music/A/01.mp4" },
        ]),
        "/movie/3" => json!({ "movieFile": { "id": 7, "path": "/movies/A/a.mkv" } }),
        "/queue/details" => json!([]),
        _ => json!({}),
    })
}

/// Repairs the imported file through one `profile` instance served by [`other_arr`];
/// returns the calls it made.
async fn repair_through(profile: Profile) -> (Vec<String>, JobId) {
    let (articles, len) = mkv("o");
    let server = LoopbackServer::start(articles.clone()).await.unwrap();
    let (db, item, job) = import(&server, &articles, len).await;
    let log: Log = Arc::default();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let app = axum::Router::new()
        .fallback(other_arr)
        .with_state(Arc::clone(&log));
    tokio::spawn(async move { axum::serve(listener, app).await });
    let (_tx, arr) = watch::channel(vec![Arr {
        id: uuid::Uuid::nil(),
        name: "arr".to_owned(),
        profile,
        url,
        api_key: "k".to_owned(),
    }]);
    let (_settings_tx, settings) = watch::channel(Settings::default());
    let health = Health::new(db.clone(), client(&server), arr, settings)
        .unwrap()
        .with_arr_wait(Duration::ZERO);

    assert!(health.request_repair(item.id).await.unwrap());
    assert!(health.step().await.unwrap());
    let (_, status) = db.health(item.id).await.unwrap().unwrap();
    assert_eq!(status.state, HealthState::Hidden);
    let calls = log.0.lock().unwrap().clone();
    (calls, job)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_broken_track_gets_its_album_searched_through_lidarr() {
    let (calls, job) = repair_through(Profile::Lidarr).await;
    assert_eq!(
        calls,
        [
            format!("GET /api/v1/history?downloadId={job}&eventType=3&pageSize=1000"),
            "GET /api/v1/track/31".to_owned(),
            "GET /api/v1/trackfile/41".to_owned(),
            "GET /api/v1/queue/details?albumIds=9".to_owned(),
            format!("GET /api/v1/history?downloadId={job}&eventType=1&pageSize=1"),
            "POST /api/v1/history/failed/12 {}".to_owned(),
            "DELETE /api/v1/trackfile/41".to_owned(),
            r#"POST /api/v1/command {"albumIds":[9],"name":"AlbumSearch"}"#.to_owned(),
        ]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_broken_book_file_gets_its_book_searched_through_chaptarr() {
    let (calls, job) = repair_through(Profile::Chaptarr).await;
    assert_eq!(
        calls,
        [
            format!("GET /api/v1/history?downloadId={job}&eventType=3&pageSize=1000"),
            "GET /api/v1/bookfile?bookId=5".to_owned(),
            "GET /api/v1/queue/details?bookIds=5".to_owned(),
            format!("GET /api/v1/history?downloadId={job}&eventType=1&pageSize=1"),
            "POST /api/v1/history/failed/12 {}".to_owned(),
            "DELETE /api/v1/bookfile/51".to_owned(),
            r#"POST /api/v1/command {"bookIds":[5],"name":"BookSearch"}"#.to_owned(),
        ]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn whisparr_v3_repairs_like_radarr() {
    let (calls, job) = repair_through(Profile::Whisparr).await;
    assert_eq!(
        calls,
        [
            "GET /api/v3/system/status".to_owned(),
            format!("GET /api/v3/history?downloadId={job}&eventType=3&pageSize=1000"),
            "GET /api/v3/movie/3".to_owned(),
            "GET /api/v3/queue/details?movieId=3".to_owned(),
            format!("GET /api/v3/history?downloadId={job}&eventType=1&pageSize=1"),
            "POST /api/v3/history/failed/12 {}".to_owned(),
            "DELETE /api/v3/moviefile/7".to_owned(),
            r#"POST /api/v3/command {"movieIds":[3],"name":"MoviesSearch"}"#.to_owned(),
        ]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_an_arr_owns_but_cannot_repair_is_kept() {
    let (articles, len) = mkv("s");
    let server = LoopbackServer::start(articles.clone()).await.unwrap();
    let (db, item, job) = import(&server, &articles, len).await;
    let sportarr = uuid::Uuid::from_u128(1);
    db.record_owner(sportarr, item.id, None, "/sports/a.mkv", Some(job))
        .await
        .unwrap();
    // Nothing listens; any call would leave the file waiting on a retry.
    let (_tx, arr) = watch::channel(vec![Arr {
        id: sportarr,
        name: "sportarr".to_owned(),
        profile: Profile::Sportarr,
        url: "http://127.0.0.1:9".to_owned(),
        api_key: "k".to_owned(),
    }]);
    let (_settings_tx, settings) = watch::channel(Settings::default());
    let health = Health::new(db.clone(), client(&server), arr, settings).unwrap();

    assert!(health.request_repair(item.id).await.unwrap());
    assert!(health.step().await.unwrap());
    let (_, status) = db.health(item.id).await.unwrap().unwrap();
    assert_eq!(status.state, HealthState::ActionNeeded);
    assert!(db.item(item.id).await.unwrap().is_some());
}

/// Two entries of one Scryer: the new one, and the old one that saved it as Radarr.
fn scryer_entries(old: uuid::Uuid, new: uuid::Uuid) -> [Arr; 2] {
    // Nothing listens; any call would leave the file waiting on a retry.
    let entry = |id, profile, url: &str| Arr {
        id,
        name: "scryer".to_owned(),
        profile,
        url: url.to_owned(),
        api_key: "placeholder-key".to_owned(),
    };
    [
        entry(new, Profile::Scryer, "http://127.0.0.1:9"),
        entry(old, Profile::Radarr, "http://127.0.0.1:9/compat/radarr"),
    ]
}

/// Someone who moved to Scryer: the download is still recorded for the old entry, in a
/// category Scryer does not use. It stays while both entries exist and after the move.
#[tokio::test(flavor = "multi_thread")]
async fn a_linked_file_is_kept_during_and_after_a_move_to_scryer() {
    for entries in [2, 1] {
        let (articles, len) = mkv("r");
        let server = LoopbackServer::start(articles.clone()).await.unwrap();
        let (db, item, job) = import(&server, &articles, len).await;
        let (old, scryer) = (uuid::Uuid::from_u128(1), uuid::Uuid::from_u128(2));
        db.record_owner(old, item.id, Some(7), "/tv/a.mkv", Some(job))
            .await
            .unwrap();
        let owns = db
            .record_link_owner(scryer, &item, Some(8), "/media/a.mkv", None)
            .await
            .unwrap();
        assert!(!owns, "the old entry keeps the download");
        let (_tx, arr) = watch::channel(scryer_entries(old, scryer)[..entries].to_vec());
        let (_settings_tx, settings) = watch::channel(Settings::default());
        let health = Health::new(db.clone(), client(&server), arr, settings)
            .unwrap()
            .with_category_owner(|_, _| CategoryMatch::Other);

        assert!(health.request_repair(item.id).await.unwrap());
        assert!(health.step().await.unwrap());
        let (_, status) = db.health(item.id).await.unwrap().unwrap();
        assert_eq!(
            (status.state, status.repair_attempts),
            (HealthState::ActionNeeded, 0),
            "{entries} entries"
        );
        assert!(db.item(item.id).await.unwrap().is_some());
    }
}

/// A library scan can record a link while health still waits for another Arr to answer. The
/// link can also be an old one of the Arr that answers, from when its entry was a Sportarr.
#[tokio::test(flavor = "multi_thread")]
async fn a_link_recorded_during_the_owner_lookup_keeps_the_file() {
    let (sonarr, scryer) = (uuid::Uuid::nil(), uuid::Uuid::from_u128(2));
    for (claimant, then) in [
        (scryer, (HealthState::ActionNeeded, 0)),
        (sonarr, (HealthState::Repairing, 1)),
    ] {
        let (articles, len) = mkv("l");
        let server = LoopbackServer::start(articles.clone()).await.unwrap();
        let (db, item, job) = import(&server, &articles, len).await;
        db.record_owner(uuid::Uuid::max(), item.id, Some(7), "/tv/a.mkv", Some(job))
            .await
            .unwrap();
        let (claim, claimed) = (db.clone(), item.clone());
        let router = axum::Router::new().fallback(move || {
            let (db, item) = (claim.clone(), claimed.clone());
            async move {
                db.record_link_owner(claimant, &item, Some(8), "/media/a.mkv", None)
                    .await
                    .unwrap();
                Json(json!({ "records": [] }))
            }
        });
        let mut entries = serve_arr(router).await.borrow().clone();
        assert_eq!(entries[0].id, sonarr);
        entries.extend(
            scryer_entries(uuid::Uuid::nil(), scryer)
                .into_iter()
                .take(1),
        );
        let (_tx, arr) = watch::channel(entries);
        let (_settings_tx, settings) = watch::channel(Settings::default());
        let health = Health::new(db.clone(), client(&server), arr, settings)
            .unwrap()
            .with_category_owner(|_, _| CategoryMatch::Other);

        assert!(health.request_repair(item.id).await.unwrap());
        for expected in [(HealthState::Repairing, 0), then] {
            assert!(health.step().await.unwrap());
            let (_, status) = db.health(item.id).await.unwrap().expect("the file stays");
            assert_eq!((status.state, status.repair_attempts), expected);
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_co_owner_that_cannot_repair_does_not_stop_one_that_can() {
    let (articles, len) = mkv("m");
    let server = LoopbackServer::start(articles.clone()).await.unwrap();
    let (db, item, job) = import(&server, &articles, len).await;
    let sportarr = uuid::Uuid::from_u128(1);
    db.record_owner(sportarr, item.id, None, "/sports/a.mkv", Some(job))
        .await
        .unwrap();
    db.record_owner(
        uuid::Uuid::nil(),
        item.id,
        Some(7),
        "/tv/Show/S01E01.strm",
        Some(job),
    )
    .await
    .unwrap();
    let (log, sonarr) = fake_sonarr().await;
    let mut instances = vec![Arr {
        id: sportarr,
        name: "sportarr".to_owned(),
        profile: Profile::Sportarr,
        url: "http://127.0.0.1:9".to_owned(),
        api_key: "k".to_owned(),
    }];
    instances.extend(sonarr.borrow().iter().cloned());
    let (_tx, arr) = watch::channel(instances);
    let (_settings_tx, settings) = watch::channel(Settings::default());
    let health = Health::new(db.clone(), client(&server), arr, settings)
        .unwrap()
        .with_arr_wait(Duration::ZERO);

    assert!(health.request_repair(item.id).await.unwrap());
    assert!(health.step().await.unwrap());
    let (_, status) = db.health(item.id).await.unwrap().unwrap();
    assert_eq!(status.state, HealthState::Hidden);
    let calls = log.0.lock().unwrap().clone();
    assert!(
        calls.iter().any(|c| c == "DELETE /api/v3/episodefile/7"),
        "{calls:?}"
    );
    assert!(
        calls.iter().any(|c| c == "POST /api/v3/command"),
        "{calls:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_repair_resumes_the_arr_search_it_stopped_waiting_for() {
    resumed_repair(true, false, false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_resumed_repair_without_a_grab_deletes_and_searches() {
    resumed_repair(false, false, false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_restart_does_not_blocklist_a_repair_again() {
    resumed_repair(true, true, false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_restart_during_the_wait_does_not_blocklist_again() {
    resumed_repair(true, true, true).await;
}

/// A Sonarr whose search for the season runs on: phase 0 runs, phase 1 fails, phase 2 ends
/// with no grab or one failed and one pending, phase 3 ends with no grab.
async fn slow(
    State((log, phase, grabbed)): State<(Log, Arc<AtomicU8>, bool)>,
    req: Request,
) -> Result<Json<Value>, axum::http::StatusCode> {
    let call = format!("{} {}", req.method(), req.uri());
    if call == "POST /api/v3/command" {
        let body = axum::body::to_bytes(req.into_body(), 1 << 16)
            .await
            .unwrap();
        let command: Value = serde_json::from_slice(&body).unwrap();
        log.0.lock().unwrap().push(format!("{call} {command}"));
        return Ok(Json(json!({})));
    }
    let phase = phase.load(Ordering::Relaxed);
    let answer = match call.as_str() {
        "GET /api/v3/command" if phase == 1 => {
            log.0.lock().unwrap().push(format!("{call} 503"));
            return Err(axum::http::StatusCode::SERVICE_UNAVAILABLE);
        }
        "GET /api/v3/command" => {
            let status = if phase == 0 { "started" } else { "completed" };
            json!([{ "id": 1, "name": "SeasonSearch", "status": status,
                     "body": { "seriesId": 9, "seasonNumber": 1 } }])
        }
        "GET /api/v3/episode/5" => {
            json!({ "episodeFileId": 7, "seriesId": 9, "seasonNumber": 1 })
        }
        c if c.contains("eventType=3") => {
            let records = [5, 6].map(|episode| json!({
                "id": 20 + episode, "episodeId": episode,
                "data": { "droppedPath": "/data/strm/tv/job/job.strm", "importedPath": "/tv/Show/a.strm" },
            }));
            json!({ "records": records })
        }
        c if c.ends_with("&episodeId=5") && phase == 2 && grabbed => {
            json!({ "records": [{ "id": 31, "downloadId": "failed", "data": {} }] })
        }
        c if c.ends_with("&episodeId=6") && phase == 2 && grabbed => {
            json!({ "records": [{ "id": 30, "downloadId": "pending", "data": {} }] })
        }
        "GET /api/v3/history?downloadId=failed&eventType=4&pageSize=1" => {
            json!({ "records": [{ "id": 32, "downloadId": "failed", "data": {} }] })
        }
        "GET /api/v3/history?downloadId=pending&eventType=4&pageSize=1" => {
            json!({ "records": [] })
        }
        _ => return Ok(sonarr(State(log), req).await),
    };
    log.0.lock().unwrap().push(call);
    Ok(Json(answer))
}

/// With `restart`, every step runs on a fresh [`Health`] over the same database. With
/// `crash`, a first step is stopped while it waits for the Arr's search, as a restart
/// would stop it.
async fn resumed_repair(grabbed: bool, restart: bool, crash: bool) {
    let (articles, len) = mkv("r");
    let server = LoopbackServer::start(articles.clone()).await.unwrap();
    let (db, item, job) = import(&server, &articles, len).await;
    db.record_owner(
        uuid::Uuid::nil(),
        item.id,
        Some(7),
        "/tv/Show/S01E01.strm",
        Some(job),
    )
    .await
    .unwrap();
    let log: Log = Arc::default();
    let phase: Arc<AtomicU8> = Arc::default();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let app = axum::Router::new().fallback(slow).with_state((
        Arc::clone(&log),
        Arc::clone(&phase),
        grabbed,
    ));
    tokio::spawn(async move { axum::serve(listener, app).await });
    let (_arr_tx, arr) = watch::channel(vec![Arr {
        id: uuid::Uuid::nil(),
        name: "sonarr".to_owned(),
        profile: Profile::Sonarr,
        url,
        api_key: "k".to_owned(),
    }]);
    let (_settings_tx, settings) = watch::channel(Settings::default());
    let start_with = |wait| {
        Health::new(db.clone(), client(&server), arr.clone(), settings.clone())
            .unwrap()
            .with_arr_wait(wait)
    };
    let start = || start_with(Duration::from_secs(1));
    let mut health = start();

    // The running search spends an attempt; the unavailable command list does not.
    let count = |f: fn(&str) -> bool| log.0.lock().unwrap().iter().filter(|c| f(c)).count();
    let blocklist = |c: &str| c.starts_with("POST /api/v3/history/failed/");
    let poll = |c: &str| c == "GET /api/v3/command";
    let failed = |c: &str| c.ends_with(" 503");
    assert!(health.request_repair(item.id).await.unwrap());
    if crash {
        let waiting = start_with(Duration::from_secs(60));
        let step = tokio::spawn(async move { waiting.step().await });
        tokio::time::timeout(Duration::from_secs(15), async {
            while count(blocklist) == 0 || count(poll) == 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the step blocklisted and waits for the Arr's search");
        step.abort();
        assert!(step.await.unwrap_err().is_cancelled());
        let (_, status) = db.health(item.id).await.unwrap().unwrap();
        assert!(
            status.blocklisted.is_some(),
            "the blocklist is stored before the wait"
        );
        // Straight to the Arr's grab: more steps would hit the shared search limit.
        phase.store(2, Ordering::Relaxed);
    }
    let phases = if crash { 0 } else { 2 };
    for next in 1..=phases {
        if restart {
            health = start();
        }
        assert!(health.step().await.unwrap());
        let (_, mut status) = db.health(item.id).await.unwrap().unwrap();
        assert_eq!(
            (status.state, status.repair_attempts),
            (HealthState::Repairing, 1)
        );
        if next == 1 {
            assert!(count(poll) > 0, "phase 0 polled the command list");
        }
        assert_eq!(
            (count(blocklist), count(failed)),
            (1, usize::from(next - 1))
        );
        status.next_check = Some(0);
        db.set_health(item.id, &status, Recheck::None)
            .await
            .unwrap();
        phase.store(next, Ordering::Relaxed);
    }

    let polled = count(poll);
    if restart {
        health = start();
    }
    assert!(health.step().await.unwrap());
    assert_eq!(count(poll), polled + 1);
    let (_, status) = db.health(item.id).await.unwrap().unwrap();
    assert_eq!(status.state, HealthState::Hidden);
    assert_eq!(
        status.blocklisted, None,
        "the replacement request ends the wait"
    );
    let calls = log.0.lock().unwrap().clone();
    assert_eq!(count(blocklist), 1, "{calls:?}");
    assert_eq!(
        count(|call| call == "DELETE /api/v3/episodefile/7"),
        usize::from(!grabbed),
        "{calls:?}"
    );
    assert_eq!(
        count(|call| call.starts_with("POST /api/v3/command ")),
        usize::from(!grabbed),
        "{calls:?}"
    );
    if !grabbed {
        let command = json!({ "name": "EpisodeSearch", "episodeIds": [5, 6] });
        assert!(
            calls.contains(&format!("POST /api/v3/command {command}")),
            "{calls:?}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reset_before_a_failed_owner_lookup_does_not_restore_the_blocklist_marker() {
    reset_during_the_owner_lookup(End::Lookup).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reset_before_a_denied_search_does_not_restore_the_blocklist_marker() {
    reset_during_the_owner_lookup(End::Limit).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reset_before_a_failed_arr_wait_does_not_restore_the_blocklist_marker() {
    reset_during_the_owner_lookup(End::Wait).await;
}

/// How the step that was reset ends: its owner lookup fails, the search limit is reached,
/// or the Arr is unavailable while the step waits for its search.
#[derive(Clone, Copy, PartialEq)]
enum End {
    Lookup,
    Limit,
    Wait,
}

/// An eviction while the repair looks up its owner clears the marker. The repair read its
/// status before that, and its last write must not bring the marker back.
async fn reset_during_the_owner_lookup(end: End) {
    /// Once `armed`, the next call reports that it `arrived` and waits for `release`; it
    /// then fails with `fail`.
    #[derive(Default)]
    struct Gate {
        armed: AtomicBool,
        arrived: Notify,
        release: Notify,
        fail: AtomicBool,
    }

    /// [`slow`] behind the gate.
    async fn held(
        State((log, phase, gate)): State<(Log, Arc<AtomicU8>, Arc<Gate>)>,
        req: Request,
    ) -> Result<Json<Value>, axum::http::StatusCode> {
        if gate.armed.swap(false, Ordering::Relaxed) {
            gate.arrived.notify_one();
            gate.release.notified().await;
            if gate.fail.load(Ordering::Relaxed) {
                return Err(axum::http::StatusCode::SERVICE_UNAVAILABLE);
            }
        }
        slow(State((log, phase, true)), req).await
    }

    let (articles, len) = mkv("reset");
    let server = LoopbackServer::start(articles.clone()).await.unwrap();
    let (db, item, job) = import(&server, &articles, len).await;
    db.record_owner(
        uuid::Uuid::nil(),
        item.id,
        Some(7),
        "/tv/Show/S01E01.strm",
        Some(job),
    )
    .await
    .unwrap();
    let log: Log = Arc::default();
    let phase: Arc<AtomicU8> = Arc::default();
    let gate: Arc<Gate> = Arc::default();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let app = axum::Router::new().fallback(held).with_state((
        Arc::clone(&log),
        Arc::clone(&phase),
        Arc::clone(&gate),
    ));
    tokio::spawn(async move { axum::serve(listener, app).await });
    let (_arr_tx, arr) = watch::channel(vec![Arr {
        id: uuid::Uuid::nil(),
        name: "sonarr".to_owned(),
        profile: Profile::Sonarr,
        url,
        api_key: "k".to_owned(),
    }]);
    let (_settings_tx, settings) = watch::channel(Settings::default());
    let health = Health::new(db.clone(), client(&server), arr, settings)
        .unwrap()
        .with_arr_wait(Duration::from_secs(1));
    let count = |f: fn(&str) -> bool| log.0.lock().unwrap().iter().filter(|c| f(c)).count();
    let blocklist = |c: &str| c.starts_with("POST /api/v3/history/failed/");
    let failed = |c: &str| c.ends_with(" 503");

    // The first step blocklists, stores the marker and stops waiting for the running search.
    assert!(health.request_repair(item.id).await.unwrap());
    assert!(health.step().await.unwrap());
    let (_, mut status) = db.health(item.id).await.unwrap().unwrap();
    assert!(status.blocklisted.is_some(), "the blocklist is stored");
    status.next_check = Some(0);
    db.set_health(item.id, &status, Recheck::None)
        .await
        .unwrap();
    if end == End::Limit {
        let now = infinidysk_db::now_ms();
        while db
            .reserve_searches(uuid::Uuid::nil(), "episode", &[5], now)
            .await
            .unwrap()
        {}
    }

    // The next step has read that status when its owner lookup makes the first Arr call.
    // At the limit the search ended without a grab, so the step needs the delete and
    // search the limit denies; otherwise the Arr fails while it waits.
    phase.store(if end == End::Limit { 3 } else { 1 }, Ordering::Relaxed);
    gate.fail.store(end == End::Lookup, Ordering::Relaxed);
    gate.armed.store(true, Ordering::Relaxed);
    let step = tokio::spawn(async move { health.step().await });
    tokio::time::timeout(Duration::from_secs(15), gate.arrived.notified())
        .await
        .expect("the step looks up its owner");
    let source = db
        .repair_source(infinidysk_db::repair::Owner::Item(item.id))
        .await
        .unwrap()
        .unwrap();
    let patch = patch(&articles, len);
    assert!(
        db.publish_patches((), &source, std::slice::from_ref(&patch))
            .await
            .unwrap()
    );
    assert_eq!(db.evict_patch(patch.id).await.unwrap().len(), 1);
    let (_, reset) = db.health(item.id).await.unwrap().unwrap();
    assert_eq!(
        (reset.blocklisted, reset.next_check),
        (None, Some(0)),
        "the eviction clears the marker"
    );

    gate.release.notify_one();
    assert!(step.await.unwrap().unwrap());
    let calls = log.0.lock().unwrap().clone();
    let waited = usize::from(end == End::Wait);
    assert_eq!((count(blocklist), count(failed)), (1, waited), "{calls:?}");
    let (_, status) = db.health(item.id).await.unwrap().unwrap();
    assert!(
        status.next_check.is_some_and(|due| due > 0),
        "the step ended with a write of the status it read"
    );
    assert_eq!(
        status.blocklisted, None,
        "a write after the reset does not bring the marker back"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_hidden_file_is_searched_again_when_its_replacement_fails() {
    failed_replacement(Scenario::Plain).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_hidden_file_waits_while_another_replacement_is_queued() {
    failed_replacement(Scenario::Requeued).await;
}

/// The Arr queued the replacement by itself, so hiding charged nothing; when it fails
/// after other repairs filled the limit, the file stays hidden until its wait expires.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_replacement_we_did_not_ask_for_is_not_searched_again_past_the_limit() {
    failed_replacement(Scenario::UnchargedAtLimit).await;
}

/// Other repairs filled the limit before this one, and the Arr queued a replacement by
/// itself: the file hides while it arrives, and nothing is asked of the Arr.
#[tokio::test(flavor = "multi_thread")]
async fn a_full_limit_still_hides_a_file_whose_replacement_is_queued() {
    failed_replacement(Scenario::FullAtStart(Limit::Replacements)).await;
}

/// Other repairs used the episode's searches, and the Arr queued a replacement by itself:
/// the file hides while it arrives, and nothing is asked of the Arr.
#[tokio::test(flavor = "multi_thread")]
async fn a_full_search_limit_still_hides_a_file_whose_replacement_is_queued() {
    failed_replacement(Scenario::FullAtStart(Limit::Searches)).await;
}

/// By the time its replacement fails, the file also covers episode 6, which other repairs
/// brought to the limit: deleting it would replace episode 6 past the limit, so nothing is
/// deleted or searched.
#[tokio::test(flavor = "multi_thread")]
async fn searching_again_checks_the_limit_of_media_the_file_now_covers() {
    failed_replacement(Scenario::Grows).await;
}

/// The Arr queued a replacement by itself, which failed. The fallback delete and search
/// starts before its first call, so the import of the fallback's download that arrives
/// while the call is still in flight links to the file.
#[tokio::test(flavor = "multi_thread")]
async fn an_import_during_the_fallback_call_links_its_file() {
    failed_replacement(Scenario::InFlight).await;
}

/// The fallback's delete goes through and its search fails. Its next step searches on
/// the same attempt, with no second delete, though the limit is full by then.
#[tokio::test(flavor = "multi_thread")]
async fn a_fallback_whose_search_failed_searches_on_its_own_attempt() {
    failed_replacement(Scenario::SearchFails {
        expired: false,
        read_fails: false,
        exhausted: false,
    })
    .await;
}

/// As above, for a file whose budget is spent and whose wait ran out. Giving up then
/// would leave the Arr without the file and without a search, so the file stays hidden
/// and the next look searches.
#[tokio::test(flavor = "multi_thread")]
async fn a_fallback_whose_search_failed_outlasts_the_wait_and_the_budget() {
    failed_replacement(Scenario::SearchFails {
        expired: false,
        read_fails: false,
        exhausted: true,
    })
    .await;
}

/// As above, with the Arr still down when the wait ran out, so the next repair finishes
/// the fallback instead of starting a replacement the limit refuses.
#[tokio::test(flavor = "multi_thread")]
async fn a_repair_finishes_a_fallback_whose_search_failed() {
    failed_replacement(Scenario::SearchFails {
        expired: true,
        read_fails: false,
        exhausted: false,
    })
    .await;
}

/// As above, with the Arr's reads failing on the first try to finish the fallback. The
/// reads come before the charge, so the failed try spends none of the episode's searches
/// and the next one still searches with the last.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_read_while_finishing_a_fallback_spends_no_search() {
    failed_replacement(Scenario::SearchFails {
        expired: true,
        read_fails: true,
        exhausted: false,
    })
    .await;
}

/// The file's budget is spent and its wait ran out when the Arr cannot say whether the
/// replacement failed. The repair does not end on a read that failed: the file stays
/// hidden, and the next look finds the failed replacement and searches again.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_read_at_the_end_of_the_wait_does_not_end_the_repair() {
    failed_replacement(Scenario::ReadFails).await;
}

/// The Arr's own search grabbed a known download after the blocklist: only a file from
/// that download replaces the file, even one another download brought during the wait.
#[tokio::test(flavor = "multi_thread")]
async fn a_grab_seen_after_the_blocklist_links_only_its_own_file() {
    failed_replacement(Scenario::Grabbed).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_same_download_after_playback_keeps_its_charge_and_fallback() {
    for spent in [1, 2] {
        failed_replacement(Scenario::Playback {
            spent,
            same: true,
            failed: false,
        })
        .await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_different_download_after_playback_cannot_use_the_previous_charge() {
    for spent in [1, 2] {
        failed_replacement(Scenario::Playback {
            spent,
            same: false,
            failed: false,
        })
        .await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_download_after_playback_searches_again_on_its_attempt() {
    for spent in [1, 2] {
        failed_replacement(Scenario::Playback {
            spent,
            same: true,
            failed: true,
        })
        .await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_clean_check_after_playback_ends_the_replacement_wait() {
    failed_replacement(Scenario::PlaybackPassed).await;
}

/// A limit that is full before a repair starts.
#[derive(Clone, Copy)]
enum Limit {
    Replacements,
    Searches,
}

/// Fills the replacement limit of `episode` with attempts of other files.
async fn fill_limit(db: &Db, episode: i64) {
    fill_remaining(db, episode, 0).await;
}

async fn fill_remaining(db: &Db, episode: i64, used: usize) {
    let now = infinidysk_db::now_ms();
    for _ in used..infinidysk_db::replacements::REPLACEMENT_LIMIT {
        let admission = db
            .begin_replacement(
                ItemId::new(),
                "/p",
                uuid::Uuid::nil(),
                "episode",
                &[episode],
                false,
                now,
            )
            .await
            .unwrap();
        let infinidysk_db::replacements::Admission::Allowed { attempt, .. } = admission else {
            panic!("capped too early");
        };
        db.requested_replacement(attempt, now).await.unwrap();
    }
}

/// What a [`failed_replacement`] run sets up.
#[derive(Clone, Copy)]
enum Scenario {
    /// Playback supersedes the repair while the Arr acts on its blocklist.
    /// With `failed`, the accepted download failed and left the queue before the repair.
    Playback {
        spent: i16,
        same: bool,
        failed: bool,
    },
    PlaybackPassed,
    /// The repair blocklists, and the grab it brings fails.
    Plain,
    /// As `Plain`, and the Arr queues another replacement once the first fails.
    Requeued,
    /// The Arr queued a replacement by itself, and the limit is full when it fails.
    UnchargedAtLimit,
    /// As `UnchargedAtLimit`, with `Limit` full before the repair starts.
    FullAtStart(Limit),
    /// As `Plain`; the file also covers episode 6, at its limit, when the grab fails.
    Grows,
    /// The Arr queued a replacement by itself, which fails; the fallback's import arrives
    /// during its delete.
    InFlight,
    /// As `Plain`; the fallback's delete goes through, its search fails once, and the
    /// limit fills. With `expired`, the file's wait ran out before the next step. With
    /// `read_fails`, the Arr's reads fail on the first try to finish the fallback. With
    /// `exhausted`, the file's budget is spent and its wait ran out before the fallback.
    SearchFails {
        expired: bool,
        read_fails: bool,
        exhausted: bool,
    },
    /// As `Plain`, ending once the file hides with the grab the blocklist brought. Another
    /// download's file is imported during the wait.
    Grabbed,
    /// As `Plain`, for a file whose budget is spent and whose wait ran out; the Arr's
    /// commands cannot be read on the first look after the grab failed.
    ReadFails,
}

/// The fake Arr of [`failed_replacement`].
#[derive(Clone)]
struct FakeArr {
    playback: Option<(Db, ItemId, infinidysk_core::PatchId)>,
    log: Log,
    phase: Arc<AtomicU8>,
    queued: bool,
    grabbed_at: String,
    grows: bool,
    /// Imports the fallback's file during the delete.
    in_flight: Option<Db>,
    /// Keeps the episode without a file once it is deleted, and fails the next search.
    search_fails: Option<(Arc<AtomicBool>, Arc<AtomicBool>)>,
    /// Fails the next read of the Arr's commands while set.
    read_fails: Arc<AtomicBool>,
    /// Imports another download's file during the blocklist's wait.
    during_wait: Option<Db>,
}

async fn failed_replacement(scenario: Scenario) {
    // Phase 0 is before the blocklist, phase 1 has the replacement grabbed, phase 2 failed.
    async fn arr(State(fake): State<FakeArr>, req: Request) -> axum::response::Response {
        use axum::response::IntoResponse as _;
        let FakeArr {
            playback,
            log,
            phase,
            queued,
            grabbed_at,
            grows,
            in_flight,
            search_fails,
            read_fails,
            during_wait,
        } = fake;
        let call = format!("{} {}", req.method(), req.uri());
        if call == "GET /api/v3/command" && read_fails.swap(false, Ordering::Relaxed) {
            log.0.lock().unwrap().push(format!("503 {call}"));
            return axum::http::StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
        // Another download brings a file for the episode while the repair waits for the
        // grab its blocklist starts.
        if let Some(db) = during_wait.filter(|_| call.starts_with("POST /api/v3/history/failed/")) {
            let content = db.item(ItemId::CONTENT).await.unwrap().unwrap();
            let other =
                Item::child(&content, "other.mkv", infinidysk_core::ItemKind::Directory).unwrap();
            db.insert(std::slice::from_ref(&other), &[]).await.unwrap();
            infinidysk_health::replacement_imported(
                &db,
                uuid::Uuid::nil(),
                "episode",
                &[5],
                other.id,
                "other",
            )
            .await
            .unwrap();
        }
        if let Some((deleted, fail)) = search_fails {
            if call == "DELETE /api/v3/episodefile/7" {
                deleted.store(true, Ordering::Relaxed);
                log.0.lock().unwrap().push(call);
                return Json(json!({})).into_response();
            }
            if call == "GET /api/v3/episode/5" && deleted.load(Ordering::Relaxed) {
                return Json(json!({ "episodeFileId": 0 })).into_response();
            }
            if call == "POST /api/v3/command" && fail.swap(false, Ordering::Relaxed) {
                log.0.lock().unwrap().push(format!("503 {call}"));
                return axum::http::StatusCode::SERVICE_UNAVAILABLE.into_response();
            }
        }
        // The fallback's download is imported before the delete's reply returns.
        if let Some(db) = in_flight.filter(|_| call == "DELETE /api/v3/episodefile/7") {
            let content = db.item(ItemId::CONTENT).await.unwrap().unwrap();
            let mut successor = Item::child(
                &content,
                "fallback.mkv",
                infinidysk_core::ItemKind::Directory,
            )
            .unwrap();
            // The loopback call can fit in one clock tick. An import without
            // a known download must be strictly newer than the fallback.
            successor.created_at += 1;
            db.insert(std::slice::from_ref(&successor), &[])
                .await
                .unwrap();
            infinidysk_health::replacement_imported(
                &db,
                uuid::Uuid::nil(),
                "episode",
                &[5],
                successor.id,
                "fallback",
            )
            .await
            .unwrap();
        }
        if call == "POST /api/v3/command" {
            let body = axum::body::to_bytes(req.into_body(), 1 << 16)
                .await
                .unwrap();
            let command: Value = serde_json::from_slice(&body).unwrap();
            log.0.lock().unwrap().push(format!("{call} {command}"));
            return Json(json!({})).into_response();
        }
        if call.starts_with("POST /api/v3/history/failed/") {
            if let Some((db, id, patch)) = playback {
                assert_eq!(db.evict_patch(patch).await.unwrap().len(), 1);
                assert!(db.report_playback(id, None).await.unwrap());
            }
            phase.store(1, Ordering::Relaxed);
        }
        let phase = phase.load(Ordering::Relaxed);
        let answer = match call.as_str() {
            "GET /api/v3/command" => json!([]),
            c if grows && phase == 2 && c.contains("eventType=3") => json!({ "records": [
                { "id": 21, "episodeId": 5, "data": {
                    "droppedPath": "/data/strm/tv/job/job.strm", "importedPath": "/tv/Show/a.strm",
                }},
                { "id": 22, "episodeId": 6, "data": {
                    "droppedPath": "/data/strm/tv/job/job.strm", "importedPath": "/tv/Show/a.strm",
                }},
            ]}),
            c if c.ends_with("&episodeId=5") && phase > 0 => json!({ "records": [{
                "id": 40, "downloadId": "new", "date": grabbed_at, "data": {},
            }]}),
            "GET /api/v3/history?downloadId=new&eventType=4&pageSize=1" if phase == 2 => {
                json!({ "records": [{ "id": 41, "downloadId": "new", "data": {} }] })
            }
            "GET /api/v3/history?downloadId=new&eventType=4&pageSize=1" => json!({ "records": [] }),
            c if c.starts_with("GET /api/v3/queue/details") && phase == 4 => {
                json!([{ "downloadId": "NEW" }])
            }
            c if c.starts_with("GET /api/v3/queue/details")
                && ((phase == 2 && queued) || phase == 3) =>
            {
                json!([{ "downloadId": "other" }])
            }
            _ => return sonarr(State(log), req).await.into_response(),
        };
        log.0.lock().unwrap().push(call);
        Json(answer).into_response()
    }

    let queued = matches!(scenario, Scenario::Requeued);
    let (search_fails, read_fails, exhausted) = match scenario {
        Scenario::SearchFails {
            expired,
            read_fails,
            exhausted,
        } => (Some(expired), read_fails, exhausted),
        _ => (None, false, false),
    };
    let fail_read = Arc::new(AtomicBool::new(false));
    let deleted = Arc::new(AtomicBool::new(false));
    let fail_search = Arc::new(AtomicBool::new(false));
    let uncharged_at_limit = matches!(
        scenario,
        Scenario::UnchargedAtLimit | Scenario::FullAtStart(_)
    );
    let full_at_start = match scenario {
        Scenario::FullAtStart(limit) => Some(limit),
        _ => None,
    };
    let grows = matches!(scenario, Scenario::Grows);
    let in_flight = matches!(scenario, Scenario::InFlight);

    let (articles, len) = mkv("h");
    let server = LoopbackServer::start(articles.clone()).await.unwrap();
    let (db, item, job) = import(&server, &articles, len).await;
    db.record_owner(
        uuid::Uuid::nil(),
        item.id,
        Some(7),
        "/tv/Show/S01E01.strm",
        Some(job),
    )
    .await
    .unwrap();
    let log: Log = Arc::default();
    // Phase 3 starts with a replacement the Arr already queued on its own.
    let phase = Arc::new(AtomicU8::new(if uncharged_at_limit || in_flight {
        3
    } else {
        0
    }));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let grabbed_at = jiff::Timestamp::now().to_string();
    let playback = if matches!(
        scenario,
        Scenario::Playback { .. } | Scenario::PlaybackPassed
    ) {
        let patch = patch(&articles, len);
        let source = db
            .repair_source(infinidysk_db::repair::Owner::Item(item.id))
            .await
            .unwrap()
            .unwrap();
        assert!(
            db.publish_patches((), &source, std::slice::from_ref(&patch))
                .await
                .unwrap()
        );
        Some((db.clone(), item.id, patch.id))
    } else {
        None
    };
    let app = axum::Router::new().fallback(arr).with_state(FakeArr {
        playback,
        log: Arc::clone(&log),
        phase: Arc::clone(&phase),
        queued,
        grabbed_at,
        grows,
        in_flight: in_flight.then(|| db.clone()),
        search_fails: search_fails.map(|_| (Arc::clone(&deleted), Arc::clone(&fail_search))),
        read_fails: Arc::clone(&fail_read),
        during_wait: matches!(scenario, Scenario::Grabbed).then(|| db.clone()),
    });
    tokio::spawn(async move { axum::serve(listener, app).await });
    let (_arr_tx, arr) = watch::channel(vec![Arr {
        id: uuid::Uuid::nil(),
        name: "sonarr".to_owned(),
        profile: Profile::Sonarr,
        url,
        api_key: "k".to_owned(),
    }]);
    let (_settings_tx, settings) = watch::channel(Settings::default());
    let server = if matches!(scenario, Scenario::Playback { .. }) {
        let mut gone = articles;
        gone.remove(1);
        LoopbackServer::start(gone).await.unwrap()
    } else {
        server
    };
    let history = Arc::clone(&log);
    let hold = Arc::new(AtomicBool::new(false));
    let playing = Arc::clone(&hold);
    let pause_after_delete = search_fails == Some(false) && !exhausted;
    let health = Health::new(db.clone(), client(&server), arr, settings)
        .unwrap()
        .with_repair_delay(move |_, _| {
            (playing.load(Ordering::Relaxed)
                && if pause_after_delete {
                    deleted.load(Ordering::Relaxed)
                } else {
                    history
                        .0
                        .lock()
                        .unwrap()
                        .iter()
                        .any(|call| call.contains("eventType=4"))
                })
            .then_some(Duration::from_mins(1))
        })
        .with_arr_wait(Duration::from_secs(1));

    let count = |f: &dyn Fn(&str) -> bool| log.0.lock().unwrap().iter().filter(|c| f(c)).count();
    let blocklist = |c: &str| c.starts_with("POST /api/v3/history/failed/");
    let delete = |c: &str| c == "DELETE /api/v3/episodefile/7";
    let search = |c: &str| c.starts_with("POST /api/v3/command ");
    let reconcile = || async {
        let (_, mut status) = db.health(item.id).await.unwrap().unwrap();
        status.next_check = Some(0);
        db.set_health(item.id, &status, Recheck::None)
            .await
            .unwrap();
        assert!(health.step().await.unwrap());
        db.health(item.id).await.unwrap().unwrap().1
    };

    match full_at_start {
        Some(Limit::Replacements) => fill_limit(&db, 5).await,
        Some(Limit::Searches) => {
            let now = infinidysk_db::now_ms();
            while db
                .reserve_searches(uuid::Uuid::nil(), "episode", &[5], now)
                .await
                .unwrap()
            {}
        }
        None => {}
    }
    // Start an automatic repair with no manual grant past the limit.
    let (_, mut status) = db.health(item.id).await.unwrap().unwrap();
    if let Scenario::Playback { spent, .. } = scenario {
        status.repair_attempts = spent;
    }
    status.state = HealthState::Repairing;
    status.next_check = Some(0);
    db.set_health(item.id, &status, Recheck::None)
        .await
        .unwrap();
    assert!(health.step().await.unwrap());
    let hidden = db.health(item.id).await.unwrap().unwrap().1;
    if matches!(scenario, Scenario::PlaybackPassed) {
        assert!(hidden.hidden_until.is_some());
        assert!(health.step().await.unwrap());
        let (_, checked) = db.health(item.id).await.unwrap().unwrap();
        assert_eq!(checked.state, HealthState::Healthy);
        assert_eq!((checked.repair_attempts, checked.hidden_until), (0, None));
        return;
    }
    if let Scenario::Playback {
        spent,
        same,
        failed,
    } = scenario
    {
        assert_eq!(
            (hidden.state, hidden.recheck),
            (HealthState::Unchecked, Recheck::Playback)
        );
        assert_eq!(hidden.repair_attempts, spent + 1);
        let attempt = || db.hiding_replacement(item.id, uuid::Uuid::nil(), 0);
        let original = attempt().await.unwrap().unwrap();
        fill_remaining(&db, 5, 1).await;
        // Confirm the damage after the first miss interval.
        health.report(item.id, &[1], &[]).await.unwrap();
        let (_, mut reported) = db.health(item.id).await.unwrap().unwrap();
        reported.suspect_since = Some(0);
        assert!(
            db.set_health(item.id, &reported, Recheck::None)
                .await
                .unwrap()
        );
        assert!(health.step().await.unwrap());
        assert_eq!(
            db.health(item.id).await.unwrap().unwrap().1.state,
            HealthState::Repairing
        );
        phase.store(
            match (failed, same) {
                (true, _) => 2,
                (false, true) => 4,
                (false, false) => 3,
            },
            Ordering::Relaxed,
        );
        assert!(health.step().await.unwrap());
        let resumed = db.health(item.id).await.unwrap().unwrap().1;
        assert_eq!(
            (count(&blocklist), count(&delete), count(&search)),
            (1, 0, 0)
        );
        if failed {
            // The accepted wait resumes, so the hidden look finds the failure.
            assert_eq!(resumed.state, HealthState::Hidden);
            assert_eq!(resumed.repair_attempts, spent + 1);
            assert_eq!(resumed.hidden_until, hidden.hidden_until);
            let status = reconcile().await;
            assert_eq!((count(&delete), count(&search)), (1, 1));
            assert_eq!(status.state, HealthState::Hidden);
            assert_eq!(status.repair_attempts, resumed.repair_attempts);
            assert_eq!(attempt().await.unwrap().unwrap(), original);
            return;
        }
        if !same && spent == 2 {
            assert_eq!(resumed.state, HealthState::ActionNeeded);
            assert_eq!(resumed.repair_attempts, 3);
            return;
        }
        assert_eq!(resumed.state, HealthState::Hidden);
        assert_eq!(resumed.repair_attempts, spent + if same { 1 } else { 2 });
        assert_eq!(health.stats().repaired, if same { 1 } else { 2 });
        let checks = db.item_checks(item.id, 10).await.unwrap();
        assert_eq!(
            checks
                .iter()
                .filter(|c| c.repair == Repair::ReplacementRequested)
                .count(),
            if same { 1 } else { 2 }
        );
        assert_eq!(attempt().await.unwrap().unwrap() == original, same);
        if same {
            assert_eq!(resumed.hidden_until, hidden.hidden_until);
        }
        phase.store(2, Ordering::Relaxed);
        let status = reconcile().await;
        assert_eq!(
            (count(&delete), count(&search)),
            (usize::from(same), usize::from(same))
        );
        assert_eq!(status.repair_attempts, resumed.repair_attempts);
        return;
    }
    if full_at_start.is_some() {
        let calls = log.0.lock().unwrap().clone();
        assert_eq!(hidden.state, HealthState::Hidden, "{calls:?}");
        assert_eq!(
            (count(&blocklist), count(&delete), count(&search)),
            (0, 0, 0),
            "{calls:?}"
        );
        return;
    }
    assert_eq!(
        (hidden.state, hidden.repair_attempts),
        (HealthState::Hidden, 1)
    );
    assert_eq!(
        (count(&blocklist), count(&delete), count(&search)),
        (usize::from(!(uncharged_at_limit || in_flight)), 0, 0)
    );

    if matches!(scenario, Scenario::Grabbed) {
        // A file another download brings for the episode is not the grab's.
        let content = db.item(ItemId::CONTENT).await.unwrap().unwrap();
        let imported = |name: &str, download: &'static str| {
            let file = Item::child(&content, name, infinidysk_core::ItemKind::Directory).unwrap();
            let db = db.clone();
            async move {
                db.insert(std::slice::from_ref(&file), &[]).await.unwrap();
                infinidysk_health::replacement_imported(
                    &db,
                    uuid::Uuid::nil(),
                    "episode",
                    &[5],
                    file.id,
                    download,
                )
                .await
                .unwrap();
            }
        };
        assert!(
            !db.replacement_linked(item.id).await.unwrap(),
            "the file imported during the wait is not the grab's"
        );
        imported("later.mkv", "other").await;
        assert!(!db.replacement_linked(item.id).await.unwrap());
        imported("grabbed.mkv", "new").await;
        assert!(db.replacement_linked(item.id).await.unwrap());
        return;
    }

    // While the grab downloads, the file stays hidden.
    let status = reconcile().await;
    assert_eq!(status.hidden_until, hidden.hidden_until);
    assert_eq!((count(&delete), count(&search)), (0, 0));

    if uncharged_at_limit {
        fill_limit(&db, 5).await;
    }
    if grows {
        fill_limit(&db, 6).await;
    }
    let unreadable = matches!(scenario, Scenario::ReadFails);
    if exhausted || unreadable {
        // The repair budget (3) is spent and the wait ran out a moment ago.
        let (_, mut status) = db.health(item.id).await.unwrap().unwrap();
        status.repair_attempts = 3;
        status.hidden_until = Some(infinidysk_db::now_ms() - 1);
        db.set_health(item.id, &status, Recheck::None)
            .await
            .unwrap();
    }
    phase.store(2, Ordering::Relaxed);
    fail_search.store(true, Ordering::Relaxed);
    if pause_after_delete {
        // This pause must leave room for both a failed search and its retry.
        hold.store(true, Ordering::Relaxed);
        let status = reconcile().await;
        assert_eq!(status.state, HealthState::Hidden);
        assert_eq!((count(&delete), count(&search)), (1, 0));
        assert!(fail_search.load(Ordering::Relaxed));
        assert!(
            db.pending_fallback(item.id, uuid::Uuid::nil())
                .await
                .unwrap()
                .is_some()
        );
        hold.store(false, Ordering::Relaxed);
    }
    if matches!(scenario, Scenario::Plain) {
        log.0
            .lock()
            .unwrap()
            .retain(|call| !call.contains("eventType=4"));
        hold.store(true, Ordering::Relaxed);
        db.request_recheck(item.id, Recheck::User).await.unwrap();
        let status = reconcile().await;
        assert_eq!(status.state, HealthState::Hidden);
        assert_eq!(status.recheck, Recheck::User);
        assert_eq!(status.hidden_until, hidden.hidden_until);
        assert_eq!((count(&delete), count(&search)), (0, 0));
        assert!(
            db.pending_fallback(item.id, uuid::Uuid::nil())
                .await
                .unwrap()
                .is_none()
        );
        hold.store(false, Ordering::Relaxed);
    }
    if unreadable {
        fail_read.store(true, Ordering::Relaxed);
        let status = reconcile().await;
        let calls = log.0.lock().unwrap().clone();
        assert!(
            calls.contains(&"503 GET /api/v3/command".to_owned()),
            "{calls:?}"
        );
        assert_eq!(status.state, HealthState::Hidden, "{calls:?}");
        assert_eq!((count(&delete), count(&search)), (0, 0), "{calls:?}");
        let status = reconcile().await;
        let calls = log.0.lock().unwrap().clone();
        assert_eq!(status.state, HealthState::Hidden, "{calls:?}");
        assert_eq!((count(&delete), count(&search)), (1, 1), "{calls:?}");
        return;
    }
    let status = reconcile().await;
    let calls = log.0.lock().unwrap().clone();
    if let Some(expired) = search_fails {
        assert_eq!((count(&delete), count(&search)), (1, 0), "{calls:?}");
        assert_eq!(status.state, HealthState::Hidden, "{calls:?}");
        // A new replacement would be refused now.
        let now = infinidysk_db::now_ms();
        while let infinidysk_db::replacements::Admission::Allowed { attempt, .. } = db
            .begin_replacement(
                ItemId::new(),
                "/p",
                uuid::Uuid::nil(),
                "episode",
                &[5],
                false,
                now,
            )
            .await
            .unwrap()
        {
            db.requested_replacement(attempt, now).await.unwrap();
        }
        if read_fails {
            // The blocklist and the fallback reserved two of the episode's three searches,
            // so a try that spent one before its failed read would leave none for the next.
            fail_read.store(true, Ordering::Relaxed);
            let status = repair_once(&db, &health, item.id).await;
            let calls = log.0.lock().unwrap().clone();
            assert!(
                calls.contains(&"503 GET /api/v3/command".to_owned()),
                "{calls:?}"
            );
            assert_eq!((count(&delete), count(&search)), (1, 0), "{calls:?}");
            assert_ne!(status.state, HealthState::Hidden, "{calls:?}");
        }
        let status = if expired {
            repair_once(&db, &health, item.id).await
        } else {
            reconcile().await
        };
        let calls = log.0.lock().unwrap().clone();
        let command = json!({ "name": "EpisodeSearch", "episodeIds": [5] });
        assert_eq!(
            (
                count(&delete),
                count(&|c| c == format!("POST /api/v3/command {command}"))
            ),
            (1, 1),
            "{calls:?}"
        );
        assert_eq!(status.state, HealthState::Hidden, "{calls:?}");
        if exhausted {
            assert!(status.hidden_until > Some(infinidysk_db::now_ms()));
        } else {
            assert!(status.hidden_until > hidden.hidden_until);
        }
        // The blocklist, failed search and retry all reached the Arr.
        assert!(
            !db.reserve_searches(uuid::Uuid::nil(), "episode", &[5], infinidysk_db::now_ms())
                .await
                .unwrap()
        );
        let status = reconcile().await;
        assert_eq!((count(&delete), count(&search)), (1, 1), "{calls:?}");
        assert_eq!(status.state, HealthState::Hidden);
        return;
    }
    if in_flight {
        assert_eq!((count(&delete), count(&search)), (1, 1), "{calls:?}");
        assert!(
            db.replacement_linked(item.id).await.unwrap(),
            "the import during the call links: {calls:?}"
        );
        return;
    }
    if grows {
        assert_eq!(count(&blocklist), 1, "{calls:?}");
        assert_eq!((count(&delete), count(&search)), (0, 0), "{calls:?}");
        assert_eq!(status.state, HealthState::Hidden);
        return;
    }
    assert_eq!(
        count(&blocklist),
        usize::from(!uncharged_at_limit),
        "never blocklisted twice: {calls:?}"
    );
    if uncharged_at_limit {
        assert_eq!((count(&delete), count(&search)), (0, 0), "{calls:?}");
        assert_eq!(status.state, HealthState::Hidden);
        assert_eq!(status.hidden_until, hidden.hidden_until);
        return;
    }
    assert_eq!(
        (status.state, status.repair_attempts),
        (HealthState::Hidden, 1),
        "the same attempt"
    );
    if queued {
        assert_eq!((count(&delete), count(&search)), (0, 0), "{calls:?}");
        assert_eq!(status.hidden_until, hidden.hidden_until);
        return;
    }
    assert_eq!(count(&delete), 1, "{calls:?}");
    // Every read is done before the charge; the calls that change something follow it.
    let deleted = calls.iter().position(|c| delete(c)).unwrap();
    assert_ne!(
        calls[deleted - 1],
        "GET /api",
        "a session opened after the charge: {calls:?}"
    );
    let command = json!({ "name": "EpisodeSearch", "episodeIds": [5] });
    assert!(
        calls.contains(&format!("POST /api/v3/command {command}")),
        "{calls:?}"
    );
    assert!(status.hidden_until >= hidden.hidden_until);
    let checks = db.item_checks(item.id, 5).await.unwrap();
    assert_eq!(checks[0].repair, Repair::ReplacementRequested);
    assert!(
        checks[0]
            .message
            .as_deref()
            .is_some_and(|m| m.contains("replacement failed")),
        "{checks:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn carried_over_file_waits_for_the_owner_backfill_before_deletion() {
    let (articles, len) = mkv("g");
    let server = LoopbackServer::start(articles.clone()).await.unwrap();
    let (source, item, _) = import(&server, &articles, len).await;
    let db_dir = temp_db_dir();
    let path = db_path(&db_dir);
    let db = Db::connect(&format!("sqlite:{}", path.display()))
        .await
        .unwrap();
    let mut items = Vec::new();
    for p in ["/content/tv", "/content/tv/job", "/content/tv/job/job.mkv"] {
        items.push(source.item_by_path(p).await.unwrap().unwrap());
    }
    let mut blobs = Vec::new();
    for id in items
        .iter()
        .flat_map(|i| [i.meta_blob, i.nzb_blob])
        .flatten()
    {
        if !blobs.iter().any(|(b, _)| *b == id) {
            blobs.push((id, source.blob(id).await.unwrap().unwrap()));
        }
    }
    let blobs: Vec<_> = blobs.iter().map(|(id, b)| (*id, b.as_slice())).collect();
    db.insert(&items, &blobs).await.unwrap();
    let (log, arr) = fake_sonarr().await;
    let (_settings_tx, settings) = watch::channel(Settings::default());
    let health = Health::new(db.clone(), client(&server), arr, settings).unwrap();

    assert!(health.request_repair(item.id).await.unwrap());
    assert!(health.step().await.unwrap());
    let (_, mut status) = db.health(item.id).await.unwrap().unwrap();
    assert_eq!(status.state, HealthState::Repairing);
    assert!(status.next_check.unwrap() > infinidysk_db::now_ms());
    assert!(log.0.lock().unwrap().is_empty(), "no Arr call");

    db.write_config(&[(infinidysk_health::BACKFILLED_KEY, "1")], &[])
        .await
        .unwrap();
    status.next_check = Some(0);
    db.set_health(item.id, &status, Recheck::None)
        .await
        .unwrap();
    assert!(health.step().await.unwrap());
    assert!(db.item(item.id).await.unwrap().is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn broken_mp4_container_is_confirmed_then_repaired() {
    // The `ftyp` box covers the first segment; the next box claims more than the file.
    let mut data: Vec<u8> = (0..100_000u32)
        .map(|i| u8::try_from(i % 251).unwrap())
        .collect();
    data[..8].copy_from_slice(&[0, 0, 0x4e, 0x20, b'f', b't', b'y', b'p']);
    data[20_000..20_008].copy_from_slice(&[0, 0x0f, 0x42, 0x40, b'm', b'o', b'o', b'v']);
    let articles = post("b", "b.mp4", &data, ARTICLE);
    let server = LoopbackServer::start(articles.clone()).await.unwrap();
    let db_dir = temp_db_dir();
    let path = db_path(&db_dir);
    let db = Db::connect(&format!("sqlite:{}", path.display()))
        .await
        .unwrap();
    let queue = Queue::new(db.clone(), client(&server));
    let job = Submission {
        file_name: "job.nzb",
        category: "tv",
        priority: 0,
        post_processing: 0,
    };
    queue
        .enqueue(&job, &nzb(&articles, data.len(), "b.mp4"))
        .await
        .unwrap();
    assert!(queue.process_next().await);
    drop(queue);
    let item = db
        .item_by_path("/content/tv/job/job.mp4")
        .await
        .unwrap()
        .unwrap();
    let (_tx, arr) = watch::channel(Vec::new());
    let (_settings_tx, settings) = watch::channel(Settings::default());
    let health = Health::new(db.clone(), client(&server), arr, settings).unwrap();
    let state = || async { db.health(item.id).await.unwrap().map(|(_, s)| s.state) };

    assert!(health.step().await.unwrap());
    assert_eq!(state().await, Some(HealthState::Suspect));
    let probe = db.media_probe(item.id).await.unwrap();
    let defect = probe.defect.unwrap();
    assert_eq!((defect.offset, defect.size), (20_000, 1_000_000));
    assert!(probe.structural_hold);
    assert!(!health.step().await.unwrap(), "the confirming check waits");

    // Fifteen minutes later the same defect is confirmed.
    let first = Defect {
        seen_at: 0,
        ..defect
    };
    db.set_structural(item.id, Some(&first), true)
        .await
        .unwrap();
    let (_, mut status) = db.health(item.id).await.unwrap().unwrap();
    status.next_check = Some(0);
    db.set_health(item.id, &status, Recheck::None)
        .await
        .unwrap();
    assert!(health.step().await.unwrap());
    drop(health);
    assert_eq!(state().await, Some(HealthState::Repairing));
    let results: Vec<_> = db
        .health_checks(infinidysk_db::HealthFilter::default(), 10)
        .await
        .unwrap()
        .into_iter()
        .map(|(c, _)| c.result)
        .collect();
    assert_eq!(results, [HealthResult::Damaged, HealthResult::Damaged]);
}

/// An MP4 whose `moov` box claims more than the file, as `name`.
fn broken_mp4(name: &str) -> (Vec<Article>, usize) {
    // The `ftyp` box covers the first segment; the next box claims more than the file.
    let mut data: Vec<u8> = (0..100_000u32)
        .map(|i| u8::try_from(i % 251).unwrap())
        .collect();
    data[..8].copy_from_slice(&[0, 0, 0x4e, 0x20, b'f', b't', b'y', b'p']);
    data[20_000..20_008].copy_from_slice(&[0, 0x0f, 0x42, 0x40, b'm', b'o', b'o', b'v']);
    (
        post(name, &format!("{name}.mp4"), &data, ARTICLE),
        data.len(),
    )
}

/// A file that needs action keeps its state and cadence when its broken container is
/// confirmed, and the confirmed damage is kept as its first conclusive result, so a file
/// it replaced hears of the damage and not of a later passing check.
#[tokio::test(flavor = "multi_thread")]
async fn a_container_defect_confirmed_on_a_file_that_needs_action_is_kept() {
    let (articles, len) = broken_mp4("e");
    let server = LoopbackServer::start(articles.clone()).await.unwrap();
    let (db, item, _) = import_at(&server, &articles, len, "e.mp4", 100).await;
    let defect = db.media_probe(item.id).await.unwrap().defect.unwrap();
    // The defect was first seen long ago, and the file was given up since.
    let first = Defect {
        seen_at: 0,
        ..defect
    };
    db.set_structural(item.id, Some(&first), false)
        .await
        .unwrap();
    let (_, mut status) = db.health(item.id).await.unwrap().unwrap();
    status.state = HealthState::ActionNeeded;
    status.next_check = Some(0);
    db.set_health(item.id, &status, Recheck::None)
        .await
        .unwrap();
    assert_eq!(db.replacement_result(item.id).await.unwrap(), None);

    let (_tx, arr) = watch::channel(Vec::new());
    let (_settings_tx, settings) = watch::channel(Settings::default());
    let health = Health::new(db.clone(), client(&server), arr, settings).unwrap();
    assert!(health.step().await.unwrap());
    let (_, status) = db.health(item.id).await.unwrap().unwrap();
    assert_eq!(status.state, HealthState::ActionNeeded);
    assert!(
        status
            .next_check
            .is_some_and(|due| due > infinidysk_db::now_ms() + 3_600_000),
        "the daily cadence stays"
    );
    assert_eq!(
        db.replacement_result(item.id).await.unwrap(),
        Some(HealthResult::Damaged)
    );
}

/// A repair the user asks for while a check walks a broken container wins, and the check
/// leaves no evidence with the state it does not write: no defect, no hold.
#[tokio::test(flavor = "multi_thread")]
async fn a_repair_requested_during_a_container_walk_leaves_no_hold() {
    let (articles, len) = broken_mp4("f");
    let server = LoopbackServer::start(articles.clone()).await.unwrap();
    let (db, item, _) = import_at(&server, &articles, len, "f.mp4", 100).await;
    db.set_structural(item.id, None, false).await.unwrap();
    let (_, mut status) = db.health(item.id).await.unwrap().unwrap();
    status.state = HealthState::Unchecked;
    status.next_check = Some(0);
    db.set_health(item.id, &status, Recheck::None)
        .await
        .unwrap();
    let (_tx, arr) = watch::channel(Vec::new());
    let (_settings_tx, settings) = watch::channel(Settings::default());
    let health = Health::new(db.clone(), client(&server), arr, settings).unwrap();
    // The `moov` header is in the second article.
    let (arrived, release) = server.hold_article(&articles[1].message_id);
    let checking = tokio::spawn(async move { health.step().await.unwrap() });
    tokio::time::timeout(Duration::from_secs(5), arrived)
        .await
        .unwrap()
        .unwrap();
    assert!(
        db.request_repair(item.id, infinidysk_db::now_ms())
            .await
            .unwrap()
    );
    release.send(()).unwrap();
    assert!(checking.await.unwrap());
    let (_, status) = db.health(item.id).await.unwrap().unwrap();
    assert_eq!(status.state, HealthState::Repairing);
    let probe = db.media_probe(item.id).await.unwrap();
    assert_eq!((probe.defect, probe.structural_hold), (None, false));
}

#[tokio::test]
async fn a_full_import_places_articles_before_publishing_the_mp4() {
    // The second box starts in article two. Either a spot check or the box
    // walk will read the conflicting copy, regardless of the random sample.
    let mut bytes = vec![0; 5 * ARTICLE];
    bytes[..8].copy_from_slice(b"\0\0\x40\0ftyp");
    bytes[ARTICLE..ARTICLE + 8].copy_from_slice(b"\0\0\0\0mdat");
    let parts = post("p", "a.mp4", &bytes, ARTICLE);
    let xml = nzb(&parts, bytes.len(), "a.mp4");
    for order in [
        [0, 4, 1, 3, 4],
        [0, 2, 3, 0, 4],
        [0, 4, 0, 3, 4],
        [0, 2, 1, 3, 4],
    ] {
        let mut served = parts.clone();
        for (article, i) in served.iter_mut().zip(order) {
            article.wire.clone_from(&parts[i].wire);
        }
        let server = LoopbackServer::start(served).await.unwrap();
        let (db, queue) = checking_queue(&server, 100).await;
        let job = queue
            .enqueue(
                &Submission {
                    file_name: "job.nzb",
                    category: "tv",
                    priority: 0,
                    post_processing: 0,
                },
                &xml,
            )
            .await
            .unwrap();
        assert!(queue.process_next().await);
        let history = db.history_entry(job).await.unwrap().unwrap();
        let item = db.item_by_path("/content/tv/job/job.mp4").await.unwrap();
        if order == [0, 2, 1, 3, 4] {
            let raw = db
                .blob(item.unwrap().meta_blob.unwrap())
                .await
                .unwrap()
                .unwrap();
            let infinidysk_core::FileMeta::Nzb(file) =
                infinidysk_core::blob::decode_meta(&raw).unwrap()
            else {
                panic!("plain file")
            };
            assert!(file.segments.sizes_trusted);
            assert_eq!(file.segments.items[1].id, parts[2].message_id);
            assert_eq!(file.segments.items[2].id, parts[1].message_id);
        } else {
            assert_eq!(history.status, JobStatus::Failed, "{order:?}");
            let reason = history.fail_message.unwrap();
            assert!(
                reason.contains("the NZB lacks segments"),
                "{order:?}: {reason}"
            );
            assert!(item.is_none());
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_full_import_holds_a_broken_mp4() {
    let mut data: Vec<u8> = (0..100_000u32)
        .map(|i| u8::try_from(i % 251).unwrap())
        .collect();
    data[..8].copy_from_slice(&[0, 0, 0x4e, 0x20, b'f', b't', b'y', b'p']);
    data[20_000..20_008].copy_from_slice(&[0, 0x0f, 0x42, 0x40, b'm', b'o', b'o', b'v']);
    let articles = post("c", "c.mp4", &data, ARTICLE);
    let server = LoopbackServer::start(articles.clone()).await.unwrap();
    let (db, item, _) = import_at(&server, &articles, data.len(), "c.mp4", 100).await;
    let (_, status) = db.health(item.id).await.unwrap().unwrap();
    assert_eq!(status.state, HealthState::Suspect);
    let probe = db.media_probe(item.id).await.unwrap();
    let defect = probe.defect.unwrap();
    assert_eq!((defect.offset, defect.size), (20_000, 1_000_000));
    assert!(probe.structural_hold);
    assert_eq!(probe.requested_at, None, "no analysis of a broken file");
    let checks = db.item_checks(item.id, 5).await.unwrap();
    assert_eq!(checks.len(), 1);
    assert_eq!(checks[0].result, HealthResult::Damaged);

    let (_tx, arr) = watch::channel(Vec::new());
    let (_settings_tx, settings) = watch::channel(Settings::default());
    let health = Health::new(db.clone(), client(&server), arr, settings).unwrap();
    assert!(!health.step().await.unwrap(), "the confirming check waits");
}

#[tokio::test]
async fn an_inconclusive_requested_check_keeps_its_request() {
    let (articles, len) = mkv("inconclusive-request");
    let server = LoopbackServer::start(articles.clone()).await.unwrap();
    let (db, item, _) = import(&server, &articles, len).await;
    let (_arr_tx, arr) = watch::channel(Vec::new());
    let (_settings_tx, settings) = watch::channel(Settings {
        enabled: false,
        ..Settings::default()
    });
    let health = Health::new(db.clone(), client(&server), arr, settings).unwrap();
    let (_, mut status) = db.health(item.id).await.unwrap().unwrap();
    status.state = HealthState::Unchecked;
    status.last_check = None;
    status.next_check = Some(0);
    db.set_health(item.id, &status, Recheck::None)
        .await
        .unwrap();
    db.request_recheck(item.id, Recheck::User).await.unwrap();
    drop(server);
    assert!(health.step().await.unwrap());
    let (_, result) = db.health(item.id).await.unwrap().unwrap();
    assert_eq!(result.state, HealthState::Unchecked);
    assert_eq!(
        result.recheck,
        Recheck::Deferred,
        "routine checks are off, so only the request brings the retry back"
    );
    assert!(result.next_check.unwrap() > result.last_check.unwrap());
}

#[tokio::test(flavor = "multi_thread")]
#[allow(clippy::significant_drop_tightening)] // False positive: `Arc`s moved into `Queue` and `Health`.
async fn replacements_of_one_episode_stop_at_the_cap_even_after_a_good_successor() {
    let (a, len) = mkv("first");
    let (b, _) = mkv("second");
    let server = LoopbackServer::start([a.clone(), b.clone()].concat())
        .await
        .unwrap();
    let db_dir = temp_db_dir();
    let path = db_path(&db_dir);
    let db = Db::connect(&format!("sqlite:{}", path.display()))
        .await
        .unwrap();
    let queue = Queue::new(db.clone(), client(&server));
    let add = |name: &'static str, articles: Vec<_>| {
        let (queue, db) = (&queue, &db);
        async move {
            let job = Submission {
                file_name: name,
                category: "tv",
                priority: 0,
                post_processing: 0,
            };
            let job = queue
                .enqueue(&job, &nzb(&articles, len, "a.mkv"))
                .await
                .unwrap();
            assert!(queue.process_next().await);
            let stem = name.trim_end_matches(".nzb");
            let item = db
                .item_by_path(&format!("/content/tv/{stem}/{stem}.mkv"))
                .await
                .unwrap()
                .unwrap();
            (item, job)
        }
    };
    let (broken, job) = add("job.nzb", a.clone()).await;
    db.record_owner(
        uuid::Uuid::nil(),
        broken.id,
        Some(7),
        "/tv/Show/S01E01.strm",
        Some(job),
    )
    .await
    .unwrap();
    let (log, arr) = fake_sonarr().await;
    let (_settings_tx, settings) = watch::channel(Settings::default());
    let start = || {
        Health::new(db.clone(), client(&server), arr.clone(), settings.clone())
            .unwrap()
            .with_arr_wait(Duration::ZERO)
    };
    let repairing = |db: Db| async move {
        let (_, mut status) = db.health(broken.id).await.unwrap().unwrap();
        status.state = HealthState::Repairing;
        status.next_check = Some(0);
        status.hidden_until = None;
        status.repair_attempts = 0;
        db.set_health(broken.id, &status, Recheck::None)
            .await
            .unwrap();
    };
    let state = |db: Db| async move { db.health(broken.id).await.unwrap().unwrap().1.state };
    let latest = |db: Db| async move { db.item_checks(broken.id, 1).await.unwrap().remove(0) };

    // The first replacement is requested, and the file the Arr imported passes its check.
    let health = start();
    repairing(db.clone()).await;
    assert!(health.step().await.unwrap());
    assert_eq!(state(db.clone()).await, HealthState::Hidden);
    log.1.store(false, Ordering::Relaxed);
    // The Arr's grab arrives after the request.
    let (successor, _) = add("next.nzb", b.clone()).await;
    let imported = |kind| {
        infinidysk_health::replacement_imported(
            &db,
            uuid::Uuid::nil(),
            kind,
            &[5],
            successor.id,
            "next",
        )
    };
    imported("album").await.unwrap();
    assert!(
        !db.replacement_linked(broken.id).await.unwrap(),
        "an album id cannot tell which track replaced which"
    );
    // A successor repairing by the user's request has proved nothing yet.
    let (_, unchecked) = db.health(successor.id).await.unwrap().unwrap();
    assert!(health.request_repair(successor.id).await.unwrap());
    imported("episode").await.unwrap();
    assert!(db.replacement_linked(broken.id).await.unwrap());
    assert_eq!(
        latest(db.clone()).await.repair,
        Repair::ReplacementRequested,
        "nothing to report yet"
    );
    // The request is withdrawn; a status read before it is no longer written.
    let (_, requested) = db.health(successor.id).await.unwrap().unwrap();
    assert!(
        !db.set_health(successor.id, &unchecked, Recheck::None)
            .await
            .unwrap()
    );
    let unchecked = infinidysk_db::HealthStatus {
        repair_request: requested.repair_request,
        ..unchecked
    };
    assert!(
        db.set_health(successor.id, &unchecked, Recheck::None)
            .await
            .unwrap()
    );
    assert!(health.step().await.unwrap());
    let check = latest(db.clone()).await;
    assert_eq!(
        (check.result, check.repair),
        (HealthResult::Healthy, Repair::Replaced)
    );
    assert_eq!(
        check.message.as_deref(),
        Some("Replacement passed its sampled health check: /content/tv/next/next.mkv")
    );
    // A retried webhook delivery writes nothing twice.
    let rows = db.item_checks(broken.id, 50).await.unwrap().len();
    infinidysk_health::replacement_imported(
        &db,
        uuid::Uuid::nil(),
        "episode",
        &[5],
        successor.id,
        "next",
    )
    .await
    .unwrap();
    assert_eq!(db.item_checks(broken.id, 50).await.unwrap().len(), rows);

    // Two more replacements of the episode; the next damage stops at the cap, even after a
    // restart, although each file had budget left.
    let now = infinidysk_db::now_ms();
    let mut later = Vec::new();
    for _ in 0..2 {
        let file = ItemId::new();
        let admission = db
            .begin_replacement(file, "/p", uuid::Uuid::nil(), "episode", &[5], false, now)
            .await
            .unwrap();
        let infinidysk_db::replacements::Admission::Allowed { attempt, .. } = admission else {
            panic!("capped too early");
        };
        db.requested_replacement(attempt, now).await.unwrap();
        later.push(file);
    }
    // The first successor's import delivered again does not claim them: it arrived before
    // they started.
    infinidysk_health::replacement_imported(
        &db,
        uuid::Uuid::nil(),
        "episode",
        &[5],
        successor.id,
        "next",
    )
    .await
    .unwrap();
    for file in later {
        assert!(!db.replacement_linked(file).await.unwrap());
    }
    let calls = log.0.lock().unwrap().len();
    for health in [health, start()] {
        repairing(db.clone()).await;
        assert!(health.step().await.unwrap());
        assert_eq!(state(db.clone()).await, HealthState::ActionNeeded);
        let message = latest(db.clone()).await.message.unwrap();
        assert!(
            message.starts_with("3 automatic replacements in 14 days;"),
            "{message}"
        );
    }
    assert!(
        !log.0.lock().unwrap()[calls..]
            .iter()
            .any(|c| c.starts_with("POST") || c.starts_with("DELETE")),
        "nothing destructive past the cap"
    );

    // Repair lets one more through.
    let health = start();
    assert!(health.request_repair(broken.id).await.unwrap());
    assert!(health.step().await.unwrap());
    assert_eq!(state(db.clone()).await, HealthState::Hidden);
    let deletes = log
        .0
        .lock()
        .unwrap()
        .iter()
        .filter(|c| c.starts_with("DELETE"))
        .count();
    assert_eq!(deletes, 2, "the first replacement and the granted one");
}

/// Serves `handler` as the only Arr, named `sonarr`.
async fn serve_arr(app: axum::Router) -> watch::Receiver<Vec<Arr>> {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await });
    let (tx, arr) = watch::channel(vec![Arr {
        id: uuid::Uuid::nil(),
        name: "sonarr".to_owned(),
        profile: Profile::Sonarr,
        url,
        api_key: "k".to_owned(),
    }]);
    std::mem::forget(tx);
    arr
}

/// Starts an automatic repair of `item` and runs one health step.
async fn repair_once(db: &Db, health: &Health, item: ItemId) -> infinidysk_db::HealthStatus {
    let (_, mut status) = db.health(item).await.unwrap().unwrap();
    status.state = HealthState::Repairing;
    status.next_check = Some(0);
    db.set_health(item, &status, Recheck::None).await.unwrap();
    assert!(health.step().await.unwrap());
    db.health(item).await.unwrap().unwrap().1
}

/// A read the request depends on fails before anything is sent, so the repair charges
/// nothing against the episode's replacement limit.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_read_before_the_blocklist_charges_no_replacement() {
    async fn arr(State(log): State<Log>, req: Request) -> axum::response::Response {
        use axum::response::IntoResponse as _;
        if req
            .uri()
            .query()
            .unwrap_or_default()
            .contains("eventType=1")
        {
            log.0
                .lock()
                .unwrap()
                .push(format!("{} {}", req.method(), req.uri()));
            return axum::http::StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
        sonarr(State(log), req).await.into_response()
    }
    let (articles, len) = mkv("r");
    let server = LoopbackServer::start(articles.clone()).await.unwrap();
    let (db, item, job) = import(&server, &articles, len).await;
    db.record_owner(
        uuid::Uuid::nil(),
        item.id,
        Some(7),
        "/tv/Show/S01E01.strm",
        Some(job),
    )
    .await
    .unwrap();
    let log: Log = Arc::default();
    let arr = serve_arr(
        axum::Router::new()
            .fallback(arr)
            .with_state(Arc::clone(&log)),
    )
    .await;
    let (_settings_tx, settings) = watch::channel(Settings::default());
    let health = Health::new(db.clone(), client(&server), arr, settings)
        .unwrap()
        .with_arr_wait(Duration::from_secs(1));

    let status = repair_once(&db, &health, item.id).await;
    let calls = log.0.lock().unwrap().clone();
    assert_eq!(status.state, HealthState::Repairing, "{calls:?}");
    assert!(
        !calls
            .iter()
            .any(|c| c.starts_with("POST") || c.starts_with("DELETE")),
        "{calls:?}"
    );
    // Three other files still fit under the episode's limit.
    fill_limit(&db, 5).await;
}

/// The Arr already queued a replacement by itself: the file hides and charges nothing,
/// and the file that download brings reports to it, even when its import webhook arrives
/// after its check confirmed damage and although it arrived before the repair.
#[tokio::test(flavor = "multi_thread")]
async fn a_replacement_the_arr_queued_reports_to_the_file_it_replaced() {
    async fn arr(State(log): State<Log>, req: Request) -> Json<Value> {
        if req.uri().path() == "/api/v3/queue/details" {
            log.0
                .lock()
                .unwrap()
                .push(format!("{} {}", req.method(), req.uri()));
            return Json(json!([{ "downloadId": "Queued-1" }, { "downloadId": "queued-1" }]));
        }
        sonarr(State(log), req).await
    }
    let (articles, len) = mkv("q");
    let server = LoopbackServer::start(articles.clone()).await.unwrap();
    let (db, item, job) = import(&server, &articles, len).await;
    db.record_owner(
        uuid::Uuid::nil(),
        item.id,
        Some(7),
        "/tv/Show/S01E01.strm",
        Some(job),
    )
    .await
    .unwrap();
    // The queued download's file is already here.
    let content = db.item(ItemId::CONTENT).await.unwrap().unwrap();
    let successor =
        Item::child(&content, "queued.mkv", infinidysk_core::ItemKind::Directory).unwrap();
    db.insert(std::slice::from_ref(&successor), &[])
        .await
        .unwrap();
    let log: Log = Arc::default();
    let arr = serve_arr(
        axum::Router::new()
            .fallback(arr)
            .with_state(Arc::clone(&log)),
    )
    .await;
    let (_settings_tx, settings) = watch::channel(Settings::default());
    let health = Health::new(db.clone(), client(&server), arr, settings)
        .unwrap()
        .with_arr_wait(Duration::from_secs(1));

    let status = repair_once(&db, &health, item.id).await;
    let calls = log.0.lock().unwrap().clone();
    assert_eq!(status.state, HealthState::Hidden, "{calls:?}");
    assert!(
        !calls
            .iter()
            .any(|c| c.starts_with("POST") || c.starts_with("DELETE")),
        "{calls:?}"
    );
    fill_limit(&db, 5).await;

    // Its check confirms damage before the Arr's import webhook arrives.
    db.report_replacement(
        successor.id,
        HealthResult::Damaged,
        |_| "unused".to_owned(),
        infinidysk_db::now_ms(),
    )
    .await
    .unwrap();
    infinidysk_health::replacement_imported(
        &db,
        uuid::Uuid::nil(),
        "episode",
        &[5],
        successor.id,
        "QUEUED-1",
    )
    .await
    .unwrap();
    assert!(db.replacement_linked(item.id).await.unwrap());
    let latest = db.item_checks(item.id, 1).await.unwrap().remove(0);
    assert_eq!(
        (latest.result, latest.repair),
        (HealthResult::Damaged, Repair::Replaced)
    );
}

/// After a restart, a repair that already blocklisted finds the Arr has queued a
/// replacement. The file now also covers episode 6, which no call covered, so episode 6
/// is not charged.
#[tokio::test(flavor = "multi_thread")]
async fn a_resumed_repair_does_not_charge_media_no_call_covered() {
    async fn arr(State(log): State<Log>, req: Request) -> Json<Value> {
        let query = req.uri().query().unwrap_or_default().to_owned();
        if query.contains("eventType=3") {
            return Json(json!({ "records": [
                { "id": 21, "episodeId": 5, "data": {
                    "droppedPath": "/data/strm/tv/job/job.strm", "importedPath": "/tv/Show/a.strm",
                }},
                { "id": 22, "episodeId": 6, "data": {
                    "droppedPath": "/data/strm/tv/job/job.strm", "importedPath": "/tv/Show/a.strm",
                }},
            ]}));
        }
        if req.uri().path() == "/api/v3/queue/details" {
            log.0
                .lock()
                .unwrap()
                .push(format!("{} {}", req.method(), req.uri()));
            return Json(json!([{ "downloadId": "queued-1" }]));
        }
        sonarr(State(log), req).await
    }
    let (articles, len) = mkv("s");
    let server = LoopbackServer::start(articles.clone()).await.unwrap();
    let (db, item, job) = import(&server, &articles, len).await;
    db.record_owner(
        uuid::Uuid::nil(),
        item.id,
        Some(7),
        "/tv/Show/S01E01.strm",
        Some(job),
    )
    .await
    .unwrap();
    // Before the restart, the repair charged episode 5 and blocklisted.
    let now = infinidysk_db::now_ms();
    let admission = db
        .begin_replacement(
            item.id,
            &item.path,
            uuid::Uuid::nil(),
            "episode",
            &[5],
            false,
            now,
        )
        .await
        .unwrap();
    assert!(matches!(
        admission,
        infinidysk_db::replacements::Admission::Allowed { new: true, .. }
    ));
    let marker = infinidysk_db::Blocklisted {
        arr: uuid::Uuid::nil(),
        since: 11,
    };
    let (_, mut status) = db.health(item.id).await.unwrap().unwrap();
    status.state = HealthState::Repairing;
    status.next_check = Some(0);
    db.set_health(item.id, &status, Recheck::None)
        .await
        .unwrap();
    assert!(db.set_blocklisted(item.id, Some(marker)).await.unwrap());
    let log: Log = Arc::default();
    let arr = serve_arr(
        axum::Router::new()
            .fallback(arr)
            .with_state(Arc::clone(&log)),
    )
    .await;
    let (_settings_tx, settings) = watch::channel(Settings::default());
    let health = Health::new(db.clone(), client(&server), arr, settings)
        .unwrap()
        .with_arr_wait(Duration::from_secs(1));

    assert!(health.step().await.unwrap());
    let status = db.health(item.id).await.unwrap().unwrap().1;
    let calls = log.0.lock().unwrap().clone();
    assert_eq!(status.state, HealthState::Hidden, "{calls:?}");
    assert!(
        !calls
            .iter()
            .any(|c| c.starts_with("POST") || c.starts_with("DELETE")),
        "{calls:?}"
    );
    // Three other files still fit under episode 6's limit.
    fill_limit(&db, 6).await;
}

/// Before a restart the repair charged episode 5 and blocklisted; the file now also
/// covers episode 6. The resumed repair only reads while it waits for the Arr's search,
/// and the Arr fails that read: episode 6 is not charged, as no call covered it.
#[tokio::test(flavor = "multi_thread")]
async fn a_resumed_wait_that_fails_charges_no_new_media() {
    async fn arr(State(log): State<Log>, req: Request) -> axum::response::Response {
        use axum::response::IntoResponse as _;
        let call = format!("{} {}", req.method(), req.uri());
        if req
            .uri()
            .query()
            .unwrap_or_default()
            .contains("eventType=3")
        {
            return Json(json!({ "records": [
                { "id": 21, "episodeId": 5, "data": {
                    "droppedPath": "/data/strm/tv/job/job.strm", "importedPath": "/tv/Show/a.strm",
                }},
                { "id": 22, "episodeId": 6, "data": {
                    "droppedPath": "/data/strm/tv/job/job.strm", "importedPath": "/tv/Show/a.strm",
                }},
            ]}))
            .into_response();
        }
        if call == "GET /api/v3/command" {
            log.0.lock().unwrap().push(format!("503 {call}"));
            return axum::http::StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
        sonarr(State(log), req).await.into_response()
    }
    let (articles, len) = mkv("charge");
    let server = LoopbackServer::start(articles.clone()).await.unwrap();
    let (db, item, job) = import(&server, &articles, len).await;
    db.record_owner(
        uuid::Uuid::nil(),
        item.id,
        Some(7),
        "/tv/Show/S01E01.strm",
        Some(job),
    )
    .await
    .unwrap();
    let now = infinidysk_db::now_ms();
    let admission = db
        .begin_replacement(
            item.id,
            &item.path,
            uuid::Uuid::nil(),
            "episode",
            &[5],
            true,
            now,
        )
        .await
        .unwrap();
    assert!(matches!(
        admission,
        infinidysk_db::replacements::Admission::Allowed { new: true, .. }
    ));
    let (_, mut status) = db.health(item.id).await.unwrap().unwrap();
    status.state = HealthState::Repairing;
    status.next_check = Some(0);
    db.set_health(item.id, &status, Recheck::None)
        .await
        .unwrap();
    let marker = infinidysk_db::Blocklisted {
        arr: uuid::Uuid::nil(),
        since: 11,
    };
    assert!(db.set_blocklisted(item.id, Some(marker)).await.unwrap());
    let log: Log = Arc::default();
    let arr = serve_arr(
        axum::Router::new()
            .fallback(arr)
            .with_state(Arc::clone(&log)),
    )
    .await;
    let (_settings_tx, settings) = watch::channel(Settings::default());
    let health = Health::new(db.clone(), client(&server), arr, settings)
        .unwrap()
        .with_arr_wait(Duration::from_secs(1));

    assert!(health.step().await.unwrap());
    let status = db.health(item.id).await.unwrap().unwrap().1;
    let calls = log.0.lock().unwrap().clone();
    assert_eq!(status.state, HealthState::Repairing, "{calls:?}");
    assert!(
        calls.iter().any(|c| c == "503 GET /api/v3/command"),
        "the wait read the Arr: {calls:?}"
    );
    assert!(
        !calls
            .iter()
            .any(|c| c.starts_with("POST") || c.starts_with("DELETE")),
        "{calls:?}"
    );
    // Three other files still fit under episode 6's limit.
    fill_limit(&db, 6).await;
}

/// The user asks for a repair while an automatic one runs, which then fails outside its
/// Arr calls. The worker's hour of backoff does not postpone the request.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_step_does_not_postpone_a_repair_requested_meanwhile() {
    let (articles, len) = mkv("outer");
    let server = LoopbackServer::start(articles.clone()).await.unwrap();
    let (db, item, _) = import(&server, &articles, len).await;
    let (_log, arr) = fake_sonarr().await;
    let (_settings_tx, settings) = watch::channel(Settings::default());
    let (arrived_tx, arrived_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let (arrived_tx, release_rx) = (Mutex::new(arrived_tx), Mutex::new(release_rx));
    let failed = AtomicBool::new(false);
    // The step has read the file when it asks whether the file is open; it then fails.
    let health = Health::new(db.clone(), client(&server), arr, settings)
        .unwrap()
        .with_arr_wait(Duration::ZERO)
        .with_repair_delay(move |_, _| {
            if !failed.swap(true, Ordering::Relaxed) {
                arrived_tx.lock().unwrap().send(()).unwrap();
                release_rx.lock().unwrap().recv().unwrap();
                panic!("the step fails");
            }
            Some(Duration::from_mins(15))
        });
    let health = Arc::new(health);
    let (_, mut status) = db.health(item.id).await.unwrap().unwrap();
    status.state = HealthState::Repairing;
    status.next_check = Some(0);
    db.set_health(item.id, &status, Recheck::None)
        .await
        .unwrap();
    let step = tokio::spawn({
        let health = Arc::clone(&health);
        async move { health.step().await.unwrap() }
    });
    tokio::task::spawn_blocking(move || {
        arrived_rx
            .recv_timeout(Duration::from_secs(30))
            .expect("the step asks whether the file is open");
    })
    .await
    .unwrap();
    let requested = infinidysk_db::now_ms();
    assert!(health.request_repair(item.id).await.unwrap());
    release_tx.send(()).unwrap();
    assert!(step.await.unwrap());
    let (_, status) = db.health(item.id).await.unwrap().unwrap();
    assert_eq!(status.state, HealthState::Repairing);
    assert!(
        status.next_check.is_some_and(|due| due <= requested + 1000),
        "the request is due now, not after the backoff: {:?}",
        status.next_check
    );
}

/// The blocklist reached the Arr, which queued a replacement, but its reply was lost, so
/// no blocklist marker was stored. Finding the queued replacement finishes the charged
/// attempt: once the wait expires, the file's next repair needs room like any other.
#[tokio::test(flavor = "multi_thread")]
async fn a_lost_blocklist_reply_spends_its_charge() {
    async fn arr(State(log): State<Log>, req: Request) -> Json<Value> {
        if req.uri().path() == "/api/v3/queue/details" {
            log.0
                .lock()
                .unwrap()
                .push(format!("{} {}", req.method(), req.uri()));
            return Json(json!([{ "downloadId": "queued-1" }]));
        }
        sonarr(State(log), req).await
    }
    use infinidysk_db::replacements::Admission;
    let (articles, len) = mkv("l");
    let server = LoopbackServer::start(articles.clone()).await.unwrap();
    let (db, item, job) = import(&server, &articles, len).await;
    db.record_owner(
        uuid::Uuid::nil(),
        item.id,
        Some(7),
        "/tv/Show/S01E01.strm",
        Some(job),
    )
    .await
    .unwrap();
    // The repair charged episode 5 and sent the blocklist; the reply never came.
    let now = infinidysk_db::now_ms();
    let begin = || {
        db.begin_replacement(
            item.id,
            &item.path,
            uuid::Uuid::nil(),
            "episode",
            &[5],
            false,
            now,
        )
    };
    assert!(matches!(
        begin().await.unwrap(),
        Admission::Allowed { new: true, .. }
    ));
    let log: Log = Arc::default();
    let arr = serve_arr(
        axum::Router::new()
            .fallback(arr)
            .with_state(Arc::clone(&log)),
    )
    .await;
    let (_settings_tx, settings) = watch::channel(Settings::default());
    let health = Health::new(db.clone(), client(&server), arr, settings)
        .unwrap()
        .with_arr_wait(Duration::from_secs(1));

    let status = repair_once(&db, &health, item.id).await;
    assert_eq!(status.state, HealthState::Hidden);
    // Two other files fill the limit; the file's own next request is refused.
    for _ in 0..2 {
        let other = db
            .begin_replacement(
                ItemId::new(),
                "/p",
                uuid::Uuid::nil(),
                "episode",
                &[5],
                false,
                now,
            )
            .await
            .unwrap();
        let Admission::Allowed { attempt, .. } = other else {
            panic!("capped too early");
        };
        db.requested_replacement(attempt, now).await.unwrap();
    }
    assert!(matches!(begin().await.unwrap(), Admission::Capped { .. }));
}

/// A manual repair that ends without a request retires its grant, so a later automatic
/// repair of the same file cannot use it.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_manual_repair_retires_its_grant() {
    let (articles, len) = mkv("m");
    let server = LoopbackServer::start(articles.clone()).await.unwrap();
    let (db, item, _) = import(&server, &articles, len).await;
    let (_log, arr) = fake_sonarr().await;
    let (_settings_tx, settings) = watch::channel(Settings {
        auto_repair: false,
        ..Settings::default()
    });
    let health = Health::new(db.clone(), client(&server), arr, settings)
        .unwrap()
        .with_arr_wait(Duration::ZERO);
    // An earlier repair charged an attempt whose Arr reply was lost.
    let begin = |at| {
        db.begin_replacement(
            item.id,
            &item.path,
            uuid::Uuid::nil(),
            "episode",
            &[1],
            false,
            at,
        )
    };
    let earlier = begin(infinidysk_db::now_ms()).await.unwrap();
    assert!(matches!(
        earlier,
        infinidysk_db::replacements::Admission::Allowed { new: true, .. }
    ));
    assert!(health.request_repair(item.id).await.unwrap());
    assert!(health.step().await.unwrap());
    let status = db.health(item.id).await.unwrap().unwrap().1;
    assert_eq!(status.state, HealthState::ActionNeeded);
    assert!(
        matches!(
            begin(infinidysk_db::now_ms()).await.unwrap(),
            infinidysk_db::replacements::Admission::Allowed { new: true, .. }
        ),
        "the ended repair's attempt is closed"
    );
    assert!(
        db.grant_replacement(item.id, &item.path, infinidysk_db::now_ms())
            .await
            .unwrap(),
        "no unused grant is left"
    );
}

/// Stops one Arr request until released, optionally answering it with a 503.
#[derive(Default)]
struct QueueGate {
    at: &'static str,
    no_grab: AtomicBool,
    queued: Mutex<Vec<&'static str>>,
    playing: AtomicBool,
    arrived: Notify,
    release: Notify,
    fail: AtomicBool,
    held: AtomicBool,
}

/// [`sonarr`] behind a [`QueueGate`], with `gate` and its log.
async fn queue_held(at: &'static str) -> (Log, Arc<QueueGate>, watch::Receiver<Vec<Arr>>) {
    async fn arr(
        State((log, gate)): State<(Log, Arc<QueueGate>)>,
        req: Request,
    ) -> Result<Json<Value>, axum::http::StatusCode> {
        let call = format!("{} {}", req.method(), req.uri().path());
        if call == gate.at && !gate.held.swap(true, Ordering::Relaxed) {
            gate.arrived.notify_one();
            gate.release.notified().await;
            if gate.fail.load(Ordering::Relaxed) {
                return Err(axum::http::StatusCode::SERVICE_UNAVAILABLE);
            }
        }
        if call == "GET /api/v3/command" {
            return Ok(Json(json!([])));
        }
        if gate.no_grab.load(Ordering::Relaxed)
            && req.uri().query().is_some_and(|q| q.contains("eventType=1"))
        {
            return Ok(Json(json!({ "records": [] })));
        }
        if log.1.load(Ordering::Relaxed) {
            let queued = gate.queued.lock().unwrap();
            if call == "GET /api/v3/episode/5"
                && (gate.at.starts_with("DELETE") || !queued.is_empty())
            {
                return Ok(Json(json!({ "episodeFileId": 0 })));
            }
            if call == "GET /api/v3/queue/details" {
                return Ok(Json(Value::Array(
                    queued
                        .iter()
                        .map(|id| json!({ "downloadId": id }))
                        .collect(),
                )));
            }
        }
        Ok(sonarr(State(log), req).await)
    }
    let log: Log = Arc::default();
    let gate = Arc::new(QueueGate {
        at,
        ..QueueGate::default()
    });
    let app = axum::Router::new()
        .fallback(arr)
        .with_state((Arc::clone(&log), Arc::clone(&gate)));
    (log, gate, serve_arr(app).await)
}

/// An owned file whose automatic repair is due, with a [`Health`] that repairs it through
/// a [`queue_held`] Sonarr.
async fn held_repair(
    prefix: &str,
) -> (
    TestDb,
    Item,
    Arc<Health>,
    Arc<QueueGate>,
    Log,
    LoopbackServer,
) {
    held_repair_at(prefix, "GET /api/v3/queue/details").await
}

async fn held_repair_at(
    prefix: &str,
    at: &'static str,
) -> (
    TestDb,
    Item,
    Arc<Health>,
    Arc<QueueGate>,
    Log,
    LoopbackServer,
) {
    let (articles, len) = mkv(prefix);
    let server = LoopbackServer::start(articles.clone()).await.unwrap();
    let (db, item, job) = import(&server, &articles, len).await;
    db.record_owner(
        uuid::Uuid::nil(),
        item.id,
        Some(7),
        "/tv/Show/S01E01.strm",
        Some(job),
    )
    .await
    .unwrap();
    let (log, gate, arr) = queue_held(at).await;
    let playback = Arc::clone(&gate);
    let (settings_tx, settings) = watch::channel(Settings::default());
    std::mem::forget(settings_tx);
    let health = Health::new(db.clone(), client(&server), arr, settings)
        .unwrap()
        .with_repair_delay(move |_, _| {
            playback
                .playing
                .load(Ordering::Relaxed)
                .then_some(Duration::from_secs(73))
        })
        .with_arr_wait(Duration::ZERO);
    let (_, mut status) = db.health(item.id).await.unwrap().unwrap();
    status.state = HealthState::Repairing;
    status.next_check = Some(0);
    db.set_health(item.id, &status, Recheck::None)
        .await
        .unwrap();
    (db, item, Arc::new(health), gate, log, server)
}

#[tokio::test(flavor = "multi_thread")]
async fn playback_during_an_arr_call_defers_the_next_action_without_replaying_it() {
    const CALLS: [&str; 4] = [
        "GET /api/v3/queue/details",
        "POST /api/v3/history/failed/11",
        "DELETE /api/v3/episodefile/7",
        "POST /api/v3/command",
    ];
    // Pause after each call, including a delete without a preceding blocklist
    // and a search that queues downloads while playback keeps the file visible.
    for (sent, no_grab, spent, queued) in [
        (0, false, 0, vec![]),
        (1, false, 0, vec![]),
        (2, false, 0, vec![]),
        (2, true, 0, vec![]),
        (3, false, 0, vec![]),
        (3, false, 0, vec!["new"]),
        (3, false, 2, vec!["new"]),
        (3, false, 2, vec!["one", "two"]),
    ] {
        let at = CALLS[sent];
        let (db, item, health, gate, log, _server) = held_repair_at("range", at).await;
        let arr = uuid::Uuid::nil();
        let first = if no_grab { 2 } else { 1 };
        if no_grab {
            gate.no_grab.store(true, Ordering::Relaxed);
            for _ in 1..infinidysk_db::SEARCH_LIMIT {
                assert!(
                    db.reserve_searches(arr, "episode", &[5], infinidysk_db::now_ms())
                        .await
                        .unwrap()
                );
            }
        }
        if spent > 0 {
            let (_, mut status) = db.health(item.id).await.unwrap().unwrap();
            status.repair_attempts = spent;
            db.set_health(item.id, &status, Recheck::None)
                .await
                .unwrap();
        }
        let mutations = || {
            log.0
                .lock()
                .unwrap()
                .iter()
                .filter(|call| !call.starts_with("GET "))
                .cloned()
                .collect::<Vec<_>>()
        };
        let worker = Arc::clone(&health);
        let step = tokio::spawn(async move { worker.step().await.unwrap() });
        tokio::time::timeout(Duration::from_secs(10), gate.arrived.notified())
            .await
            .unwrap();
        let read = infinidysk_db::now_ms();
        gate.playing.store(true, Ordering::Relaxed);
        gate.release.notify_one();
        assert!(
            tokio::time::timeout(Duration::from_secs(10), step)
                .await
                .unwrap()
                .unwrap()
        );
        let (_, mut status) = db.health(item.id).await.unwrap().unwrap();
        assert_eq!(status.state, HealthState::Repairing, "{at}");
        assert!(
            (read + 73_000..=infinidysk_db::now_ms() + 73_000)
                .contains(&status.next_check.unwrap()),
            "{at}: {status:?}"
        );
        assert_eq!(status.repair_attempts, spent + i16::from(sent == 3), "{at}");
        assert_eq!(mutations(), CALLS[first..=sent], "{at}");
        let deadline = status.hidden_until;
        let accepted = db.hiding_replacement(item.id, arr, 0).await.unwrap();
        let known = queued.len() == 1;
        *gate.queued.lock().unwrap() = queued;

        gate.playing.store(false, Ordering::Relaxed);
        status.next_check = Some(0);
        db.set_health(item.id, &status, Recheck::None)
            .await
            .unwrap();
        assert!(health.step().await.unwrap());
        let (_, status) = db.health(item.id).await.unwrap().unwrap();
        assert_eq!(mutations(), CALLS[first..], "{at}");
        assert_eq!(status.state, HealthState::Hidden, "{at}: {status:?}");
        assert_eq!(status.repair_attempts, spent + 1, "{at}");
        if let Some(deadline) = deadline {
            assert_eq!(status.hidden_until, Some(deadline));
            assert_eq!(
                db.hiding_replacement(item.id, arr, 0).await.unwrap(),
                accepted
            );
            if known {
                let requested = deadline - 24 * 60 * 60 * 1_000;
                let queued =
                    |key| db.queued_replacement(item.id, arr, "episode", requested, Some(key));
                assert_eq!(queued("other").await.unwrap(), None);
                assert_eq!(queued("NEW").await.unwrap(), accepted);
            }
        }
        let history = db.item_checks(item.id, 10).await.unwrap();
        assert_eq!(
            history
                .iter()
                .filter(|c| c.repair == Repair::ReplacementRequested)
                .count(),
            1
        );
    }
}

/// The user asks for a repair while an automatic one reads the Arr's queue, which then
/// fails. The failure's retry an hour later does not postpone the request.
#[tokio::test(flavor = "multi_thread")]
async fn an_arr_error_does_not_postpone_a_repair_requested_meanwhile() {
    let (db, item, health, gate, _log, _server) = held_repair("postponed").await;
    gate.fail.store(true, Ordering::Relaxed);
    let step = tokio::spawn({
        let health = Arc::clone(&health);
        async move { health.step().await.unwrap() }
    });
    tokio::time::timeout(Duration::from_secs(15), gate.arrived.notified())
        .await
        .expect("the repair reads the queue");
    let requested = infinidysk_db::now_ms();
    assert!(health.request_repair(item.id).await.unwrap());
    gate.release.notify_one();
    assert!(step.await.unwrap());
    let (_, status) = db.health(item.id).await.unwrap().unwrap();
    assert_eq!(status.state, HealthState::Repairing);
    assert!(
        status.next_check.is_some_and(|due| due <= requested + 1000),
        "the request is due now, not after the retry: {:?}",
        status.next_check
    );
}

/// A file created while the repair still reads the Arr, before it asks for anything, is
/// not the replacement it asked for; a file created after the request is.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_created_before_the_request_does_not_claim_it() {
    let (db, item, health, gate, log, _server) = held_repair("before").await;
    let step = tokio::spawn({
        let health = Arc::clone(&health);
        async move { health.step().await.unwrap() }
    });
    tokio::time::timeout(Duration::from_secs(15), gate.arrived.notified())
        .await
        .expect("the repair reads the queue");
    let content = db.item(ItemId::CONTENT).await.unwrap().unwrap();
    let file = |name| Item::child(&content, name, infinidysk_core::ItemKind::Directory).unwrap();
    let unrelated = file("unrelated.mkv");
    db.insert(std::slice::from_ref(&unrelated), &[])
        .await
        .unwrap();
    // Each millisecond tells the files apart.
    tokio::time::sleep(Duration::from_millis(5)).await;
    gate.release.notify_one();
    assert!(step.await.unwrap());
    let calls = log.0.lock().unwrap().clone();
    let (_, status) = db.health(item.id).await.unwrap().unwrap();
    assert_eq!(status.state, HealthState::Hidden, "{calls:?}");
    let imported = |successor: ItemId| {
        infinidysk_health::replacement_imported(
            &db,
            uuid::Uuid::nil(),
            "episode",
            &[5],
            successor,
            "import",
        )
    };
    imported(unrelated.id).await.unwrap();
    assert!(!db.replacement_linked(item.id).await.unwrap());
    let successor = file("successor.mkv");
    db.insert(std::slice::from_ref(&successor), &[])
        .await
        .unwrap();
    imported(successor.id).await.unwrap();
    assert!(db.replacement_linked(item.id).await.unwrap());
}

/// The user asks for a repair while a check finds missing articles for the first time.
/// The check's result is not written, and neither is its message that a recheck follows
/// in 15 minutes.
#[tokio::test]
async fn a_superseded_check_publishes_no_recheck() {
    let (articles, len) = mkv("superseded-miss");
    let full = LoopbackServer::start(articles.clone()).await.unwrap();
    let (db, item, _) = import(&full, &articles, len).await;
    let mut gone = articles.clone();
    gone.remove(1);
    let partial = LoopbackServer::start(gone).await.unwrap();
    let (_arr_tx, arr) = watch::channel(Vec::new());
    let (_settings_tx, settings) = watch::channel(Settings::default());
    let health = Health::new(db.clone(), client(&partial), arr, settings).unwrap();
    let (_, mut status) = db.health(item.id).await.unwrap().unwrap();
    status.state = HealthState::Healthy;
    status.next_check = Some(0);
    db.set_health(item.id, &status, Recheck::None)
        .await
        .unwrap();
    let checks = db.item_checks(item.id, 10).await.unwrap().len();
    let (arrived, release) = partial.hold_article(&articles[0].message_id);
    let checking = tokio::spawn(async move { health.step().await.unwrap() });
    tokio::time::timeout(Duration::from_secs(2), arrived)
        .await
        .unwrap()
        .unwrap();
    assert!(
        db.request_repair(item.id, infinidysk_db::now_ms())
            .await
            .unwrap()
    );
    release.send(()).unwrap();
    assert!(checking.await.unwrap());
    let (_, after) = db.health(item.id).await.unwrap().unwrap();
    assert_eq!(after.state, HealthState::Repairing);
    let rows = db.item_checks(item.id, 10).await.unwrap();
    assert_eq!(rows.len(), checks, "{rows:?}");
}

/// The user asks for a repair while an automatic one is at the Arr, which then deletes
/// and searches. That step hides nothing and records nothing: the request keeps its
/// state and is due at once. Its own repair then finds the replacement and hides the
/// file, so the history has one row for the request.
#[tokio::test(flavor = "multi_thread")]
async fn a_repair_requested_during_the_arr_calls_is_not_hidden_away() {
    let (db, item, health, gate, log, _server) = held_repair("requested").await;
    let step = tokio::spawn({
        let health = Arc::clone(&health);
        async move { health.step().await.unwrap() }
    });
    tokio::time::timeout(Duration::from_secs(15), gate.arrived.notified())
        .await
        .expect("the repair reads the queue");
    let (_, read) = db.health(item.id).await.unwrap().unwrap();
    let requested = infinidysk_db::now_ms();
    assert!(health.request_repair(item.id).await.unwrap());
    gate.release.notify_one();
    assert!(step.await.unwrap());

    let calls = log.0.lock().unwrap().clone();
    assert!(
        calls.contains(&"DELETE /api/v3/episodefile/7".to_owned()),
        "the automatic repair asked the Arr: {calls:?}"
    );
    let (_, status) = db.health(item.id).await.unwrap().unwrap();
    assert_eq!(status.state, HealthState::Repairing, "{calls:?}");
    assert_eq!(status.repair_request, read.repair_request + 1);
    assert!(
        status.next_check.is_some_and(|due| due <= requested + 1000),
        "the request is due now: {:?}",
        status.next_check
    );
    let requests = |db: Db| async move {
        let checks = db.item_checks(item.id, 20).await.unwrap();
        let asked = |c: &&infinidysk_db::HealthCheck| c.repair == Repair::ReplacementRequested;
        checks.iter().filter(asked).count()
    };
    assert_eq!(requests(db.clone()).await, 0, "nothing is recorded yet");
    // The Arr was asked, so its release is refused already.
    let rejected = |db: Db| async move {
        let now = infinidysk_db::now_ms();
        db.rejected_releases(now).await.unwrap().len()
    };
    assert_eq!(rejected(db.clone()).await, 1);

    // The requested repair runs next and finds the file the Arr replaced.
    assert!(health.step().await.unwrap());
    let (_, status) = db.health(item.id).await.unwrap().unwrap();
    assert_eq!(status.state, HealthState::Hidden);
    assert_eq!(requests(db.clone()).await, 1, "recorded once");
    assert_eq!(
        rejected(db.clone()).await,
        1,
        "the second hide remembers the release once"
    );
    let deletes = |c: &&String| c.starts_with("DELETE ");
    assert_eq!(
        log.0.lock().unwrap().iter().filter(deletes).count(),
        1,
        "nothing is asked twice"
    );
}

/// The Arr's search outlasts the repair's wait, so the attempt still waits for the Arr's
/// grab when the Arr imports the replacement, and that import links nothing. The next
/// step finds the file replaced, reads the download of the Arr's file from its history
/// and links that download's file, so the outcome is known.
#[tokio::test(flavor = "multi_thread")]
async fn a_replacement_imported_during_an_open_grab_wait_is_linked() {
    outlasted_wait(false).await;
}

/// As above, while the Arr's history does not name the download of its file: no other
/// import of the episode is taken for it. A look whose history read fails keeps the file
/// hidden, so its outcome is not lost with it. Once the history names the download, the
/// hourly look at the hidden file links it before deleting the file.
#[tokio::test(flavor = "multi_thread")]
async fn an_open_grab_wait_links_only_the_download_the_arr_names() {
    outlasted_wait(true).await;
}

async fn outlasted_wait(late: bool) {
    type Flags = (Arc<AtomicBool>, Arc<AtomicBool>);
    // `log.1` is set once the Arr imported the replacement, file 8.
    async fn arr(
        State((log, (named, failing))): State<(Log, Flags)>,
        req: Request,
    ) -> axum::response::Response {
        use axum::response::IntoResponse as _;
        let call = format!("{} {}", req.method(), req.uri());
        let query = req.uri().query().unwrap_or_default();
        let imported = log.1.load(Ordering::Relaxed);
        // Only the read of the download behind the Arr's file fails.
        if req.uri().path() == "/api/v3/history"
            && query.contains("episodeId=5")
            && failing.load(Ordering::Relaxed)
        {
            log.0.lock().unwrap().push(format!("503 {call}"));
            return axum::http::StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
        let answer = match req.uri().path() {
            "/api/v3/command" if req.method() == "GET" => {
                let status = if imported { "completed" } else { "started" };
                json!([{ "id": 1, "name": "EpisodeSearch", "status": status,
                         "body": { "episodeIds": [5] } }])
            }
            "/api/v3/history"
                if named.load(Ordering::Relaxed)
                    && query.contains("eventType=3")
                    && query.contains("episodeId=5") =>
            {
                // An earlier file had the same path; its record names another file.
                json!({ "records": [{
                    "id": 51, "episodeId": 5, "downloadId": "earlier",
                    "data": {
                        "droppedPath": "/data/tv/earlier/b.mkv",
                        "importedPath": "/tv/Show/b.mkv",
                        "fileId": "6",
                    },
                }, {
                    "id": 50, "episodeId": 5, "downloadId": "New",
                    "data": {
                        "droppedPath": "/data/tv/new/b.mkv",
                        "importedPath": "/tv/Show/b.mkv",
                        "fileId": "8",
                    },
                }]})
            }
            _ => return sonarr(State(log), req).await.into_response(),
        };
        log.0.lock().unwrap().push(call);
        Json(answer).into_response()
    }
    let (articles, len) = mkv("w");
    let server = LoopbackServer::start(articles.clone()).await.unwrap();
    let (db, item, job) = import(&server, &articles, len).await;
    db.record_owner(
        uuid::Uuid::nil(),
        item.id,
        Some(7),
        "/tv/Show/S01E01.strm",
        Some(job),
    )
    .await
    .unwrap();
    let log: Log = Arc::default();
    let named = Arc::new(AtomicBool::new(!late));
    let failing = Arc::new(AtomicBool::new(false));
    let arr = serve_arr(
        axum::Router::new()
            .fallback(arr)
            .with_state((Arc::clone(&log), (Arc::clone(&named), Arc::clone(&failing)))),
    )
    .await;
    let (_settings_tx, settings) = watch::channel(Settings::default());
    let health = Health::new(db.clone(), client(&server), arr, settings)
        .unwrap()
        .with_arr_wait(Duration::from_secs(1));

    // The blocklist goes out, and the Arr still searches when the wait ends.
    let status = repair_once(&db, &health, item.id).await;
    let calls = log.0.lock().unwrap().clone();
    assert_eq!(status.state, HealthState::Repairing, "{calls:?}");
    assert!(
        calls
            .iter()
            .any(|c| c.starts_with("POST /api/v3/history/failed/")),
        "{calls:?}"
    );
    let waiting = db
        .waiting_replacement(item.id, uuid::Uuid::nil())
        .await
        .unwrap();
    assert!(waiting.is_some(), "the attempt waits for the grab");

    // The Arr imports what its search grabbed; the file passed its check.
    log.1.store(true, Ordering::Relaxed);
    let content = db.item(ItemId::CONTENT).await.unwrap().unwrap();
    let successor = Item::child(&content, "new.mkv", infinidysk_core::ItemKind::Directory).unwrap();
    db.insert(std::slice::from_ref(&successor), &[])
        .await
        .unwrap();
    db.report_replacement(
        successor.id,
        HealthResult::Healthy,
        |_| "unused".to_owned(),
        infinidysk_db::now_ms(),
    )
    .await
    .unwrap();
    infinidysk_health::replacement_imported(
        &db,
        uuid::Uuid::nil(),
        "episode",
        &[5],
        successor.id,
        "new",
    )
    .await
    .unwrap();
    assert!(
        !db.replacement_linked(item.id).await.unwrap(),
        "no import links an attempt that waits"
    );

    let status = repair_once(&db, &health, item.id).await;
    let calls = log.0.lock().unwrap().clone();
    assert_eq!(status.state, HealthState::Hidden, "{calls:?}");
    assert!(
        !calls.iter().any(|c| c.starts_with("DELETE ")),
        "a file the Arr replaced asks for nothing: {calls:?}"
    );
    let passed = "Replacement passed its sampled health check: /content/new.mkv";
    if !late {
        assert!(db.replacement_linked(item.id).await.unwrap(), "{calls:?}");
        let latest = db.item_checks(item.id, 1).await.unwrap().remove(0);
        assert_eq!(
            (latest.result, latest.repair, latest.message.as_deref()),
            (HealthResult::Healthy, Repair::Replaced, Some(passed))
        );
        return;
    }
    assert!(
        !db.replacement_linked(item.id).await.unwrap(),
        "an import the Arr does not name is not taken for its file: {calls:?}"
    );

    // The hourly look at the hidden file cannot read the Arr's history, which by then
    // names the download: the file stays hidden until it can.
    named.store(true, Ordering::Relaxed);
    let look = || async {
        let (_, mut status) = db.health(item.id).await.unwrap().unwrap();
        status.next_check = Some(0);
        db.set_health(item.id, &status, Recheck::None)
            .await
            .unwrap();
        assert!(health.step().await.unwrap());
    };
    failing.store(true, Ordering::Relaxed);
    look().await;
    let calls = log.0.lock().unwrap().clone();
    assert!(
        calls
            .iter()
            .any(|c| c.starts_with("503 GET /api/v3/history")),
        "{calls:?}"
    );
    let (_, status) = db.health(item.id).await.unwrap().unwrap();
    assert_eq!(status.state, HealthState::Hidden, "{calls:?}");
    assert!(!db.replacement_linked(item.id).await.unwrap(), "{calls:?}");

    // The next look reads it.
    failing.store(false, Ordering::Relaxed);
    look().await;
    assert!(db.item(item.id).await.unwrap().is_none());
    let messages: Vec<String> = db
        .item_checks(item.id, 3)
        .await
        .unwrap()
        .into_iter()
        .filter(|c| c.repair == Repair::Replaced)
        .filter_map(|c| c.message)
        .collect();
    assert_eq!(messages, ["sonarr imported a replacement", passed]);
}

/// The first request's delete goes through and its search fails. The repair's attempt
/// stays unfinished, so the next step continues it: it sends only the search, with no
/// second blocklist or delete, and needs no room under the limit, which is full by then.
#[tokio::test(flavor = "multi_thread")]
async fn a_repair_whose_search_failed_searches_on_its_own_attempt() {
    async fn arr(
        State((log, fail)): State<(Log, Arc<AtomicBool>)>,
        req: Request,
    ) -> axum::response::Response {
        use axum::response::IntoResponse as _;
        let call = format!("{} {}", req.method(), req.uri());
        // Once deleted, the episode has no file.
        if call == "GET /api/v3/episode/5" && log.1.load(Ordering::Relaxed) {
            return Json(json!({ "episodeFileId": 0 })).into_response();
        }
        if call == "GET /api/v3/command" {
            return Json(json!([])).into_response();
        }
        if call == "POST /api/v3/command" && fail.swap(false, Ordering::Relaxed) {
            log.0.lock().unwrap().push(format!("503 {call}"));
            return axum::http::StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
        sonarr(State(log), req).await.into_response()
    }
    let (articles, len) = mkv("s");
    let server = LoopbackServer::start(articles.clone()).await.unwrap();
    let (db, item, job) = import(&server, &articles, len).await;
    db.record_owner(
        uuid::Uuid::nil(),
        item.id,
        Some(7),
        "/tv/Show/S01E01.strm",
        Some(job),
    )
    .await
    .unwrap();
    let log: Log = Arc::default();
    let fail = Arc::new(AtomicBool::new(true));
    let arr = serve_arr(
        axum::Router::new()
            .fallback(arr)
            .with_state((Arc::clone(&log), Arc::clone(&fail))),
    )
    .await;
    let (_settings_tx, settings) = watch::channel(Settings::default());
    let health = Health::new(db.clone(), client(&server), arr, settings)
        .unwrap()
        .with_arr_wait(Duration::from_secs(1));
    let count = |f: &dyn Fn(&str) -> bool| log.0.lock().unwrap().iter().filter(|c| f(c)).count();
    let blocklist = |c: &str| c.starts_with("POST /api/v3/history/failed/");
    let delete = |c: &str| c == "DELETE /api/v3/episodefile/7";
    let search = |c: &str| c == "POST /api/v3/command";

    let status = repair_once(&db, &health, item.id).await;
    let calls = log.0.lock().unwrap().clone();
    assert_eq!(status.state, HealthState::Repairing, "{calls:?}");
    assert_eq!(
        (count(&blocklist), count(&delete), count(&search)),
        (1, 1, 0),
        "{calls:?}"
    );
    // The request charged the episode once; other repairs fill the rest of its limit.
    let now = infinidysk_db::now_ms();
    while let infinidysk_db::replacements::Admission::Allowed { attempt, .. } = db
        .begin_replacement(
            ItemId::new(),
            "/p",
            uuid::Uuid::nil(),
            "episode",
            &[5],
            false,
            now,
        )
        .await
        .unwrap()
    {
        db.requested_replacement(attempt, now).await.unwrap();
    }

    let status = repair_once(&db, &health, item.id).await;
    let calls = log.0.lock().unwrap().clone();
    assert_eq!(status.state, HealthState::Hidden, "{calls:?}");
    assert_eq!(
        (count(&blocklist), count(&delete), count(&search)),
        (1, 1, 1),
        "{calls:?}"
    );
}

/// The import of a replacement linked it to the file it replaced, but the report of its
/// check did not follow (the webhook stopped after the link). The hourly look at the
/// hidden file reports the outcome before it deletes the file.
#[tokio::test(flavor = "multi_thread")]
async fn a_linked_replacement_reports_before_the_replaced_file_is_deleted() {
    let (articles, len) = mkv("u");
    let server = LoopbackServer::start(articles.clone()).await.unwrap();
    let (db, item, job) = import(&server, &articles, len).await;
    db.record_owner(
        uuid::Uuid::nil(),
        item.id,
        Some(7),
        "/tv/Show/S01E01.strm",
        Some(job),
    )
    .await
    .unwrap();
    let (log, arr) = fake_sonarr().await;
    let (_settings_tx, settings) = watch::channel(Settings::default());
    let health = Health::new(db.clone(), client(&server), arr, settings)
        .unwrap()
        .with_arr_wait(Duration::ZERO);
    let status = repair_once(&db, &health, item.id).await;
    let calls = log.0.lock().unwrap().clone();
    assert_eq!(status.state, HealthState::Hidden, "{calls:?}");

    // The replacement arrives after the request and passes its check; it is linked, and
    // nothing reports.
    tokio::time::sleep(Duration::from_millis(5)).await;
    let content = db.item(ItemId::CONTENT).await.unwrap().unwrap();
    let successor = Item::child(&content, "new.mkv", infinidysk_core::ItemKind::Directory).unwrap();
    db.insert(std::slice::from_ref(&successor), &[])
        .await
        .unwrap();
    db.report_replacement(
        successor.id,
        HealthResult::Healthy,
        |_| "unused".to_owned(),
        infinidysk_db::now_ms(),
    )
    .await
    .unwrap();
    let linked = db
        .link_replacement(
            uuid::Uuid::nil(),
            "episode",
            &[5],
            successor.id,
            successor.created_at,
            "new",
        )
        .await
        .unwrap();
    assert_eq!(linked.len(), 1, "{calls:?}");

    let (_, mut status) = db.health(item.id).await.unwrap().unwrap();
    status.next_check = Some(0);
    db.set_health(item.id, &status, Recheck::None)
        .await
        .unwrap();
    assert!(health.step().await.unwrap());
    assert!(db.item(item.id).await.unwrap().is_none());
    let messages: Vec<String> = db
        .item_checks(item.id, 3)
        .await
        .unwrap()
        .into_iter()
        .filter(|c| c.repair == Repair::Replaced)
        .filter_map(|c| c.message)
        .collect();
    assert_eq!(
        messages,
        [
            "sonarr imported a replacement",
            "Replacement passed its sampled health check: /content/new.mkv"
        ]
    );
}

/// Moves `item` to `action_needed` with `attempts` of its repair budget spent.
async fn needs_action(db: &Db, item: &Item, attempts: i16) {
    let (_, mut status) = db.health(item.id).await.unwrap().unwrap();
    status.state = HealthState::ActionNeeded;
    status.repair_attempts = attempts;
    db.set_health(item.id, &status, Recheck::None)
        .await
        .unwrap();
}

/// "Try another replacement" from Needs action with automatic repair off gives up again at
/// once and says why; a file that recovered meanwhile is not repaired.
#[tokio::test(flavor = "multi_thread")]
async fn a_replacement_requested_with_automatic_repair_off_needs_action_again() {
    use infinidysk_db::Guarded;
    let (articles, len) = mkv("off");
    let server = LoopbackServer::start(articles.clone()).await.unwrap();
    let (db, item, _) = import(&server, &articles, len).await;
    let (calls, arr) = fake_sonarr().await;
    let (_settings_tx, settings) = watch::channel(Settings {
        auto_repair: false,
        ..Settings::default()
    });
    let health = Health::new(db.clone(), client(&server), arr, settings).unwrap();
    assert_eq!(
        health.repair_action_needed(item.id).await.unwrap(),
        Guarded::LeftState,
        "a file that does not need action is not repaired"
    );
    needs_action(&db, &item, 0).await;

    assert_eq!(
        health.repair_action_needed(item.id).await.unwrap(),
        Guarded::Applied
    );
    assert!(health.step().await.unwrap());

    let (_, status) = db.health(item.id).await.unwrap().unwrap();
    assert_eq!(status.state, HealthState::ActionNeeded);
    let checks = db.item_checks(item.id, 1).await.unwrap();
    assert_eq!(
        (checks[0].repair, checks[0].message.as_deref()),
        (Repair::ActionNeeded, Some("automatic repair is off"))
    );
    assert!(calls.0.lock().unwrap().is_empty(), "no Arr was asked");
}

#[tokio::test]
async fn an_unowned_file_is_kept_after_its_par2_repair_failed() {
    for terminal in [5, 6] {
        let (articles, len) = mkv("startup");
        let server = LoopbackServer::start(articles.clone()).await.unwrap();
        let (db, item, _) = import(&server, &articles, len).await;
        let owner = infinidysk_db::repair::Owner::Item(item.id);
        db.request_par2(owner, false, 1).await.unwrap().unwrap();
        let claim = db.claim_par2(1).await.unwrap().unwrap().claim();
        db.finish_par2(claim, terminal, "", 0, 0, 2, None, 0)
            .await
            .unwrap();
        let (_arr_tx, arr) = watch::channel(vec![]);
        let (_tx, settings) = watch::channel(Settings::default());
        let health = Health::new(db.clone(), client(&server), arr, settings)
            .unwrap()
            .with_par2()
            .with_repair_delay(|_, manual| (!manual).then_some(Duration::from_mins(15)));
        let (_, mut status) = db.health(item.id).await.unwrap().unwrap();
        status.state = HealthState::Repairing;
        status.next_check = Some(0);
        status.last_check = Some(1);
        db.set_health(item.id, &status, Recheck::None)
            .await
            .unwrap();
        assert!(health.step().await.unwrap());
        let (_, mut checked) = db.health(item.id).await.unwrap().unwrap();
        assert_eq!(checked.state, HealthState::Unchecked);
        // Damage was confirmed after the PAR2 result. The file must stay.
        checked.last_check = Some(3);
        checked.state = HealthState::Repairing;
        checked.next_check = Some(0);
        db.set_health(item.id, &checked, checked.recheck)
            .await
            .unwrap();
        assert!(health.step().await.unwrap());
        let (_, held) = db.health(item.id).await.unwrap().unwrap();
        assert_eq!(held.state, HealthState::ActionNeeded);
        assert_eq!(held.repair_attempts, 0);
        assert!(held.next_check.unwrap() > infinidysk_db::now_ms());
        assert!(health.request_repair(item.id).await.unwrap());
        assert!(health.step().await.unwrap());
        let (_, kept) = db.health(item.id).await.unwrap().unwrap();
        assert_eq!(kept.state, HealthState::ActionNeeded);
    }
}

/// A re-check from Needs action resets the repair budget, so a file that is still broken
/// and that no Arr imported goes through repair again and, with the default setting, is
/// deleted.
#[tokio::test(flavor = "multi_thread")]
async fn a_recheck_of_a_broken_unowned_file_that_needs_action_can_delete_it() {
    use infinidysk_db::Guarded;
    let (articles, len) = mkv("unowned");
    let full = LoopbackServer::start(articles.clone()).await.unwrap();
    let (db, item, _) = import(&full, &articles, len).await;
    needs_action(&db, &item, 3).await;
    let empty = LoopbackServer::start(Vec::new()).await.unwrap();
    let (_arr_tx, arr) = watch::channel(Vec::new());
    let (_settings_tx, settings) = watch::channel(Settings::default());
    let health = Health::new(db.clone(), client(&empty), arr, settings).unwrap();

    assert_eq!(
        health.recheck_action_needed(item.id).await.unwrap(),
        Guarded::Applied
    );
    assert!(health.step().await.unwrap());
    let (_, mut status) = db.health(item.id).await.unwrap().unwrap();
    assert_eq!(status.state, HealthState::Suspect);
    // The confirming check is due 15 minutes after the first miss.
    status.suspect_since = Some(infinidysk_db::now_ms() - 16 * 60 * 1000);
    status.next_check = Some(0);
    db.set_health(item.id, &status, Recheck::None)
        .await
        .unwrap();
    assert!(health.step().await.unwrap());
    assert_eq!(
        db.health(item.id).await.unwrap().unwrap().1.state,
        HealthState::Repairing
    );
    assert!(health.step().await.unwrap());

    assert!(db.item(item.id).await.unwrap().is_none());
    let checks = db.item_checks(item.id, 1).await.unwrap();
    assert_eq!(checks[0].repair, Repair::Deleted);
}

/// A check from Explorer starts a file that needs action over with one check, without
/// recording a request; a file that is gone is reported as gone.
#[tokio::test(flavor = "multi_thread")]
async fn an_explorer_check_of_a_file_that_needs_action_runs_once() {
    let (articles, len) = mkv("explorer");
    let server = LoopbackServer::start(articles.clone()).await.unwrap();
    let (db, item, _) = import(&server, &articles, len).await;
    needs_action(&db, &item, 3).await;
    let (_arr_tx, arr) = watch::channel(Vec::new());
    let (_settings_tx, settings) = watch::channel(Settings::default());
    let health = Health::new(db.clone(), client(&server), arr, settings).unwrap();

    assert!(health.request_check(item.id).await.unwrap());
    let (_, status) = db.health(item.id).await.unwrap().unwrap();
    assert_eq!(
        (status.state, status.repair_attempts),
        (HealthState::Unchecked, 0)
    );
    assert!(health.step().await.unwrap());
    assert_eq!(
        db.health(item.id).await.unwrap().unwrap().1.state,
        HealthState::Healthy
    );
    assert!(!health.step().await.unwrap(), "nothing else is due");
    assert_eq!(db.awaiting_user_action().await.unwrap(), 0);

    assert!(!health.request_check(ItemId::new()).await.unwrap());
}

/// With PAR2 on, a file whose repair budget is spent is repaired with PAR2, never judged
/// unowned and deleted.
#[tokio::test]
async fn a_replacement_requested_for_a_file_with_its_budget_spent_tries_par2() {
    use infinidysk_db::Guarded;
    let (articles, len) = mkv("spent-par2");
    let server = LoopbackServer::start(articles.clone()).await.unwrap();
    let (db, item, _) = import(&server, &articles, len).await;
    needs_action(&db, &item, 3).await;
    let (_arr_tx, arr) = watch::channel(Vec::new());
    let (_settings_tx, settings) = watch::channel(Settings::default());
    let health = Health::new(db.clone(), client(&server), arr, settings)
        .unwrap()
        .with_par2();

    assert_eq!(
        health.repair_action_needed(item.id).await.unwrap(),
        Guarded::Applied
    );
    assert!(health.step().await.unwrap());

    assert!(db.item(item.id).await.unwrap().is_some());
    let (_, status) = db.health(item.id).await.unwrap().unwrap();
    assert_eq!(status.state, HealthState::Repairing);
    let job = db
        .par2_result(infinidysk_db::repair::Owner::Item(item.id), false)
        .await
        .unwrap();
    assert!(job.is_some(), "a PAR2 repair was requested");
}

#[tokio::test(flavor = "multi_thread")]
async fn sportarr_category_protects_a_download_before_link_adoption() {
    let (articles, len) = mkv("s");
    let server = LoopbackServer::start(articles.clone()).await.unwrap();
    for (owns, expected) in [
        (CategoryMatch::Pending, Some((HealthState::Repairing, 0))),
        (
            CategoryMatch::Failed("wrong app".into()),
            Some((HealthState::Repairing, 1)),
        ),
        (CategoryMatch::Owned, Some((HealthState::ActionNeeded, 0))),
        (CategoryMatch::Other, None),
    ] {
        let (db, item, _) = import(&server, &articles, len).await;
        let (_tx, arr) = watch::channel(vec![Arr {
            id: uuid::Uuid::nil(),
            name: "sports".into(),
            profile: Profile::Sportarr,
            url: "http://127.0.0.1:9".into(),
            api_key: "test".into(),
        }]);
        let (_settings_tx, settings) = watch::channel(Settings::default());
        let health = Health::new(db.clone(), client(&server), arr, settings)
            .unwrap()
            .with_category_owner(move |_, folder| {
                assert_eq!(folder, "tv");
                owns.clone()
            });
        assert!(health.request_repair(item.id).await.unwrap());
        assert!(health.step().await.unwrap());
        assert_eq!(
            db.health(item.id)
                .await
                .unwrap()
                .map(|(_, status)| (status.state, status.repair_attempts)),
            expected
        );
        if expected == Some((HealthState::Repairing, 1)) {
            for _ in 0..2 {
                let (_, mut status) = db.health(item.id).await.unwrap().unwrap();
                status.next_check = Some(0);
                db.set_health(item.id, &status, Recheck::None)
                    .await
                    .unwrap();
                assert!(health.step().await.unwrap());
            }
            let (_, status) = db.health(item.id).await.unwrap().unwrap();
            assert_eq!(status.state, HealthState::ActionNeeded);
            let checks = db
                .health_checks(infinidysk_db::HealthFilter::default(), 10)
                .await
                .unwrap();
            assert!(
                checks
                    .iter()
                    .any(|(check, _)| check.repair == Repair::ActionNeeded
                        && check.message.as_deref() == Some("sports discovery failed: wrong app"))
            );
        }
        assert_eq!(
            db.owner_instances(item.id).await.unwrap(),
            Vec::<uuid::Uuid>::new()
        );
    }
}

type Signals = Arc<Mutex<Vec<(ItemId, String, bool)>>>;

/// `health` with an action observer that records every call, in order, into `signals`.
fn observed(health: Health, signals: &Signals) -> Health {
    let signals = Arc::clone(signals);
    health.with_action_observer(move |item, needed| {
        signals
            .lock()
            .unwrap()
            .push((item.id, item.name.clone(), needed));
    })
}

/// Makes `item` due now in the state it has.
async fn due(db: &Db, item: &Item) {
    let (_, mut status) = db.health(item.id).await.unwrap().unwrap();
    status.next_check = Some(0);
    db.set_health(item.id, &status, Recheck::None)
        .await
        .unwrap();
}

/// A file is reported once when health gives up on it and once when a check finds it
/// usable again; rechecks that keep either state report nothing.
#[tokio::test(flavor = "multi_thread")]
async fn the_action_observer_hears_a_file_enter_and_leave_action_needed() {
    let (articles, len) = mkv("observed");
    let full = LoopbackServer::start(articles.clone()).await.unwrap();
    let empty = LoopbackServer::start(Vec::new()).await.unwrap();
    let (db, item, _) = import(&full, &articles, len).await;
    let signals = Signals::default();
    let (_arr_tx, arr) = watch::channel(Vec::new());
    let (_settings_tx, settings) = watch::channel(Settings {
        auto_repair: false,
        ..Settings::default()
    });
    let broken = observed(
        Health::new(db.clone(), client(&empty), arr.clone(), settings.clone()).unwrap(),
        &signals,
    );
    let good = observed(
        Health::new(db.clone(), client(&full), arr, settings).unwrap(),
        &signals,
    );

    let (_, mut status) = db.health(item.id).await.unwrap().unwrap();
    status.state = HealthState::Repairing;
    status.next_check = Some(0);
    db.set_health(item.id, &status, Recheck::None)
        .await
        .unwrap();
    assert!(broken.step().await.unwrap());
    assert_eq!(
        db.health(item.id).await.unwrap().unwrap().1.state,
        HealthState::ActionNeeded
    );
    assert_eq!(
        *signals.lock().unwrap(),
        [(item.id, item.name.clone(), true)]
    );

    // A daily check that still misses keeps the file where it is.
    due(&db, &item).await;
    assert!(broken.step().await.unwrap());
    let (_, still) = db.health(item.id).await.unwrap().unwrap();
    assert_eq!(still.state, HealthState::ActionNeeded);
    assert!(still.last_check.is_some(), "the check ran");
    assert_eq!(
        *signals.lock().unwrap(),
        [(item.id, item.name.clone(), true)]
    );

    due(&db, &item).await;
    assert!(good.step().await.unwrap());
    assert_eq!(
        db.health(item.id).await.unwrap().unwrap().1.state,
        HealthState::Healthy
    );
    assert_eq!(
        *signals.lock().unwrap(),
        [
            (item.id, item.name.clone(), true),
            (item.id, item.name.clone(), false)
        ]
    );

    // A routine check of a healthy file is no recovery.
    due(&db, &item).await;
    assert!(good.step().await.unwrap());
    assert_eq!(signals.lock().unwrap().len(), 2);
}

/// A user's recheck or repair request moves a file out of `action_needed` without a
/// check confirming it, so neither it nor the check after it is reported.
#[tokio::test(flavor = "multi_thread")]
async fn the_action_observer_ignores_requests_that_restart_a_file() {
    use infinidysk_db::Guarded;
    let (articles, len) = mkv("observed-requests");
    let server = LoopbackServer::start(articles.clone()).await.unwrap();
    let (db, item, _) = import(&server, &articles, len).await;
    needs_action(&db, &item, 3).await;
    let signals = Signals::default();
    let (_arr_tx, arr) = watch::channel(Vec::new());
    let (_settings_tx, settings) = watch::channel(Settings::default());
    let health = observed(
        Health::new(db.clone(), client(&server), arr, settings).unwrap(),
        &signals,
    );

    assert_eq!(
        health.recheck_action_needed(item.id).await.unwrap(),
        Guarded::Applied
    );
    assert!(health.step().await.unwrap());
    assert_eq!(
        db.health(item.id).await.unwrap().unwrap().1.state,
        HealthState::Healthy
    );

    needs_action(&db, &item, 0).await;
    assert_eq!(
        health.repair_action_needed(item.id).await.unwrap(),
        Guarded::Applied
    );
    assert_eq!(
        db.health(item.id).await.unwrap().unwrap().1.state,
        HealthState::Repairing
    );
    assert!(signals.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_playback_report_of_a_shifted_run_queues_one_repair_during_confirmation() {
    let mut data = vec![1; 5 * ARTICLE];
    data[..4].copy_from_slice(&[0x1a, 0x45, 0xdf, 0xa3]);
    let mut parts = post("repost", "a.mkv", &data, ARTICLE);
    let mut extra = parts[4].clone();
    extra.message_id = "extra@test".to_owned();
    parts.remove(2);
    parts.insert(1, extra);
    let server = LoopbackServer::start(parts.clone()).await.unwrap();
    let (db, item, _) = import(&server, &parts, data.len()).await;
    let (calls, arr) = fake_sonarr().await;
    let (_tx, settings) = watch::channel(Settings::default());
    let health = Health::new(db.clone(), client(&server), arr, settings).unwrap();
    let owner = infinidysk_db::repair::Owner::Item(item.id);
    health.report(item.id, &[], &[1, 2]).await.unwrap();
    assert!(health.step().await.unwrap());
    assert!(db.par2_result(owner, false).await.unwrap().is_none());
    assert_eq!(
        db.health(item.id).await.unwrap().unwrap().1.state,
        HealthState::Suspect
    );

    let health = health.with_par2();
    let mut job = None;
    for _ in 0..2 {
        health.report(item.id, &[], &[1, 2]).await.unwrap();
        assert!(health.step().await.unwrap());
        let (_, status) = db.health(item.id).await.unwrap().unwrap();
        assert_eq!(status.state, HealthState::Suspect);
        let repair = db.par2_result(owner, false).await.unwrap().unwrap();
        assert_eq!(repair.state, 0);
        assert_eq!(*job.get_or_insert(repair.id), repair.id);
    }
    assert!(calls.0.lock().unwrap().is_empty());
}

/// PAR2 repaired the file after Health found it broken. The old verdict must not make the
/// Arr replace it, unless a user asks for a replacement.
#[tokio::test]
async fn a_repair_that_ended_after_the_verdict_is_checked_before_the_arr_is_asked() {
    // Answers like `sonarr` after a delete whose search was never sent.
    async fn without_file(log: State<Log>, req: Request) -> Json<Value> {
        let episode = req.uri().path() == "/api/v3/episode/5";
        let answer = sonarr(log, req).await;
        if episode {
            return Json(json!({ "episodeFileId": 0 }));
        }
        answer
    }
    for (par2, repaired, asked, file, attempts) in [
        (true, true, false, Some(7), 0),
        (false, true, false, Some(7), 0),
        (true, false, false, Some(7), 0),
        (true, true, true, Some(7), 0),
        (true, true, false, None, 0),
        // The Arr already imported another file, so this repair ends without a search.
        (true, true, false, Some(8), 0),
        // With the budget spent, no search is owed.
        (false, true, false, None, 3),
    ] {
        let (articles, len) = mkv("verdict");
        let server = LoopbackServer::start(articles.clone()).await.unwrap();
        let (db, item, job) = import(&server, &articles, len).await;
        let path = "/tv/Show/S01E01.strm";
        db.record_owner(uuid::Uuid::nil(), item.id, Some(7), path, Some(job))
            .await
            .unwrap();
        let (_, mut status) = db.health(item.id).await.unwrap().unwrap();
        status.state = HealthState::Repairing;
        status.last_check = Some(1);
        status.next_check = Some(0);
        status.repair_attempts = attempts;
        db.set_health(item.id, &status, Recheck::None)
            .await
            .unwrap();
        if repaired {
            let owner = infinidysk_db::repair::Owner::Item(item.id);
            db.request_par2(owner, false, 2).await.unwrap().unwrap();
            let claim = db.claim_par2(2).await.unwrap().unwrap().claim();
            db.finish_par2(claim, 3, "", 0, 0, 3, None, 0)
                .await
                .unwrap();
        }
        let (calls, mut arr) = fake_sonarr().await;
        calls.1.store(file == Some(8), Ordering::Relaxed);
        if file.is_none() {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let mut instance = arr.borrow()[0].clone();
            instance.url = format!("http://{}", listener.local_addr().unwrap());
            arr = watch::channel(vec![instance]).1;
            let app = axum::Router::new()
                .fallback(without_file)
                .with_state(Arc::clone(&calls));
            tokio::spawn(async move { axum::serve(listener, app).await });
        }
        let (_tx, settings) = watch::channel(Settings::default());
        let mut health = Health::new(db.clone(), client(&server), arr, settings)
            .unwrap()
            .with_arr_wait(Duration::ZERO);
        if par2 {
            health = health.with_par2();
        }
        if asked {
            assert!(health.request_repair(item.id).await.unwrap());
        }
        assert!(health.step().await.unwrap());
        let state = db.health(item.id).await.unwrap().unwrap().1.state;
        let replaced = calls
            .0
            .lock()
            .unwrap()
            .iter()
            .any(|c| !c.starts_with("GET"));
        let expected = if file == Some(8) {
            (HealthState::Hidden, false)
        } else if repaired && !asked && (file.is_some() || attempts == 3) {
            (HealthState::Unchecked, false)
        } else {
            (HealthState::Hidden, true)
        };
        assert_eq!(
            (state, replaced),
            expected,
            "par2={par2} repaired={repaired} asked={asked} file={file:?} attempts={attempts}"
        );
    }
}

/// The default setting deletes a broken file no Arr owns. A file with a PAR2 job is kept,
/// also when PAR2 is off, and when the job ends while Health asks the Arr for the owner.
#[tokio::test]
async fn an_unowned_file_with_a_par2_job_is_never_deleted() {
    async fn repair_fails(
        State((db, item)): State<(Db, infinidysk_core::ItemId)>,
        _: Request,
    ) -> Json<Value> {
        let owner = infinidysk_db::repair::Owner::Item(item);
        if db.par2_result(owner, false).await.unwrap().is_none() {
            let now = infinidysk_db::now_ms();
            db.request_par2(owner, false, now).await.unwrap().unwrap();
            let claim = db.claim_par2(now).await.unwrap().unwrap().claim();
            db.finish_par2(claim, 5, "too large", 0, 0, now, None, 0)
                .await
                .unwrap();
        }
        Json(json!({ "records": [] }))
    }
    for (par2, waiting) in [(true, false), (false, false), (false, true)] {
        let (articles, len) = mkv("kept");
        let full = LoopbackServer::start(articles.clone()).await.unwrap();
        let (db, item, _) = import(&full, &articles, len).await;
        let owner = infinidysk_db::repair::Owner::Item(item.id);
        let (_, mut status) = db.health(item.id).await.unwrap().unwrap();
        status.state = HealthState::Repairing;
        status.last_check = Some(infinidysk_db::now_ms() + 60_000);
        status.next_check = Some(0);
        db.set_health(item.id, &status, Recheck::None)
            .await
            .unwrap();
        let instances = if waiting {
            db.request_par2(owner, false, 2).await.unwrap().unwrap();
            Vec::new()
        } else {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let app = axum::Router::new()
                .fallback(repair_fails)
                .with_state((db.clone(), item.id));
            tokio::spawn(async move { axum::serve(listener, app).await });
            vec![Arr {
                id: uuid::Uuid::nil(),
                name: "sonarr".to_owned(),
                profile: Profile::Sonarr,
                url,
                api_key: "k".to_owned(),
            }]
        };
        let (_arr_tx, arr) = watch::channel(instances);
        let (_tx, settings) = watch::channel(Settings::default());
        let mut health = Health::new(db.clone(), client(&full), arr, settings)
            .unwrap()
            .with_arr_wait(Duration::ZERO);
        if par2 {
            health = health.with_par2();
        }
        assert!(health.step().await.unwrap());
        let (_, kept) = db.health(item.id).await.unwrap().expect("kept");
        assert_eq!(kept.state, HealthState::ActionNeeded);
        let job = db.par2_result(owner, false).await.unwrap().unwrap();
        assert_eq!(job.state, if waiting { 0 } else { 5 });
        let checks = db.item_checks(item.id, 1).await.unwrap();
        let paused = checks[0].message.as_deref() == Some("PAR2 repair is paused");
        assert_eq!(paused, waiting, "{:?}", checks[0].message);
    }
}

/// New damage after a finished repair is queued at once but starts six hours after it. A
/// full queue asks again after an hour.
#[tokio::test]
async fn new_damage_waits_for_the_repair_cooldown_or_a_free_slot() {
    const HOUR_MS: i64 = 3_600_000;
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Before {
        Repaired(i64),
        FullQueue,
    }
    for (degraded, before) in [
        (true, Before::Repaired(1)),
        (false, Before::Repaired(1)),
        (true, Before::Repaired(7)),
        (false, Before::Repaired(7)),
        (true, Before::FullQueue),
    ] {
        let (mut articles, len) = mkv("cooldown");
        let full = LoopbackServer::start(articles.clone()).await.unwrap();
        let (db, item, _) = import(&full, &articles, len).await;
        let owner = infinidysk_db::repair::Owner::Item(item.id);
        let mut ended = 0;
        match before {
            Before::Repaired(hours) => {
                ended = infinidysk_db::now_ms() - hours * HOUR_MS;
                db.request_par2(owner, false, ended).await.unwrap().unwrap();
                let claim = db.claim_par2(ended).await.unwrap().unwrap().claim();
                db.finish_par2(claim, 3, "", 0, 0, ended, None, 0)
                    .await
                    .unwrap();
            }
            Before::FullQueue => {
                let root = db.item(infinidysk_core::ItemId::CONTENT).await;
                let root = root.unwrap().unwrap();
                for n in 0..infinidysk_db::repair_jobs::QUEUE_CAPACITY {
                    let kind = infinidysk_core::ItemKind::NzbFile;
                    let mut other = Item::child(&root, &format!("{n}.bin"), kind).unwrap();
                    let (meta, nzb) = (BlobId::new(), BlobId::new());
                    (other.meta_blob, other.nzb_blob) = (Some(meta), Some(nzb));
                    db.insert(&[other.clone()], &[(meta, b"meta"), (nzb, b"nzb")])
                        .await
                        .unwrap();
                    let other = infinidysk_db::repair::Owner::Item(other.id);
                    db.request_par2(other, false, 1).await.unwrap().unwrap();
                }
            }
        }
        articles.pop().unwrap();
        let missing = articles.len();
        let partial = LoopbackServer::start(articles).await.unwrap();
        let (_arr_tx, arr) = watch::channel(Vec::new());
        let (_tx, settings) = watch::channel(Settings {
            degraded_tolerance: degraded,
            ..Settings::default()
        });
        let health = Health::new(db.clone(), client(&partial), arr, settings)
            .unwrap()
            .with_par2();
        health.report(item.id, &[missing], &[]).await.unwrap();
        // A degraded file queues its repair with the check, a broken one in its repair step.
        for step in 1.. {
            assert!(health.step().await.unwrap(), "{before:?} step {step}");
            let (_, mut status) = db.health(item.id).await.unwrap().unwrap();
            let job = db.par2_result(owner, false).await.unwrap();
            if status.state == HealthState::Degraded || job.is_some_and(|job| job.pending()) {
                assert_eq!(
                    status.state == HealthState::Degraded,
                    degraded,
                    "{before:?}"
                );
                break;
            }
            assert!(step < 4, "{before:?} {:?}", status.state);
            status.suspect_since = status.suspect_since.map(|_| 0);
            status.next_check = Some(0);
            db.set_health(item.id, &status, Recheck::None)
                .await
                .unwrap();
        }
        let job = db.par2_result(owner, false).await.unwrap();
        let now = infinidysk_db::now_ms();
        match before {
            Before::Repaired(1) => {
                let (job, due) = (job.unwrap(), ended + 6 * HOUR_MS);
                assert_eq!((job.state, job.next_at), (4, due), "degraded={degraded}");
                assert!(db.claim_par2(due - 1).await.unwrap().is_none());
                assert!(db.claim_par2(due).await.unwrap().is_some());
            }
            Before::Repaired(_) => {
                assert_eq!(job.unwrap().state, 0, "degraded={degraded}");
                assert!(db.claim_par2(now).await.unwrap().is_some());
            }
            Before::FullQueue => {
                assert!(job.is_none());
                let (_, status) = db.health(item.id).await.unwrap().unwrap();
                let wait = status.next_check.unwrap() - now;
                assert!((HOUR_MS / 2..=HOUR_MS).contains(&wait), "{wait}");
            }
        }
    }
}

/// A Sonarr whose blocklist is answered with a torrent in its queue, and the database it is
/// asked beside.
#[derive(Clone)]
struct TorrentArr {
    /// Answers 503 while set.
    down: Arc<AtomicBool>,
    db: Db,
    item: ItemId,
    log: Log,
    /// The download ids in its queue.
    queue: Arc<Mutex<Vec<String>>>,
    /// Whether the file was held each time the Arr was told to change something.
    held: Arc<Mutex<Vec<bool>>>,
}

async fn torrent_arr(State(arr): State<TorrentArr>, req: Request) -> axum::response::Response {
    use axum::response::IntoResponse as _;
    if arr.down.load(Ordering::Relaxed) {
        return axum::http::StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    if req.method() != "GET" {
        let held = arr.db.is_held(arr.item).await.unwrap();
        arr.held.lock().unwrap().push(held);
    }
    if req.uri().path() == "/api/v3/queue/details" {
        let queue = arr.queue.lock().unwrap().clone();
        return Json(json!(
            queue
                .iter()
                .map(|id| json!({ "downloadId": id }))
                .collect::<Vec<_>>()
        ))
        .into_response();
    }
    sonarr(State(arr.log), req).await.into_response()
}

struct TorrentRepair {
    db: TestDb,
    item: Item,
    health: Health,
    arr: TorrentArr,
    _settings: watch::Sender<Settings>,
    _server: LoopbackServer,
}

impl TorrentRepair {
    /// A broken Usenet file whose Arr can get torrents.
    async fn new() -> Self {
        let (articles, len) = mkv("torrent");
        let server = LoopbackServer::start(articles.clone()).await.unwrap();
        let (db, item, job) = import(&server, &articles, len).await;
        let path = "/tv/Show/S01E01.strm";
        db.record_owner(uuid::Uuid::nil(), item.id, Some(7), path, Some(job))
            .await
            .unwrap();
        let arr = TorrentArr {
            down: Arc::default(),
            db: db.clone(),
            item: item.id,
            log: Arc::default(),
            queue: Arc::default(),
            held: Arc::default(),
        };
        let instances = serve_arr(
            axum::Router::new()
                .fallback(torrent_arr)
                .with_state(arr.clone()),
        )
        .await;
        let (settings_tx, settings) = watch::channel(Settings::default());
        let health = Health::new(db.clone(), client(&server), instances, settings)
            .unwrap()
            .with_arr_wait(Duration::ZERO)
            .with_torrent_clients(|arr| arr == uuid::Uuid::nil());
        Self {
            db,
            item,
            health,
            arr,
            _settings: settings_tx,
            _server: server,
        }
    }

    /// A torrent the Arr sent us and has in its queue.
    async fn torrent(&self, n: u8) -> infinidysk_db::torrents::TorrentJob {
        use infinidysk_db::torrents::{NewTorrentJob, TorrentOrigin, TorrentSubmission};
        let hash = infinidysk_core::InfoHash([n; 20]);
        let new = NewTorrentJob {
            id: JobId::new(),
            created_at: infinidysk_db::now_ms(),
            origin: TorrentOrigin::Client,
            client: Some(uuid::Uuid::from_u128(1)),
            arr_instance: Some(uuid::Uuid::nil()),
            info_hash: hash,
            account: uuid::Uuid::from_u128(7),
            downloads: true,
            category: "tv",
            name: "pack",
            selection: None,
            total_bytes: 1,
            source: b"source",
        };
        let TorrentSubmission::Created(job) = self.db.submit_torrent(&new).await.unwrap() else {
            panic!("a new torrent")
        };
        *self.arr.queue.lock().unwrap() = vec![hash.to_string().to_uppercase()];
        job
    }

    /// Commits torrent `id` as finished, without files.
    async fn finish(&self, id: JobId) {
        use infinidysk_db::torrents::{Reserved, TorrentOutput, TorrentStep, TorrentWork};
        let (db, now) = (&self.db, infinidysk_db::now_ms());
        let stamp = async || db.torrent_job(id).await.unwrap().unwrap().stamp();
        let step = TorrentStep {
            manifest: Some(b"layout"),
            ..TorrentStep::to(TorrentWork::Verifying)
        };
        let moved = db.advance_torrent(&stamp().await, &step, now).await;
        assert!(moved.unwrap().is_some());
        let content = db.item_by_path("/content").await.unwrap().unwrap();
        let dir = Item::child(&content, "pack", infinidysk_core::ItemKind::Directory).unwrap();
        let from = stamp().await;
        let reserved = db.reserve_torrent_folder(&from, &dir, b"reservation", now);
        assert!(matches!(reserved.await.unwrap(), Reserved::Done(_)));
        let output = TorrentOutput {
            items: std::slice::from_ref(&dir),
            files: &[],
            handoffs: &[],
            storage: "/mnt/pack",
        };
        let published = db.publish_torrent(&stamp().await, &output, now).await;
        assert!(published.unwrap());
        assert!(db.finish_torrent(&stamp().await, now).await.unwrap());
    }

    async fn repair(&self) -> infinidysk_db::HealthStatus {
        repair_once(&self.db, &self.health, self.item.id).await
    }

    /// The hourly look, `late` when the day is over.
    async fn look(&self, late: bool) -> infinidysk_db::HealthStatus {
        let (_, mut status) = self.db.health(self.item.id).await.unwrap().unwrap();
        status.next_check = Some(0);
        if late {
            status.hidden_until = Some(infinidysk_db::now_ms() - 1);
        }
        self.db
            .set_health(self.item.id, &status, Recheck::None)
            .await
            .unwrap();
        assert!(self.health.step().await.unwrap());
        self.db.health(self.item.id).await.unwrap().unwrap().1
    }

    /// What was asked of the Arr that changes something.
    fn changes(&self) -> Vec<String> {
        let log = self.arr.log.0.lock().unwrap();
        log.iter()
            .filter(|c| !c.starts_with("GET "))
            .cloned()
            .collect()
    }

    async fn message(&self) -> String {
        let check = self
            .db
            .item_checks(self.item.id, 1)
            .await
            .unwrap()
            .remove(0);
        check.message.unwrap()
    }
}

/// The file is held before the Arr hears of the repair, so the delete the Arr then reports
/// cannot take it. While the torrent may still arrive nothing more is asked. After a day the
/// file is shown again and stays held, and the same torrent cannot hide it once more.
#[tokio::test(flavor = "multi_thread")]
async fn a_repair_waits_a_day_for_a_torrent_and_only_once() {
    let rig = TorrentRepair::new().await;
    let status = rig.repair().await;
    assert_eq!(
        (status.state, status.repair_attempts),
        (HealthState::Hidden, 1)
    );
    let asked = rig.changes();
    assert_eq!(asked.len(), 3, "blocklist, delete and search: {asked:?}");
    assert_eq!(*rig.arr.held.lock().unwrap(), [true, true, true]);
    let hold = rig
        .db
        .replacement_holds(None, None)
        .await
        .unwrap()
        .remove(0);
    assert_eq!((hold.item, hold.media.as_slice()), (rig.item.id, &[5][..]));

    // The Arr holds no other file yet, and has a torrent of ours queued.
    rig.arr.log.1.store(false, Ordering::Relaxed);
    let job = rig.torrent(1).await;
    assert_eq!(rig.look(false).await.state, HealthState::Hidden);
    let since = infinidysk_db::now_ms() - 60_000;
    let attempt = rig
        .db
        .hiding_replacement(rig.item.id, uuid::Uuid::nil(), since)
        .await
        .unwrap();
    let awaited = rig.db.awaited_torrent(attempt.unwrap()).await.unwrap();
    assert_eq!(awaited, Some(job.id));
    // A pause or a wait of the job is no failure.
    rig.db
        .pause_torrents(&[job.id], true, infinidysk_db::now_ms())
        .await
        .unwrap();
    assert_eq!(rig.look(false).await.state, HealthState::Hidden);

    let status = rig.look(true).await;
    assert_eq!(status.state, HealthState::ActionNeeded);
    assert_eq!((status.hidden_until, status.repair_attempts), (None, 1));
    assert!(rig.db.is_held(rig.item.id).await.unwrap());
    // Somebody asks again while the same torrent is still queued.
    assert!(rig.health.request_repair(rig.item.id).await.unwrap());
    assert!(rig.health.step().await.unwrap());
    let (_, status) = rig.db.health(rig.item.id).await.unwrap().unwrap();
    assert_eq!(
        (status.state, status.repair_attempts),
        (HealthState::ActionNeeded, 1)
    );
    assert!(rig.message().await.contains("can still arrive"));
    assert_eq!(rig.changes(), asked, "nothing more was asked of the Arr");
}

/// Once its Arr is gone nothing replaces a held file, and only a person ends its hold. That
/// waits for the repair, so the repair ends.
#[tokio::test(flavor = "multi_thread")]
async fn the_repair_of_a_held_file_ends_once_its_arr_is_gone() {
    let mut rig = TorrentRepair::new().await;
    assert_eq!(rig.repair().await.state, HealthState::Hidden);
    let (_arrs, no_arr) = watch::channel(Vec::new());
    let (_settings, settings) = watch::channel(Settings::default());
    let client = Arc::new(Client::new([]));
    rig.health = Health::new(rig.db.clone(), client, no_arr, settings).unwrap();
    assert_eq!(rig.look(true).await.state, HealthState::Repairing);
    assert!(rig.health.step().await.unwrap());
    let (_, status) = rig.db.health(rig.item.id).await.unwrap().unwrap();
    assert_eq!(status.state, HealthState::ActionNeeded);
    let holds = rig.db.replacement_holds(None, None).await.unwrap();
    let ended = rig.db.end_hold(holds[0].id, false).await.unwrap();
    assert_eq!(ended, infinidysk_db::HoldEnd::Ended);
}

/// A torrent that failed for good ends the wait at once, with its reason. A row the Arr still
/// shows for it does not start another wait, and a download beside it does.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_torrent_ends_the_wait_without_another_request() {
    let rig = TorrentRepair::new().await;
    rig.repair().await;
    rig.arr.log.1.store(false, Ordering::Relaxed);
    let job = rig.torrent(1).await;
    assert_eq!(rig.look(false).await.state, HealthState::Hidden);
    let asked = rig.changes();
    let now = infinidysk_db::now_ms();
    let reason = "The service lost it.";
    assert!(
        rig.db
            .fail_torrent(&job.stamp(), reason, false, now)
            .await
            .unwrap()
    );
    // Something else is on its way as well.
    let hash = rig.arr.queue.lock().unwrap()[0].clone();
    *rig.arr.queue.lock().unwrap() = vec![hash.clone(), "another".to_owned()];
    assert_eq!(rig.look(false).await.state, HealthState::Hidden);
    *rig.arr.queue.lock().unwrap() = vec![hash];

    let status = rig.look(false).await;
    assert_eq!(
        (status.state, status.repair_attempts),
        (HealthState::ActionNeeded, 1)
    );
    assert!(
        rig.message().await.contains(reason),
        "{}",
        rig.message().await
    );
    assert!(rig.health.request_repair(rig.item.id).await.unwrap());
    assert!(rig.health.step().await.unwrap());
    let (_, status) = rig.db.health(rig.item.id).await.unwrap().unwrap();
    assert_eq!(status.state, HealthState::ActionNeeded);
    assert_eq!(rig.changes(), asked, "nothing more was asked of the Arr");
    assert!(rig.db.is_held(rig.item.id).await.unwrap());
}

/// A replacement that a person removed while it waited did not end for what it waited for.
#[tokio::test(flavor = "multi_thread")]
async fn a_removed_torrent_is_not_said_to_have_failed_for_its_last_wait() {
    let rig = TorrentRepair::new().await;
    rig.repair().await;
    rig.arr.log.1.store(false, Ordering::Relaxed);
    let job = rig.torrent(1).await;
    assert_eq!(rig.look(false).await.state, HealthState::Hidden);
    let now = infinidysk_db::now_ms();
    let wait = "Waiting for its turn.";
    rig.db
        .wait_torrent(&job.stamp(), now, wait, now)
        .await
        .unwrap();
    rig.db
        .detach_torrents(uuid::Uuid::from_u128(1), &[job.id], now)
        .await
        .unwrap();
    assert_eq!(rig.look(false).await.state, HealthState::ActionNeeded);
    let message = rig.message().await;
    assert!(
        message.contains("it was removed") && !message.contains(wait),
        "{message}"
    );
}

/// A replacement that a person took out of the queue brings nothing any more, although its
/// torrent did not fail. What the Arr has decides then, as for a Usenet download.
#[tokio::test(flavor = "multi_thread")]
async fn a_torrent_that_left_the_queue_ends_the_wait() {
    let rig = TorrentRepair::new().await;
    rig.repair().await;
    rig.arr.log.1.store(false, Ordering::Relaxed);
    let job = rig.torrent(1).await;
    assert_eq!(rig.look(false).await.state, HealthState::Hidden);
    let asked = || {
        let log = rig.arr.log.0.lock().unwrap();
        log.iter()
            .filter(|c| c.starts_with("GET /api/v3/command"))
            .count()
    };
    let before = asked();
    rig.finish(job.id).await;
    rig.look(false).await;
    assert_eq!(asked(), before, "its client is still offered it");
    // Removed with its row.
    rig.arr.queue.lock().unwrap().clear();
    rig.db
        .detach_torrents(uuid::Uuid::from_u128(1), &[job.id], infinidysk_db::now_ms())
        .await
        .unwrap();
    rig.look(false).await;
    assert!(asked() > before, "{:?}", rig.arr.log.0.lock().unwrap());
}

/// Once the Arr has a replacement, the broken file stays until that is proved, at most a day
/// out of sight. A file its Arr replaced by itself is not repaired at all.
#[tokio::test(flavor = "multi_thread")]
async fn a_replaced_file_goes_only_when_nothing_holds_it() {
    let rig = TorrentRepair::new().await;
    // The delete made the Arr show file 8.
    assert_eq!(rig.repair().await.state, HealthState::Hidden);
    assert_eq!(rig.look(false).await.state, HealthState::Hidden);
    // An Arr that does not answer keeps it out of sight no longer than the day either.
    let (_, hidden) = rig.db.health(rig.item.id).await.unwrap().unwrap();
    rig.arr.down.store(true, Ordering::Relaxed);
    assert_eq!(rig.look(false).await.state, HealthState::Hidden);
    assert_eq!(rig.look(true).await.state, HealthState::ActionNeeded);
    rig.arr.down.store(false, Ordering::Relaxed);
    let hidden = infinidysk_db::HealthStatus {
        repair_request: rig
            .db
            .health(rig.item.id)
            .await
            .unwrap()
            .unwrap()
            .1
            .repair_request,
        ..hidden
    };
    rig.db
        .set_health(rig.item.id, &hidden, Recheck::None)
        .await
        .unwrap();
    assert_eq!(rig.look(true).await.state, HealthState::ActionNeeded);
    let hold = rig
        .db
        .replacement_holds(None, None)
        .await
        .unwrap()
        .remove(0);
    let ended = rig.db.end_hold(hold.id, true).await.unwrap();
    assert_eq!(ended, infinidysk_db::HoldEnd::Ended);
    let (_, mut status) = rig.db.health(rig.item.id).await.unwrap().unwrap();
    status.state = HealthState::Hidden;
    status.hidden_until = Some(i64::MAX);
    rig.db
        .set_health(rig.item.id, &status, Recheck::None)
        .await
        .unwrap();
    status.next_check = Some(0);
    rig.db
        .set_health(rig.item.id, &status, Recheck::None)
        .await
        .unwrap();
    assert!(rig.health.step().await.unwrap());
    assert!(rig.db.item(rig.item.id).await.unwrap().is_none());

    let rig = TorrentRepair::new().await;
    let owners = rig.db.owners(uuid::Uuid::nil()).await.unwrap();
    let why = infinidysk_db::Superseded {
        kind: "episode",
        media: &[5],
        reason: "upgrade",
        at: 1,
    };
    let held = rig
        .db
        .hold_owner(uuid::Uuid::nil(), &owners[0], None, &why)
        .await
        .unwrap();
    assert!(held.is_some());
    assert_eq!(rig.repair().await.state, HealthState::ActionNeeded);
    assert_eq!(
        rig.changes(),
        [] as [&str; 0],
        "what the Arr has is not this file"
    );

    // Another Arr that replaced it says nothing about the one that still has it.
    let rig = TorrentRepair::new().await;
    let other = uuid::Uuid::from_u128(5);
    let owner = &rig.db.owners(uuid::Uuid::nil()).await.unwrap()[0];
    let held = rig.db.hold_before(other, owner, None, &why).await;
    assert!(held.unwrap().is_some());
    assert_eq!(rig.repair().await.state, HealthState::Hidden);
    assert_eq!(rig.changes().len(), 3);
}
