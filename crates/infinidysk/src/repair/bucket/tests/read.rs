//! Reading repairs back from the bucket through the shared repair lookup.

use infinidysk_core::repair::Omitted;
use infinidysk_db::repair_bucket::{Binding, Mode, Object};
use infinidysk_nntp::{Body, Client, Error, RepairKey, Workload};

use super::*;
use crate::repair::bucket::format::Envelope;
use crate::repair::bucket::read::{Failure, Reads, fetch_patch};
use crate::repair::tests::{DATA, Fixture};
use crate::repair::{Repairs, install};

const DESTINATION: [u8; 32] = [7; 32];
const ID: &str = "repair@loopback";

pub(super) struct Remote {
    pub(super) f: Fixture,
    pub(super) server: Server,
    bucket: Bucket,
    binding: Binding,
    object: Object,
    omitted: Option<Omitted>,
    pub(super) client: Arc<Client>,
    pub(super) repairs: Arc<Repairs>,
}

impl Remote {
    /// A published repair with a confirmed bucket copy, read through attached bucket
    /// reads. Without `local` the bucket holds the only copy.
    pub(super) async fn new(omitted: bool, local: bool) -> Self {
        let f = Fixture::seed(omitted).await;
        f.publish().await;
        let server = server().await;
        let bucket = server.connect();
        let marker = bucket.write_marker(WriteMode::Conditional).await.unwrap();
        let binding =
            f.db.bind_repair_bucket(
                DESTINATION,
                marker.key.as_str(),
                marker.sha256,
                Mode::Active,
                1,
            )
            .await
            .unwrap()
            .unwrap();
        let envelope = Envelope::patch(&f.patch, DATA).unwrap();
        let object = Object {
            key: envelope.key(),
            sha256: *envelope.digest(),
            encoded_bytes: envelope.object_len(),
        };
        let mut bytes = envelope.header_bytes().to_vec();
        bytes.extend_from_slice(DATA);
        bucket
            .store(
                WriteMode::Conditional,
                &key(&object.key),
                Bytes::from(bytes),
            )
            .await
            .unwrap();
        let work =
            f.db.pending_patch_copies(&binding, None, 0, 10)
                .await
                .unwrap()
                .remove(0);
        assert!(
            f.db.plan_patch_copy(&binding, &work, &object)
                .await
                .unwrap()
        );
        assert!(
            f.db.confirm_patch_copy(&binding, &work, &object, 2)
                .await
                .unwrap()
        );
        if !local {
            assert!(
                f.db.release_patch_copy(&binding, &work, &object, 3)
                    .await
                    .unwrap()
            );
            std::fs::remove_file(f.root.join("repairs").join(format!("{}.patch", f.patch.id)))
                .unwrap();
        }
        let omitted = omitted.then(|| Omitted {
            nzb: f.source.nzb(),
            generation: f.source.generation(),
            set: f.patch.source.set,
            file: f.patch.source.file,
            range: f.patch.source.range,
            file_length: f.patch.source.file_length,
        });
        // Count only what reads ask from here on, not the write's read-back.
        lock(&server.fake.seen).clear();
        let client = Arc::new(Client::new([]));
        let repairs = install(&client, f.db.clone(), f.root.join("repairs"));
        let remote = Self {
            f,
            server,
            bucket,
            binding: binding.clone(),
            object,
            omitted,
            client,
            repairs,
        };
        remote.attach(binding);
        remote
    }

    /// Fresh bucket reads for `binding`, as activation attaches them.
    fn attach(&self, binding: Binding) -> Arc<Reads> {
        self.repairs
            .bucket()
            .publish(Some((binding, self.bucket.clone(), None)));
        Arc::clone(&self.repairs.bucket_session().unwrap().reads)
    }

    async fn read(&self) -> Result<Option<Body>, Error> {
        match &self.omitted {
            Some(omitted) => self.repairs.read(RepairKey::Omitted(omitted)).await,
            None => self.repairs.read(RepairKey::Article(ID)).await,
        }
    }

    /// Requests for the repair's object so far.
    pub(super) fn gets(&self) -> usize {
        self.server
            .fake
            .seen()
            .iter()
            .filter(|seen| seen.method == Method::GET && seen.path.ends_with(&self.object.key))
            .count()
    }

    fn stored(&self) -> String {
        format!("infinidysk/{}", self.object.key)
    }

    pub(super) async fn close(self) {
        drop(self.repairs.lifecycle.lock().await);
        drop(self.client);
        drop(self.repairs);
        self.f.close().await;
    }
}

fn served(read: Result<Option<Body>, Error>) -> Body {
    let body = read.unwrap().expect("a repaired body");
    assert_eq!(body.data.as_ref(), DATA);
    assert_eq!(body.offset, 7000);
    assert_eq!(body.file_size, 20_000_000_000);
    body
}

