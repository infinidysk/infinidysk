//! A published repair with a verified copy on the loopback S3 server, released from the
//! disk as a trim would, and a runtime connected to it.

use std::path::PathBuf;
use std::time::Duration;

use axum::http::Method;
use infinidysk_db::now_ms;
use infinidysk_db::repair_bucket::{Binding, Mode, Object};
use infinidysk_nntp::Client;

use super::super::runtime::State as Connection;
use super::super::tests::{Server, lock, server};
use super::super::{Bucket, Key, Stored, WriteMode, format};
use super::*;
use crate::repair::tests::{DATA, Fixture};

/// Large enough for the fixture, so only the tests that want to see a refusal do.
const QUOTA: u64 = 1_000_000_000;

struct Setup {
    f: Fixture,
    server: Server,
    bucket: Bucket,
    repairs: Arc<Repairs>,
    binding: Binding,
    file: PathBuf,
    /// The object's key below the prefix, and as the server stores it.
    key: String,
    stored: String,
    object_len: u64,
}

/// `local`: keep the file after the release, as an interrupted detach leaves it.
/// `released`: the bucket holds the only copy; otherwise both hold one.
async fn setup(released: bool, local: bool) -> Setup {
    let f = Fixture::new().await;
    f.publish().await;
    let client = Arc::new(Client::new([]));
    let repairs = crate::repair::install(&client, f.db.clone(), f.root.join("repairs"));
    let server = server().await;
    let bucket = server.connect();
    let marker = bucket.write_marker(WriteMode::Conditional).await.unwrap();
    let binding =
        f.db.bind_repair_bucket([7; 32], marker.key.as_str(), marker.sha256, Mode::Active, 1)
            .await
            .unwrap()
            .unwrap();
    let work =
        f.db.pending_patch_copies(&binding, None, now_ms(), 16)
            .await
            .unwrap()
            .remove(0);
    let envelope = format::Envelope::patch(&work.patch, DATA).unwrap();
    let object = [envelope.header_bytes(), DATA].concat();
    let key = envelope.key();
    assert_eq!(
        bucket
            .store(
                WriteMode::Conditional,
                &Key::new(key.clone()).unwrap(),
                object.clone().into()
            )
            .await,
        Ok(Stored::Created)
    );
    let reference = Object {
        key: key.clone(),
        sha256: *envelope.digest(),
        encoded_bytes: envelope.object_len(),
    };
    assert!(
        f.db.plan_patch_copy(&binding, &work, &reference)
            .await
            .unwrap()
    );
    assert!(
        f.db.confirm_patch_copy(&binding, &work, &reference, 2)
            .await
            .unwrap()
    );
    let file = f.root.join("repairs").join(format!("{}.patch", f.patch.id));
    if released {
        assert!(
            f.db.release_patch_copy(&binding, &work, &reference, 3)
                .await
                .unwrap()
        );
        if !local {
            // Before the store opens, so its size starts without the file.
            std::fs::remove_file(&file).unwrap();
        }
    }
    let stored = lock(&server.fake.objects)
        .keys()
        .find(|stored| stored.ends_with(&key))
        .unwrap()
        .clone();
    Setup {
        f,
        server,
        bucket,
        repairs,
        binding,
        file,
        key,
        stored,
        object_len: envelope.object_len(),
    }
}

impl Setup {
    fn connect(&self) {
        self.repairs.bucket().connect_for_test(
            self.binding.clone(),
            self.bucket.clone(),
            WriteMode::Conditional,
        );
    }

    async fn start(&self, quota: u64) -> Result<Started, String> {
        start(&self.repairs, false, quota)
            .await
            .map_err(|fail| match fail {
                Fail::Conflict(reason) => reason,
                _ => "not a conflict".into(),
            })
    }

