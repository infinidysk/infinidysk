//! SQLite backups of repairs kept only in the bucket, against the loopback HTTPS server
//! and the runtime's own session.

use std::sync::Arc;
use std::time::Duration;

use infinidysk_db::Db;
use infinidysk_db::repair_bucket::Object;
use infinidysk_nntp::Client;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::super::format::Envelope;
use super::activation::{ON, activate, connector, off, save};
use super::copy::until;
use super::{Server, lock, server};
use crate::repair::tests::{DATA, Fixture};
use crate::repair::{READERS, Repairs, install, install_with};

struct Setup {
    f: Fixture,
    server: Server,
    client: Client,
    repairs: Arc<Repairs>,
    /// The object's full key on the server and its bytes.
    key: String,
    object: Vec<u8>,
}

/// A published repair copied to the bucket and released locally, as eviction leaves it,
/// with uploads paused afterwards: reads must work either way.
async fn setup() -> Setup {
    let f = Fixture::new().await;
    f.publish().await;
    let server = server().await;
    let client = Client::new([]);
    let repairs = install_with(
        &client,
        f.db.clone(),
        f.root.join("repairs"),
        connector(&server),
        ON,
    );
    repairs
        .bucket()
        .start(&off(&server), CancellationToken::new());
    activate(&server, repairs.bucket()).await;
    let binding = repairs.bucket_session().unwrap().binding.clone();
    let db = &f.db;
    let work = db
        .pending_patch_copies(&binding, None, i64::MAX, 1)
        .await
        .unwrap()
        .pop()
        .unwrap();
    let envelope = Envelope::patch(&f.patch, DATA).unwrap();
    let key = format!("infinidysk/{}", envelope.key());
    let object = [envelope.header_bytes(), DATA].concat();
    lock(&server.fake.objects).insert(key.clone(), object.clone().into());
    let planned = Object {
        key: envelope.key(),
        sha256: *envelope.digest(),
        encoded_bytes: envelope.object_len(),
    };
    assert!(db.plan_patch_copy(&binding, &work, &planned).await.unwrap());
    assert!(
        db.confirm_patch_copy(&binding, &work, &planned, 1)
            .await
            .unwrap()
    );
    assert!(
        db.release_patch_copy(&binding, &work, &planned, 2)
            .await
            .unwrap()
    );
    std::fs::remove_file(f.root.join("repairs").join(format!("{}.patch", f.patch.id))).unwrap();
    repairs
        .bucket()
        .set_uploads(false)
        .await
        .unwrap_or_else(|_| panic!("uploads pause"));
    assert_eq!(repairs.bucket_session().unwrap().write_mode, None);
    Setup {
        f,
        server,
        client,
        repairs,
        key,
        object,
    }
}

impl Setup {
    fn gets(&self) -> usize {
        self.server
            .fake
            .seen()
            .iter()
            .filter(|s| s.method == axum::http::Method::GET && s.path.ends_with(&self.key))
            .count()
    }

    async fn backup(&self, name: &str) -> anyhow::Result<()> {
        self.repairs
            .backup_into(&self.f.root.join(name), &CancellationToken::new())
            .await
    }

    /// The live catalog still names the repair as kept only in the bucket.
    async fn still_bucket_only(&self) {
        let copy = self
            .f
            .db
            .patch_copy(self.f.patch.id)
            .await
            .unwrap()
            .unwrap();
        assert!(!copy.on_disk && copy.verified_at.is_some());
        assert_eq!(
            self.f.db.article_repairs("repair@loopback").await.unwrap(),
            std::slice::from_ref(&self.f.patch)
        );
    }

    async fn close(self) {
        drop((self.repairs, self.client));
        self.f.close().await;
    }
}