#[tokio::test]
async fn waiting_readers_share_one_verified_get_of_a_bucket_only_repair() {
    let r = Remote::new(false, false).await;
    *lock(&r.server.fake.delay) = Duration::from_millis(300);
    let reads = tokio::join!(r.read(), r.read(), r.read(), r.read());
    for read in [reads.0, reads.1, reads.2, reads.3] {
        let body = served(read);
        assert_eq!((body.part, body.total), (Some(2), Some(1000)));
    }
    assert_eq!(r.gets(), 1);
    // Unrelated articles still miss without asking the bucket.
    assert!(matches!(
        r.repairs.read(RepairKey::Article("other@loopback")).await,
        Ok(None)
    ));
    assert_eq!(r.gets(), 1);
    // Once a verified refill is durable, the same request needs no second GET.
    drop(r.repairs.lifecycle.lock().await);
    assert!(
        r.f.db
            .patch_copy(r.f.patch.id)
            .await
            .unwrap()
            .unwrap()
            .on_disk
    );
    *lock(&r.server.fake.delay) = Duration::ZERO;
    let body = r.client.body(ID, Workload::Stream, None).await.unwrap();
    assert_eq!(body.data.as_ref(), DATA);
    assert_eq!(r.gets(), 1);
    r.close().await;
}

#[tokio::test]
async fn an_omitted_article_reads_its_bucket_copy() {
    let r = Remote::new(true, false).await;
    served(r.read().await);
    assert_eq!(r.gets(), 1);
    r.close().await;
}

#[tokio::test]
async fn a_good_local_copy_wins_and_a_damaged_one_falls_back_to_the_bucket() {
    let r = Remote::new(false, true).await;
    served(r.read().await);
    assert_eq!(r.gets(), 0);
    let path =
        r.f.root
            .join("repairs")
            .join(format!("{}.patch", r.f.patch.id));
    let mut corrupt = std::fs::read(&path).unwrap();
    *corrupt.last_mut().unwrap() ^= 1;
    std::fs::write(&path, corrupt).unwrap();
    served(r.read().await);
    assert_eq!(r.gets(), 1);
    r.close().await;
}

#[tokio::test]
async fn a_bucket_copy_that_cannot_be_read_is_unavailable_never_missing() {
    let r = Remote::new(false, false).await;
    // No reads: the settings are off, or keys are missing.
    r.repairs.bucket().publish(None);
    assert!(matches!(r.read().await, Err(Error::RepairUnavailable)));
    // Health must not see a provider miss in place of the repair.
    assert!(matches!(
        r.client.stat(ID, Workload::Health, None).await,
        Err(Error::RepairUnavailable)
    ));
    r.attach(Binding {
        mode: Mode::Off,
        ..r.binding.clone()
    });
    assert!(matches!(r.read().await, Err(Error::RepairUnavailable)));
    r.attach(Binding {
        destination: [8; 32],
        ..r.binding.clone()
    });
    assert!(matches!(r.read().await, Err(Error::RepairUnavailable)));
    assert_eq!(r.gets(), 0);

    // Rejected keys pause reads; after the pause one read probes and recovers.
    r.attach(r.binding.clone());
    r.server.fake.fault(403, "InvalidAccessKeyId");
    assert!(matches!(r.read().await, Err(Error::RepairUnavailable)));
    assert!(matches!(r.read().await, Err(Error::RepairUnavailable)));
    assert_eq!(r.gets(), 1, "no request during the pause");
    let reads = Arc::clone(&r.repairs.bucket_session().unwrap().reads);
    assert!(reads.problem().is_some());
    tokio::time::sleep(Duration::from_millis(1100)).await;
    // Playback must not wait for a writer or queue refills behind it.
    let busy = r.repairs.lifecycle.lock().await;
    served(r.read().await);
    drop(busy);
    assert!(reads.problem().is_none());
    assert_eq!(r.gets(), 2);
    let copy = r.f.db.patch_copy(r.f.patch.id).await.unwrap().unwrap();
    assert_eq!((copy.on_disk, copy.error), (false, None));
    r.close().await;
}

#[tokio::test]
async fn bucket_bytes_reach_only_a_current_owner_and_revision() {
    let r = Remote::new(false, false).await;
    let request = r.server.fake.hold_next();
    let changed = async {
        let _reply = request.await;
        r.f.db
            .revise_repair_bucket(&r.binding, Mode::Paused)
            .await
            .unwrap()
            .unwrap()
    };
    let (read, paused) = tokio::join!(r.read(), changed);
    assert!(matches!(read, Err(Error::RepairUnavailable)));
    // Reads of the paused revision still serve the bucket.
    r.attach(paused);
    let request = r.server.fake.hold_next();
    let changed = async {
        let _reply = request.await;
        r.f.db
            .update_blob(r.f.source.nzb(), b"changed source")
            .await
            .unwrap();
    };
    let (read, ()) = tokio::join!(r.read(), changed);
    assert!(matches!(read, Ok(None)), "the owner's NZB changed");
    assert_eq!(r.gets(), 2);
    r.close().await;
}