    /// Waits for the background part to end.
    async fn ended(&self) -> Progress {
        for _ in 0..500 {
            let progress = self.repairs.bucket().detach_progress().unwrap();
            if !progress.running() {
                return progress;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the detach did not end");
    }

    /// Object reads the bucket served, the upload's read-back included.
    fn reads(&self) -> usize {
        self.server
            .fake
            .seen()
            .iter()
            .filter(|seen| seen.method == Method::GET && seen.path.ends_with(&self.key))
            .count()
    }

    async fn mode(&self) -> Option<Mode> {
        self.f.db.repair_bucket().await.unwrap().map(|b| b.mode)
    }

    /// The local file serves the repair, and its row says so.
    async fn local(&self) {
        let body = self
            .repairs
            .store(u64::MAX)
            .unwrap()
            .read_untouched(&self.f.patch)
            .unwrap();
        assert_eq!(body.data.as_ref(), DATA);
        let copy = self
            .f
            .db
            .patch_copy(self.f.patch.id)
            .await
            .unwrap()
            .unwrap();
        assert!(copy.on_disk);
    }

    async fn close(self) {
        drop(self.repairs);
        self.f.close().await;
    }
}

fn detached(articles: u64, get_bytes: u64) -> Progress {
    Progress {
        state: DetachState::Detached,
        articles,
        restored: articles,
        get_bytes,
        unreadable: 0,
        reason: None,
        left_indexes: 0,
        left_recovery_packets: 0,
    }
}

#[tokio::test]
async fn a_detach_brings_bucket_only_repairs_back_and_then_clears_the_binding() {
    let s = setup(true, false).await;
    s.connect();
    let before = s.reads();
    // Slow reads keep the detach running while uploads try to resume.
    *lock(&s.server.fake.delay) = Duration::from_millis(300);
    assert_eq!(s.start(QUOTA).await, Ok(Started::Restoring));
    assert_eq!(s.mode().await, Some(Mode::Paused));
    let resumed = s.repairs.bucket().set_uploads(true).await;
    assert!(matches!(resumed, Err(Fail::Conflict(_))));
    assert_eq!(
        s.start(QUOTA).await,
        Err("A detach is already running.".into())
    );

    assert_eq!(s.ended().await, detached(1, s.object_len));
    assert_eq!(s.reads(), before + 1);
    s.local().await;
    assert!(s.file.exists());
    assert_eq!(
        s.f.db.article_repairs("repair@loopback").await.unwrap(),
        std::slice::from_ref(&s.f.patch)
    );
    // Unbound: no session, no binding, and the old test cannot bind again.
    assert_eq!(s.mode().await, None);
    assert!(s.repairs.bucket_session().is_none());
    assert_eq!(s.repairs.bucket().state(), Connection::Unbound);
    // The object stays, and nothing was deleted.
    assert!(lock(&s.server.fake.objects).contains_key(&s.stored));
    assert!(
        s.server
            .fake
            .seen()
            .iter()
            .all(|seen| seen.method != Method::DELETE)
    );
    assert_eq!(s.start(QUOTA).await, Err("No bucket is bound.".into()));
    s.close().await;
}

#[tokio::test]
async fn a_missing_object_keeps_the_binding_paused_and_a_new_request_resumes() {
    let s = setup(true, false).await;
    s.connect();
    let object = lock(&s.server.fake.objects).remove(&s.stored).unwrap();
    assert_eq!(s.start(QUOTA).await, Ok(Started::Restoring));
    let failed = s.ended().await;
    assert_eq!(failed.state, DetachState::Failed);
    assert_eq!((failed.restored, failed.unreadable), (0, 1));
    assert!(failed.reason.unwrap().contains("Detach again to resume"));
    assert_eq!(s.mode().await, Some(Mode::Paused));
    assert!(!s.file.exists());
    let copy = s.f.db.patch_copy(s.f.patch.id).await.unwrap().unwrap();
    assert!(!copy.on_disk);

    // An outage stops the run before any verdict.
    lock(&s.server.fake.objects).insert(s.stored.clone(), object);
    s.server.fake.fault(403, "AccessDenied");
    assert_eq!(s.start(QUOTA).await, Ok(Started::Restoring));
    let outage = s.ended().await;
    assert_eq!((outage.state, outage.unreadable), (DetachState::Failed, 0));
    assert!(
        outage
            .reason
            .unwrap()
            .contains(&Problem::Permission.to_string())
    );
    assert_eq!(s.mode().await, Some(Mode::Paused));

    assert_eq!(s.start(QUOTA).await, Ok(Started::Restoring));
    assert_eq!(s.ended().await, detached(1, s.object_len));
    s.local().await;
    assert_eq!(s.mode().await, None);
    s.close().await;
}

#[tokio::test]
async fn an_interrupted_detach_resumes_from_the_local_file_without_a_download() {
    let s = setup(true, true).await;
    s.connect();
    let before = s.reads();
    assert_eq!(s.start(QUOTA).await, Ok(Started::Restoring));
    assert_eq!(s.ended().await, detached(1, 0));
    assert_eq!(s.reads(), before);
    s.local().await;
    assert_eq!(s.mode().await, None);
    s.close().await;
}

#[tokio::test]
async fn with_nothing_to_download_a_detach_needs_no_connection() {
    let s = setup(false, true).await;
    let requests = s.server.fake.seen().len();
    assert!(s.repairs.bucket_session().is_none());
    assert_eq!(s.start(QUOTA).await, Ok(Started::Detached));
    assert_eq!(s.repairs.bucket().detach_progress(), Some(detached(0, 0)));
    assert_eq!(s.server.fake.seen().len(), requests);
    assert_eq!(s.mode().await, None);
    s.local().await;
    // A historical verification no longer turns local damage into a bucket outage.
    std::fs::remove_file(&s.file).unwrap();
    let article = infinidysk_nntp::RepairKey::Article("repair@loopback");
    assert!(matches!(
        s.repairs.read(article).await,
        Err(infinidysk_nntp::Error::DamagedRepair(_))
    ));
    assert_eq!(s.server.fake.seen().len(), requests);
    s.close().await;
}

#[tokio::test]
async fn a_refused_detach_changes_nothing() {
    let s = setup(true, false).await;
    // Not connected: the bucket-only repair cannot come back.
    let refused = s.start(QUOTA).await.unwrap_err();
    assert!(refused.contains("not connected"), "{refused}");
    s.connect();
    // Past the normal storage without consent.
    let refused = s.start(1).await.unwrap_err();
    assert!(refused.contains("Confirm the expansion"), "{refused}");
    assert_eq!(s.mode().await, Some(Mode::Active));
    assert_eq!(s.repairs.bucket().detach_progress(), None);
    assert!(!s.file.exists());
    s.close().await;
}

#[test]
fn the_space_check_follows_the_restore_rules() {
    const GB: u64 = 1_000_000_000;
    let over = preflight(3 * GB, 2 * GB, 10, 4 * GB, false, Some(100 * GB)).unwrap_err();
    assert!(
        over.contains("grows to 5.0 GB, more than its normal 4.0 GB"),
        "{over}"
    );
    assert_eq!(
        preflight(3 * GB, 2 * GB, 10, 4 * GB, true, Some(100 * GB)),
        Ok(())
    );
    // The files plus a reserve of at least 1 GB.
    assert!(preflight(0, GB, 1, 4 * GB, false, Some(2 * GB - 1)).is_err());
    assert_eq!(preflight(0, GB, 0, 4 * GB, false, Some(2 * GB)), Ok(()));
    assert!(preflight(0, GB, 0, 4 * GB, false, None).is_err());
}
