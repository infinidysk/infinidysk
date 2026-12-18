//! The background copy loop against the loopback HTTPS server and a generated repair.

use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use infinidysk_core::repair::Patch;
use infinidysk_core::{ByteRange, PatchId};
use infinidysk_db::repair_bucket::{Binding, Mode, PatchCopy};
use tokio::sync::{Notify, Semaphore};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::super::copy::run;
use super::super::format::{Envelope, verify_patch};
use super::{Fault, Server, lock, server};
use crate::repair::tests::{DATA, Fixture};
use crate::repair::{Repairs, install};

struct Copying {
    cancel: CancellationToken,
    wake: Arc<Notify>,
    task: JoinHandle<()>,
}

impl Copying {
    async fn stop(self) {
        self.cancel.cancel();
        tokio::time::timeout(Duration::from_secs(1), self.task)
            .await
            .expect("the copy loop stops promptly")
            .expect("the copy loop does not panic");
    }
}

struct Setup {
    f: Fixture,
    server: Server,
    repairs: Arc<Repairs>,
    binding: Binding,
}

async fn setup() -> Setup {
    let f = Fixture::new().await;
    let server = server().await;
    let client = infinidysk_nntp::Client::new([]);
    let repairs = install(&client, f.db.clone(), f.root.join("repairs"));
    let binding =
        f.db.bind_repair_bucket([7; 32], "marker/1", [8; 32], Mode::Active, 1)
            .await
            .unwrap()
            .unwrap();
    Setup {
        f,
        server,
        repairs,
        binding,
    }
}

impl Setup {
    fn start(&self) -> Copying {
        let cancel = CancellationToken::new();
        let wake = Arc::new(Notify::new());
        let (repairs, binding, bucket) = (
            Arc::clone(&self.repairs),
            self.binding.clone(),
            self.server.connect(),
        );
        let task = tokio::spawn({
            let (cancel, wake) = (cancel.clone(), Arc::clone(&wake));
            async move {
                let slot = Semaphore::new(1);
                run(
                    &repairs,
                    &binding,
                    &bucket,
                    super::super::WriteMode::Conditional,
                    &slot,
                    &wake,
                    &cancel,
                )
                .await;
            }
        });
        Copying { cancel, wake, task }
    }

    async fn copy(&self, patch: &Patch) -> Option<PatchCopy> {
        self.f.db.patch_copy(patch.id).await.unwrap()
    }

    /// The object the fixture's article encodes to, by its full key on the server.
    fn object(patch: &Patch) -> (String, Vec<u8>, [u8; 32]) {
        let envelope = Envelope::patch(patch, DATA).unwrap();
        let object = [envelope.header_bytes(), DATA].concat();
        (
            format!("infinidysk/{}", envelope.key()),
            object,
            *envelope.digest(),
        )
    }

    fn local(&self, patch: &Patch) -> Vec<u8> {
        self.repairs
            .store(u64::MAX)
            .unwrap()
            .read_untouched(patch)
            .unwrap()
            .data
            .to_vec()
    }

    async fn close(self) {
        drop(self.repairs);
        self.f.close().await;
    }
}

pub(super) async fn until<F: Future<Output = bool>>(what: &str, mut check: impl FnMut() -> F) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while !check().await {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting until {what}"));
}

fn puts(server: &Server) -> usize {
    server
        .fake
        .seen()
        .iter()
        .filter(|s| s.method == axum::http::Method::PUT)
        .count()
}

#[tokio::test]
async fn a_publication_wakes_the_loop_and_every_page_is_copied_and_verified() {
    let s = setup().await;
    let copying = s.start();
    // Five repairs span three pages of two.
    let mut patches = vec![s.f.patch.clone()];
    for n in 1..5_u64 {
        let mut patch = s.f.patch.clone();
        patch.id = PatchId::new();
        patch.source.message_id = Some(format!("repair{n}@loopback"));
        let start = 20_000 + n * 1000;
        patch.source.range = ByteRange {
            start,
            end: start + DATA.len() as u64,
        };
        drop(
            s.repairs
                .store(u64::MAX)
                .unwrap()
                .write(&patch, DATA, || false)
                .unwrap(),
        );
        patches.push(patch);
    }
    let file =
        s.f.root
            .join("repairs")
            .join(format!("{}.patch", s.f.patch.id));
    let read_at = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
    std::fs::File::options()
        .write(true)
        .open(&file)
        .unwrap()
        .set_modified(read_at)
        .unwrap();
    assert!(
        s.f.db
            .publish_patches((), &s.f.source, &patches)
            .await
            .unwrap()
    );
    copying.wake.notify_one();
    for patch in &patches {
        until("every repair is verified in the bucket", || async {
            s.copy(patch).await.is_some_and(|c| c.verified_at.is_some())
        })
        .await;
    }
    for patch in &patches {
        let copy = s.copy(patch).await.unwrap();
        let (key, object, digest) = Setup::object(patch);
        assert!(copy.on_disk && copy.error.is_none());
        assert_eq!(format!("infinidysk/{}", copy.object.key), key);
        assert_eq!(copy.object.sha256, digest);
        assert_eq!(copy.object.encoded_bytes, object.len() as u64);
        let stored = lock(&s.server.fake.objects).get(&key).cloned().unwrap();
        assert_eq!(verify_patch(&stored, patch, &digest).unwrap(), DATA);
    }
    assert_eq!(s.server.fake.keys().len(), patches.len());
    assert!(
        s.server
            .fake
            .seen()
            .iter()
            .all(|r| matches!(r.method, axum::http::Method::PUT | axum::http::Method::GET))
    );
    // A background copy is not a client read: the eviction order stays.
    assert_eq!(
        std::fs::metadata(&file).unwrap().modified().unwrap(),
        read_at
    );
    copying.stop().await;
    s.close().await;
}

