//! Activation, restart, credential changes and turning the bucket off, against the
//! loopback server and a real SQLite database.

use std::path::PathBuf;

use infinidysk_db::Db;
use infinidysk_db::repair_bucket::Mode;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::super::runtime::{Connect, Experiments, State, destination_id};
use super::*;
use crate::admin::Fail;

/// Removes the test database even when an assertion fails.
struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

async fn database() -> (Db, Scratch) {
    let root = std::env::temp_dir().join(format!("infinidysk-bucket-runtime-{}", Uuid::now_v7()));
    std::fs::create_dir(&root).unwrap();
    let db = Db::connect(&crate::app::sqlite_url(&root.join("data.sqlite")))
        .await
        .unwrap();
    (db, Scratch(root))
}

pub(super) const ON: Experiments = Experiments {
    bucket: true,
    repair: true,
};

fn runtime(server: &Server, db: &Db) -> Arc<Runtime> {
    Arc::new(Runtime::new(
        db.clone(),
        Arc::new(tokio::sync::Mutex::new(None)),
        connector(server),
        ON,
    ))
}

/// Builds clients that trust the loopback server, as the runtime's injected [`Connect`].
pub(super) fn connector(server: &Server) -> Connect {
    let (addr, cert) = (server.addr, server.cert.clone());
    Arc::new(move |settings: &Par2Bucket| {
        let root = reqwest::Certificate::from_der(&cert).unwrap();
        Bucket::connect_with(settings, move |b| {
            b.tls_certs_only([root]).resolve("localhost", addr)
        })
    })
}

pub(super) fn off(server: &Server) -> Par2Bucket {
    Par2Bucket {
        enabled: false,
        ..server.settings()
    }
}

/// What a passed connection test of `settings` records.
async fn test(server: &Server, runtime: &Runtime, settings: &Par2Bucket, revision: Uuid) {
    let connect =
        |s: &Par2Bucket| Ok(server.connect_trusting(s, std::slice::from_ref(&server.cert)));
    let check = api::check(settings.clone(), settings, revision, connect).await;
    let check = check.unwrap_or_else(|_| panic!("the test passes"));
    runtime.record_test(revision, check.fingerprint, check.probe.write_mode.unwrap());
}

/// The bucket part of a settings save from `current` to `next`.
pub(super) async fn save(
    runtime: &Runtime,
    current: &Par2Bucket,
    next: &Par2Bucket,
    revision: Uuid,
) -> Result<(), Fail> {
    let planned = runtime.prepare(current, next, revision).await?;
    let Some(planned) = planned else {
        return Ok(());
    };
    assert_eq!(planned.revision(), revision);
    let _transition = runtime.lock().await;
    runtime.commit(planned, next).await
}