#[tokio::test]
async fn a_copy_is_lost_only_after_a_repeat_and_a_good_marker() {
    for corrupt in [false, true] {
        let r = Remote::new(false, false).await;
        let marker = format!("infinidysk/{}", r.binding.marker_key);
        let saved = lock(&r.server.fake.objects).remove(&marker).unwrap();
        if corrupt {
            lock(&r.server.fake.objects).insert(r.stored(), Bytes::from_static(b"other"));
        } else {
            // A denied read of a missing key is no answer.
            *lock(&r.server.fake.absent) = Absent::Denied;
            lock(&r.server.fake.objects).remove(&r.stored());
            assert!(matches!(r.read().await, Err(Error::RepairUnavailable)));
            assert_eq!(r.gets(), 1);
            *lock(&r.server.fake.absent) = Absent::NoSuchKey;
            r.attach(r.binding.clone());
        }
        let before = r.gets();
        // Without the marker the destination itself may be gone.
        assert!(matches!(r.read().await, Err(Error::RepairUnavailable)));
        assert_eq!(r.gets(), before + 2);
        let copy = r.f.db.patch_copy(r.f.patch.id).await.unwrap().unwrap();
        assert_eq!(copy.error, None);

        lock(&r.server.fake.objects).insert(marker, saved);
        let binding = if corrupt {
            r.f.db
                .revise_repair_bucket(&r.binding, Mode::Paused)
                .await
                .unwrap()
                .unwrap()
        } else {
            r.binding.clone()
        };
        r.attach(binding);
        let before_loss = infinidysk_db::now_ms();
        assert!(matches!(r.read().await, Err(Error::DamagedRepair(0))));
        assert_eq!(r.gets(), before + 4);
        let copy = r.f.db.patch_copy(r.f.patch.id).await.unwrap().unwrap();
        assert_eq!(
            (copy.on_disk, copy.verified_at, copy.error.as_deref()),
            (
                false,
                Some(3),
                Some(if corrupt { "corrupt" } else { "missing" })
            ),
            "the reference stays"
        );
        assert!(copy.retry_at.unwrap() >= before_loss + 3_600_000);
        // The recorded loss is not asked again until its retry time.
        assert!(matches!(r.read().await, Err(Error::DamagedRepair(0))));
        assert_eq!(r.gets(), before + 4);
        r.close().await;
    }
}

#[tokio::test]
async fn checking_the_marker_shares_the_articles_first_byte_deadline() {
    let r = Remote::new(false, false).await;
    lock(&r.server.fake.objects).remove(&r.stored());
    // Two missing responses fit in two seconds. A third response does not.
    *lock(&r.server.fake.delay) = Duration::from_millis(750);
    assert!(matches!(r.read().await, Err(Error::RepairUnavailable)));
    assert_eq!(r.gets(), 2);
    assert_eq!(
        r.f.db
            .patch_copy(r.f.patch.id)
            .await
            .unwrap()
            .unwrap()
            .error,
        None
    );
    r.close().await;
}

#[tokio::test]
async fn abandoned_and_cancelled_reads_stop_their_transfer() {
    let r = Remote::new(false, false).await;
    let reads = r.attach(r.binding.clone());
    {
        let request = r.server.fake.hold_next();
        tokio::select! {
            reply = request => drop(reply),
            _ = r.read() => panic!("read ended before the reply"),
        }
    }
    assert!(reads.idle(), "the last reader to leave stops the transfer");

    let started = Instant::now();
    let request = r.server.fake.hold_next();
    let cancel = async {
        let _reply = request.await;
        r.repairs.bucket().publish(None);
    };
    let (read, ()) = tokio::join!(r.read(), cancel);
    assert!(matches!(read, Err(Error::RepairUnavailable)));
    assert!(started.elapsed() < Duration::from_secs(1));
    assert!(reads.idle());
    assert!(matches!(r.read().await, Err(Error::RepairUnavailable)));
    assert_eq!(r.gets(), 2);
    r.close().await;
}

#[tokio::test]
async fn a_background_read_verifies_one_saved_object() {
    let r = Remote::new(false, false).await;
    let patch = &r.f.patch;
    let body = fetch_patch(&r.bucket, Lane::Background, patch, &r.object, None)
        .await
        .unwrap();
    assert_eq!(body.data.as_ref(), DATA);
    let wrong = Object {
        encoded_bytes: r.object.encoded_bytes + 1,
        ..r.object.clone()
    };
    assert_eq!(
        fetch_patch(&r.bucket, Lane::Background, patch, &wrong, None)
            .await
            .unwrap_err(),
        Failure::Reference
    );
    assert_eq!(r.gets(), 1, "a bad reference sends no request");
    lock(&r.server.fake.objects).remove(&r.stored());
    assert_eq!(
        fetch_patch(&r.bucket, Lane::Background, patch, &r.object, None)
            .await
            .unwrap_err(),
        Failure::Missing
    );
    r.close().await;
}