#[tokio::test]
async fn a_failed_upload_keeps_the_local_repair_and_is_retried_after_a_restart() {
    let s = setup().await;
    s.f.publish().await;
    // The first PUT is stored but its reply is lost, then the service fails every read
    // back and every write until the restart.
    lock(&s.server.fake.faults).push_back(Fault {
        status: 500,
        code: "InternalError",
        commit: true,
    });
    for _ in 0..200 {
        s.server.fake.fault(500, "InternalError");
    }
    let copying = s.start();
    until("the failure is recorded", || async {
        s.copy(&s.f.patch).await.is_some_and(|c| c.attempts >= 1)
    })
    .await;
    copying.stop().await;
    let copy = s.copy(&s.f.patch).await.unwrap();
    assert_eq!(copy.error.as_deref(), Some("server"));
    assert!(copy.on_disk && copy.verified_at.is_none());
    assert_eq!(s.local(&s.f.patch), DATA);

    lock(&s.server.fake.faults).clear();
    let copying = s.start();
    until("the copy is verified after the restart", || async {
        s.copy(&s.f.patch)
            .await
            .is_some_and(|c| c.verified_at.is_some())
    })
    .await;
    copying.stop().await;
    let copy = s.copy(&s.f.patch).await.unwrap();
    assert!(copy.error.is_none() && copy.retry_at.is_none());
    let (key, object, _) = Setup::object(&s.f.patch);
    assert_eq!(
        lock(&s.server.fake.objects).get(&key).unwrap().as_ref(),
        object
    );
    assert_eq!(s.local(&s.f.patch), DATA);
    s.close().await;
}

#[tokio::test]
async fn another_object_at_the_key_is_never_confirmed_or_replaced() {
    let s = setup().await;
    s.f.publish().await;
    let (key, object, _) = Setup::object(&s.f.patch);
    let mut other = object.clone();
    *other.last_mut().unwrap() ^= 1;
    lock(&s.server.fake.objects).insert(key.clone(), other.clone().into());
    let copying = s.start();
    until("the mismatch is recorded", || async {
        s.copy(&s.f.patch)
            .await
            .is_some_and(|c| c.error.as_deref() == Some("mismatch"))
    })
    .await;
    copying.stop().await;
    let copy = s.copy(&s.f.patch).await.unwrap();
    assert!(copy.on_disk && copy.verified_at.is_none() && copy.retry_at.is_some());
    assert_eq!(
        lock(&s.server.fake.objects).get(&key).unwrap().as_ref(),
        other
    );
    assert_eq!(s.local(&s.f.patch), DATA);
    s.close().await;
}

#[tokio::test]
async fn a_cancelled_loop_or_a_changed_source_confirms_nothing() {
    let s = setup().await;
    s.f.publish().await;
    *lock(&s.server.fake.delay) = Duration::from_secs(3);
    let copying = s.start();
    until("the upload starts", || async { puts(&s.server) == 1 }).await;
    // Stops during the upload, long before the reply.
    copying.stop().await;
    let copy = s.copy(&s.f.patch).await.unwrap();
    assert!(copy.verified_at.is_none() && copy.error.is_none());

    *lock(&s.server.fake.delay) = Duration::from_millis(300);
    let copying = s.start();
    until("the upload starts again", || async { puts(&s.server) == 2 }).await;
    s.f.db
        .update_blob(s.f.source.nzb(), b"changed source")
        .await
        .unwrap();
    let reads = || {
        s.server
            .fake
            .seen()
            .iter()
            .filter(|r| r.method == axum::http::Method::GET)
            .count()
    };
    until("the upload is read back", || async { reads() >= 1 }).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    copying.stop().await;
    let copy = s.copy(&s.f.patch).await.unwrap();
    assert!(copy.verified_at.is_none());
    assert_eq!(
        s.f.db
            .pending_patch_copies(&s.binding, None, i64::MAX, 10)
            .await
            .unwrap(),
        []
    );
    assert_eq!(s.local(&s.f.patch), DATA);
    s.close().await;
}