#[tokio::test]
async fn a_backup_fetches_bucket_only_repairs_outside_every_lock_and_restores_offline() {
    let s = setup().await;
    *lock(&s.server.fake.delay) = Duration::from_millis(500);
    let backup = s.f.root.join("backup.sqlite");
    let task = tokio::spawn({
        let (repairs, backup) = (Arc::clone(&s.repairs), backup.clone());
        async move {
            repairs
                .backup_into(&backup, &CancellationToken::new())
                .await
        }
    });
    until("the backup requests the repair", || async { s.gets() == 1 }).await;
    // Only the shared background slot is held across the request.
    assert!(s.repairs.lifecycle.try_lock().is_ok());
    assert_eq!(s.repairs.readers.available_permits(), READERS);
    let session = s.repairs.bucket_session().unwrap();
    assert_eq!(session.background.available_permits(), 0);
    tokio::time::timeout(Duration::from_secs(10), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(session.background.available_permits(), 1);
    assert_eq!(s.gets(), 1, "one exact GET per article");
    // The live store gets no refill and the live catalog stays as it was.
    s.still_bucket_only().await;
    assert!(
        !s.f.root
            .join("repairs")
            .join(format!("{}.patch", s.f.patch.id))
            .exists()
    );

    // The backup restores without the bucket or the original store.
    let gets = s.server.fake.seen().len();
    let restored = Db::connect(&crate::app::sqlite_url(&backup)).await.unwrap();
    assert_eq!(
        restored
            .repair_payload(s.f.patch.id)
            .await
            .unwrap()
            .as_deref(),
        Some(DATA)
    );
    let client = Client::new([]);
    let offline = install(&client, restored.clone(), s.f.root.join("restored"));
    offline.restore_embedded().await.unwrap();
    assert!(
        restored
            .patch_copy(s.f.patch.id)
            .await
            .unwrap()
            .unwrap()
            .on_disk
    );
    assert!(
        restored
            .repair_payload(s.f.patch.id)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        client
            .repaired("repair@loopback", None)
            .await
            .unwrap()
            .unwrap()
            .data
            .as_ref(),
        DATA
    );
    assert_eq!(s.server.fake.seen().len(), gets);
    drop((offline, client));
    restored.close().await;
    s.close().await;
}

#[tokio::test]
async fn a_backup_fails_when_a_bucket_only_repair_cannot_be_fetched_and_verified() {
    let s = setup().await;
    let failed = |result: anyhow::Result<()>| {
        let error = result.unwrap_err().to_string();
        assert!(
            error.contains("could not be added to the backup"),
            "{error}"
        );
        error
    };
    // An outage, a wrong object and a missing one each fail the backup.
    s.server.fake.fault(403, "AccessDenied");
    failed(s.backup("denied.sqlite").await);
    let mut other = s.object.clone();
    *other.last_mut().unwrap() ^= 1;
    lock(&s.server.fake.objects).insert(s.key.clone(), other.into());
    failed(s.backup("corrupt.sqlite").await);
    lock(&s.server.fake.objects).remove(&s.key);
    failed(s.backup("missing.sqlite").await);
    lock(&s.server.fake.objects).insert(s.key.clone(), s.object.clone().into());

    // Cancelling the backup or its session stops the request.
    *lock(&s.server.fake.delay) = Duration::from_secs(5);
    let cancel = CancellationToken::new();
    let task = tokio::spawn({
        let (repairs, path, cancel) = (
            Arc::clone(&s.repairs),
            s.f.root.join("cancelled.sqlite"),
            cancel.clone(),
        );
        async move { repairs.backup_into(&path, &cancel).await }
    });
    let gets = s.gets();
    until("the backup requests the repair", || async {
        s.gets() > gets
    })
    .await;
    cancel.cancel();
    let error = tokio::time::timeout(Duration::from_secs(1), task)
        .await
        .expect("a cancelled backup stops promptly")
        .unwrap()
        .unwrap_err();
    assert_eq!(error.to_string(), "backup cancelled");
    let task = tokio::spawn({
        let repairs = Arc::clone(&s.repairs);
        let path = s.f.root.join("turned-off.sqlite");
        async move { repairs.backup_into(&path, &CancellationToken::new()).await }
    });
    let gets = s.gets();
    until("the backup requests the repair", || async {
        s.gets() > gets
    })
    .await;
    // Turning the bucket off cancels the session, then waits for the lifecycle lock.
    tokio::time::timeout(
        Duration::from_secs(1),
        save(
            s.repairs.bucket(),
            &s.server.settings(),
            &off(&s.server),
            Uuid::new_v4(),
        ),
    )
    .await
    .expect("the backup holds no lock while it waits for the bucket")
    .unwrap_or_else(|_| panic!("turning the bucket off"));
    let error = tokio::time::timeout(Duration::from_secs(1), task)
        .await
        .expect("a cancelled session stops the backup promptly")
        .unwrap();
    failed(error);
    *lock(&s.server.fake.delay) = Duration::ZERO;

    // Without a session the reference is never dropped from the copy.
    assert!(s.repairs.bucket_session().is_none());
    failed(s.backup("off.sqlite").await);
    s.still_bucket_only().await;
    s.close().await;
}

#[tokio::test]
async fn backup_replaces_a_damaged_embedded_article_from_the_bucket() {
    let s = setup().await;
    let pool = sqlx::SqlitePool::connect(&crate::app::sqlite_url(&s.f.root.join("data.sqlite")))
        .await
        .unwrap();
    sqlx::query("UPDATE repair_patches SET backup_payload = X'00'")
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;
    s.backup("fixed.sqlite").await.unwrap();
    assert_eq!(s.gets(), 1);
    assert_eq!(
        s.f.db.repair_payload(s.f.patch.id).await.unwrap(),
        Some(vec![0])
    );
    s.close().await;
}