async fn settle(runtime: &Runtime, want: &State) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while runtime.state() != *want {
        assert!(
            Instant::now() < deadline,
            "{:?} != {want:?}",
            runtime.state()
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

fn conflict<T>(result: Result<T, Fail>) -> String {
    match result {
        Err(Fail::Conflict(message)) => message,
        _ => panic!("not a conflict"),
    }
}

/// Turns the bucket on in `runtime` from off.
pub(super) async fn activate(server: &Server, runtime: &Runtime) {
    let revision = Uuid::new_v4();
    test(server, runtime, &server.settings(), revision).await;
    save(runtime, &off(server), &server.settings(), revision)
        .await
        .unwrap_or_else(|_| panic!("activation"));
}

fn puts(server: &Server) -> usize {
    server
        .fake
        .seen()
        .iter()
        .filter(|s| s.method == Method::PUT)
        .count()
}

#[test]
fn the_destination_id_ignores_region_addressing_and_keys() {
    let base = Par2Bucket {
        endpoint: "https://s3.example.invalid".into(),
        bucket: "repairs".into(),
        ..Par2Bucket::default()
    };
    let id = |change: fn(&mut Par2Bucket)| {
        let mut settings = base.clone();
        change(&mut settings);
        destination_id(&settings.destination())
    };
    let same = id(|_| {});
    for change in [
        (|b| b.region = "eu-central-1".into()) as fn(&mut Par2Bucket),
        |b| b.path_style = false,
        |b| b.access_key_id = Secret("other".into()),
        |b| b.endpoint = "HTTPS://S3.EXAMPLE.INVALID:443/".into(),
        |b| b.prefix = "/infinidysk".into(),
    ] {
        assert_eq!(id(change), same);
    }
    for change in [
        (|b| b.prefix = "other/".into()) as fn(&mut Par2Bucket),
        |b| b.bucket = "repairs2".into(),
        |b| b.endpoint = "https://s3.other.invalid".into(),
        // Lengths keep fields apart: `repairs` + `x/` is not `repairsx` + `/`.
        |b| {
            b.bucket = "repairsinfinidysk".into();
            b.prefix = String::new();
        },
    ] {
        assert_ne!(id(change), same);
    }
}

#[tokio::test]
async fn activation_needs_a_test_of_the_saved_settings_and_a_restart_only_rereads_the_marker() {
    let server = server().await;
    let (db, _scratch) = database().await;
    let runtime = runtime(&server, &db);
    runtime.start(&off(&server), CancellationToken::new());
    settle(&runtime, &State::Off { bound: false }).await;
    let on = server.settings();
    let revision = Uuid::new_v4();

    // Untested, tested at another revision, or tested with other keys: refused, unsent.
    conflict(runtime.prepare(&off(&server), &on, revision).await);
    let fingerprint = api::fingerprint(&super::super::checked(&on).unwrap());
    runtime.record_test(Uuid::new_v4(), fingerprint, WriteMode::Conditional);
    conflict(runtime.prepare(&off(&server), &on, revision).await);
    let other_keys = Par2Bucket {
        secret_access_key: Secret("other".into()),
        ..on.clone()
    };
    test(&server, &runtime, &other_keys, revision).await;
    let probed = server.fake.seen().len();
    conflict(runtime.prepare(&off(&server), &on, revision).await);
    assert_eq!(server.fake.seen().len(), probed);
    assert!(db.repair_bucket().await.unwrap().is_none());

    let changes = runtime.changes();
    test(&server, &runtime, &on, revision).await;
    save(&runtime, &off(&server), &on, revision)
        .await
        .unwrap_or_else(|_| panic!("activation"));
    assert!(changes.has_changed().unwrap());
    let session = runtime.session().unwrap();
    assert_eq!(session.write_mode, Some(WriteMode::Conditional));
    assert_eq!(session.save_recovery, on.saves_recovery());
    let binding = db.repair_bucket().await.unwrap().unwrap();
    assert_eq!(session.binding, binding);
    assert_eq!(binding.mode, Mode::Active);
    assert_eq!(binding.destination, destination_id(&on.destination()));
    assert!(binding.marker_key.starts_with("marker/"));
    assert!(
        server
            .fake
            .keys()
            .contains(&format!("infinidysk/{}", binding.marker_key))
    );
    assert_eq!(runtime.state(), State::Ready { uploads: true });

    // A restart reads the marker once and keeps the tested write mode.
    let before = server.fake.seen().len();
    let restarted = super::activation::runtime(&server, &db);
    restarted.start(&on, CancellationToken::new());
    settle(&restarted, &State::Ready { uploads: true }).await;
    let seen = server.fake.seen()[before..].to_vec();
    assert_eq!(seen.len(), 1, "{seen:?}");
    assert_eq!(seen[0].method, Method::GET);
    assert!(seen[0].path.ends_with(&binding.marker_key), "{seen:?}");
    let session = restarted.session().unwrap();
    assert_eq!(session.binding, binding);
    assert_eq!(session.write_mode, Some(WriteMode::Conditional));

    // An environment override may permit the marker GET without having passed
    // the write test. Neither restart nor Resume can grant it upload access.
    let changed = super::activation::runtime(&server, &db);
    changed.start(&other_keys, CancellationToken::new());
    let mut events = changed.changes();
    events.wait_for(Option::is_some).await.unwrap();
    assert_eq!(changed.session().unwrap().write_mode, None);
    conflict(changed.set_uploads(true).await);
    let revision = Uuid::new_v4();
    test(&server, &changed, &other_keys, revision).await;
    save(&changed, &other_keys, &other_keys, revision)
        .await
        .unwrap_or_else(|_| panic!("retest"));
    assert_eq!(
        changed.session().unwrap().write_mode,
        Some(WriteMode::Conditional)
    );
    db.close().await;
}

#[tokio::test]
async fn resuming_uploads_copies_repairs_published_while_paused() {
    use crate::repair::tests::Fixture;
    let f = Fixture::new().await;
    let server = server().await;
    let shutdown = CancellationToken::new();
    let runtime = runtime(&server, &f.db);
    runtime.start(&off(&server), shutdown.clone());
    activate(&server, &runtime).await;
    runtime
        .set_uploads(false)
        .await
        .unwrap_or_else(|_| panic!("pause"));
    let client = infinidysk_nntp::Client::new([]);
    let repairs = crate::repair::install(&client, f.db.clone(), f.root.join("repairs"));
    let task = tokio::spawn(super::super::copy::follow(
        repairs,
        runtime.changes(),
        shutdown.clone(),
    ));
    let before = puts(&server);
    f.publish().await;
    assert_eq!(puts(&server), before);
    runtime
        .set_uploads(true)
        .await
        .unwrap_or_else(|_| panic!("resume"));
    tokio::time::timeout(Duration::from_secs(10), async {
        while f
            .db
            .patch_copy(f.patch.id)
            .await
            .unwrap()
            .is_none_or(|c| c.verified_at.is_none())
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(puts(&server), before + 1);
    shutdown.cancel();
    tokio::time::timeout(Duration::from_secs(1), task)
        .await
        .unwrap()
        .unwrap();
    drop(client);
    f.close().await;
}

#[tokio::test]
async fn changed_keys_reread_the_marker_and_retire_the_old_session() {
    let server = server().await;
    let (db, _scratch) = database().await;
    let runtime = runtime(&server, &db);
    runtime.start(&off(&server), CancellationToken::new());
    activate(&server, &runtime).await;
    let old = runtime.session().unwrap();
    let marker_puts = puts(&server);

    let rotated = Par2Bucket {
        access_key_id: Secret("key-id".into()),
        secret_access_key: Secret("rotated".into()),
        region: "eu-central-1".into(),
        ..server.settings()
    };
    let revision = Uuid::new_v4();
    conflict(
        runtime
            .prepare(&server.settings(), &rotated, revision)
            .await,
    );
    test(&server, &runtime, &rotated, revision).await;
    let probe_puts = puts(&server);
    save(&runtime, &server.settings(), &rotated, revision)
        .await
        .unwrap_or_else(|_| panic!("rotation"));
    // No new marker: the bound one was read back.
    assert_eq!(puts(&server), probe_puts);
    assert!(probe_puts > marker_puts);
    assert!(old.cancel.is_cancelled());
    let new = runtime.session().unwrap();
    // One background transfer at a time across sessions.
    assert!(Arc::ptr_eq(&old.background, &new.background));
    assert_eq!(new.background.available_permits(), 1);
    assert_eq!(new.binding.marker_key, old.binding.marker_key);
    assert_eq!(new.binding.revision, old.binding.revision + 1);
    // A reply under the old binding cannot commit.
    assert!(
        db.revise_repair_bucket(&old.binding, Mode::Active)
            .await
            .unwrap()
            .is_none()
    );

    // A refused login at restart leaves no session and retries until it reads the marker.
    server.fake.fault(403, "InvalidAccessKeyId");
    let gets = server.fake.seen().len();
    let restarted = super::activation::runtime(&server, &db);
    restarted.start(&rotated, CancellationToken::new());
    settle(&restarted, &State::Ready { uploads: true }).await;
    let seen = server.fake.seen()[gets..].to_vec();
    assert_eq!(seen.len(), 2, "{seen:?}");
    assert!(seen.iter().all(|s| s.method == Method::GET));
    assert_eq!(restarted.session().unwrap().binding, new.binding);
    db.close().await;
}

#[tokio::test]
async fn turning_off_keeps_the_binding_and_a_stale_or_retargeted_change_commits_nothing() {
    let server = server().await;
    let (db, _scratch) = database().await;
    let runtime = runtime(&server, &db);
    runtime.start(&off(&server), CancellationToken::new());
    let on = server.settings();

    // Two activations prepared together: the second finds the destination bound.
    let revision = Uuid::new_v4();
    test(&server, &runtime, &on, revision).await;
    let first = runtime.prepare(&off(&server), &on, revision).await;
    let second = runtime.prepare(&off(&server), &on, revision).await;
    let (Ok(Some(first)), Ok(Some(second))) = (first, second) else {
        panic!("both prepared");
    };
    runtime
        .commit(first, &on)
        .await
        .unwrap_or_else(|_| panic!("first"));
    conflict(runtime.commit(second, &on).await);
    let session = runtime.session().unwrap();
    let bound = db.repair_bucket().await.unwrap().unwrap();
    assert_eq!(session.binding, bound);

    // Uploads pause and resume; reads keep their session.
    runtime
        .set_uploads(false)
        .await
        .unwrap_or_else(|_| panic!("pause"));
    let paused = runtime.session().unwrap();
    assert_eq!(paused.write_mode, None);
    assert_eq!(paused.binding.mode, Mode::Paused);
    assert!(session.cancel.is_cancelled());
    runtime
        .set_uploads(true)
        .await
        .unwrap_or_else(|_| panic!("resume"));
    assert_eq!(
        runtime.session().unwrap().write_mode,
        Some(WriteMode::Conditional)
    );

    // Off: I/O stops, the binding stays and an old reply cannot commit.
    let active = runtime.session().unwrap();
    save(&runtime, &on, &off(&server), Uuid::new_v4())
        .await
        .unwrap_or_else(|_| panic!("off"));
    assert!(runtime.session().is_none());
    assert!(active.cancel.is_cancelled());
    assert_eq!(runtime.state(), State::Off { bound: true });
    let kept = db.repair_bucket().await.unwrap().unwrap();
    assert_eq!(kept.mode, Mode::Off);
    assert_eq!(kept.destination, bound.destination);
    assert_eq!(kept.marker_key, bound.marker_key);
    assert!(
        db.revise_repair_bucket(&active.binding, Mode::Active)
            .await
            .unwrap()
            .is_none()
    );

    // Another destination is refused even after a passed test.
    let elsewhere = Par2Bucket {
        prefix: "elsewhere/".into(),
        ..on.clone()
    };
    let revision = Uuid::new_v4();
    test(&server, &runtime, &elsewhere, revision).await;
    let refused = runtime.prepare(&off(&server), &elsewhere, revision).await;
    assert!(matches!(refused, Err(Fail::Setting(path, _)) if path == "par2_bucket.endpoint"));

    // Saved on but turned off: a restart waits for the operator, and sends nothing.
    let quiet = server.fake.seen().len();
    let restarted = super::activation::runtime(&server, &db);
    restarted.start(&on, CancellationToken::new());
    settle(&restarted, &State::Reconnect).await;
    // Variables pointing elsewhere: unavailable, binding untouched.
    let moved = super::activation::runtime(&server, &db);
    moved.start(&elsewhere, CancellationToken::new());
    settle(&moved, &State::Mismatch).await;
    assert_eq!(server.fake.seen().len(), quiet);
    assert_eq!(db.repair_bucket().await.unwrap().unwrap(), kept);

    // A test and a save of the unchanged settings reconnect.
    let revision = Uuid::new_v4();
    test(&server, &restarted, &on, revision).await;
    save(&restarted, &on, &on, revision)
        .await
        .unwrap_or_else(|_| panic!("reconnect"));
    let back = restarted.session().unwrap();
    assert_eq!(back.binding.mode, Mode::Active);
    assert_eq!(back.binding.marker_key, bound.marker_key);

    // Forced off at restart: the binding turns off without a request.
    let quiet = server.fake.seen().len();
    let forced = super::activation::runtime(&server, &db);
    forced.start(&off(&server), CancellationToken::new());
    settle(&forced, &State::Off { bound: true }).await;
    assert_eq!(db.repair_bucket().await.unwrap().unwrap().mode, Mode::Off);
    assert_eq!(server.fake.seen().len(), quiet);
    db.close().await;
}
