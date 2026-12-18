//! A published repair with a verified copy on the loopback S3 server, and a store one
//! byte too small for the reserve beside it.

use std::path::PathBuf;
use std::time::Duration;

use axum::http::Method;
use infinidysk_db::repair_bucket::Object;
use infinidysk_nntp::Client;
use infinidysk_vfs::{Delivery, Handle, Node, Origin};

use super::super::tests::{Absent, Server, lock, server};
use super::super::{Stored, WriteMode};
use super::*;
use crate::repair::tests::{DATA, Fixture};

pub(in crate::repair::bucket) struct Setup {
    pub(in crate::repair::bucket) f: Fixture,
    pub(in crate::repair::bucket) server: Server,
    pub(in crate::repair::bucket) bucket: Bucket,
    pub(in crate::repair::bucket) repairs: Arc<Repairs>,
    pub(in crate::repair::bucket) vfs: Arc<Vfs>,
    pub(in crate::repair::bucket) binding: Binding,
    pub(in crate::repair::bucket) slot: Arc<Semaphore>,
    pub(in crate::repair::bucket) cancel: CancellationToken,
    pub(in crate::repair::bucket) file: PathBuf,
    /// The object's key below the prefix, and as the server stores it.
    pub(in crate::repair::bucket) key: String,
    pub(in crate::repair::bucket) stored: String,
    pub(in crate::repair::bucket) object: Vec<u8>,
    pub(in crate::repair::bucket) size: u64,
    /// Object reads before the test starts: the read-back of the upload.
    pub(in crate::repair::bucket) uploaded: usize,
}

pub(in crate::repair::bucket) async fn setup() -> Setup {
    let f = Fixture::new().await;
    f.publish().await;
    let client = Arc::new(Client::new([]));
    let repairs = crate::repair::install(&client, f.db.clone(), f.root.join("repairs"));
    let vfs = Arc::new(
        Vfs::new(
            f.db.clone(),
            client,
            infinidysk_stream::Budget::new(1_000_000),
            0,
            "/mnt",
        )
        .with_repair_publisher(),
    );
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
    let size = std::fs::metadata(&file).unwrap().len();
    let stored = lock(&server.fake.objects)
        .keys()
        .find(|stored| stored.ends_with(&key))
        .unwrap()
        .clone();
    let uploaded = reads(&server, &key);
    Setup {
        f,
        server,
        bucket,
        repairs,
        vfs,
        binding,
        slot: Arc::new(Semaphore::new(1)),
        cancel: CancellationToken::new(),
        file,
        key,
        stored,
        object,
        size,
        uploaded,
    }
}

fn reads(server: &Server, key: &str) -> usize {
    server
        .fake
        .seen()
        .iter()
        .filter(|seen| seen.method == Method::GET && seen.path.ends_with(key))
        .count()
}

impl Setup {
    /// One byte short of the reserve beside the stored file.
    pub(in crate::repair::bucket) const fn room(&self) -> Room {
        Room {
            capacity: self.size,
            reserve: 1,
        }
    }

    async fn trim(&self) -> Trimmed {
        trim(
            &self.repairs,
            &self.vfs,
            &self.binding,
            &self.bucket,
            &self.slot,
            &self.cancel,
            self.room(),
        )
        .await
        .unwrap()
    }

    fn spawn(&self) -> tokio::task::JoinHandle<Trimmed> {
        let (repairs, vfs, binding, bucket, slot, cancel, room) = (
            Arc::clone(&self.repairs),
            Arc::clone(&self.vfs),
            self.binding.clone(),
            self.bucket.clone(),
            Arc::clone(&self.slot),
            self.cancel.clone(),
            self.room(),
        );
        tokio::spawn(async move {
            trim(&repairs, &vfs, &binding, &bucket, &slot, &cancel, room)
                .await
                .unwrap()
        })
    }

    /// Reads of the repair's object the bucket served.
    pub(in crate::repair::bucket) fn reads(&self) -> usize {
        reads(&self.server, &self.key) - self.uploaded
    }

    /// Waits until the bucket has served `count` reads of the repair's object.
    pub(in crate::repair::bucket) async fn object_reads(&self, count: usize) {
        for _ in 0..500 {
            if self.reads() >= count {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the object was not read {count} times");
    }

    /// The local file still serves the repair, and its row still says so.
    pub(in crate::repair::bucket) async fn kept(&self) {
        let body = self
            .repairs
            .store(u64::MAX)
            .unwrap()
            .read_untouched(&self.f.patch)
            .unwrap();
        assert_eq!(body.data.as_ref(), DATA);
        assert!(
            self.f
                .db
                .patch_copy(self.f.patch.id)
                .await
                .unwrap()
                .unwrap()
                .on_disk
        );
    }

    async fn open(&self) -> Handle {
        let item = self
            .f
            .db
            .item_by_path("/content/source.bin")
            .await
            .unwrap()
            .unwrap();
        self.vfs
            .open(
                &Node::Item(item),
                Origin {
                    delivery: Delivery::WebDav,
                    client: "test".into(),
                    player: None,
                },
            )
            .await
            .unwrap()
            .unwrap()
    }

    pub(in crate::repair::bucket) async fn close(self) {
        drop((self.vfs, self.repairs));
        self.f.close().await;
    }
}

fn nothing(stop: Stop) -> Trimmed {
    Trimmed {
        files: 0,
        bytes: 0,
        unconfirmed: Vec::new(),
        stop,
    }
}

#[tokio::test]
async fn a_verified_copy_leaves_the_disk_under_pressure_and_keeps_its_repair() {
    assert_eq!(RESERVE_BYTES, 256_000_000 + 1024 * 8192);
    let s = setup().await;
    // A few bytes in a 4 GB store need no room.
    let roomy = trim(
        &s.repairs,
        &s.vfs,
        &s.binding,
        &s.bucket,
        &s.slot,
        &s.cancel,
        Room::STORE,
    )
    .await
    .unwrap();
    assert_eq!(roomy, nothing(Stop::Room));
    s.kept().await;

    let trimmed = s.trim().await;
    assert_eq!(
        trimmed,
        Trimmed {
            files: 1,
            bytes: s.size,
            unconfirmed: Vec::new(),
            stop: Stop::Room,
        }
    );
    assert!(!s.file.exists());
    assert_eq!(s.repairs.store(u64::MAX).unwrap().used_bytes().unwrap(), 0);
    // A new connection sees the committed state: same repair, bucket-only copy.
    let db = infinidysk_db::Db::connect(&crate::app::sqlite_url(&s.f.root.join("data.sqlite")))
        .await
        .unwrap();
    let copy = db.patch_copy(s.f.patch.id).await.unwrap().unwrap();
    assert!(!copy.on_disk);
    assert!(copy.verified_at.unwrap() > 2);
    assert_eq!(
        db.article_repairs("repair@loopback").await.unwrap(),
        std::slice::from_ref(&s.f.patch)
    );
    db.close().await;
    // The object was not touched and still proves the article.
    let stored = s
        .bucket
        .get(
            Lane::Background,
            &Key::new(s.key.clone()).unwrap(),
            1 << 20,
            None,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.as_ref(), s.object.as_slice());
    assert_eq!(s.trim().await, nothing(Stop::Room));
    s.close().await;
}

#[tokio::test]
async fn nothing_leaves_while_paused_stale_cancelled_or_beside_a_rollback_copy() {
    let mut s = setup().await;
    let paused =
        s.f.db
            .revise_repair_bucket(&s.binding, Mode::Paused)
            .await
            .unwrap()
            .unwrap();
    let stale = std::mem::replace(&mut s.binding, paused);
    assert_eq!(s.trim().await, nothing(Stop::Inactive));
    let active =
        s.f.db
            .revise_repair_bucket(&s.binding, Mode::Active)
            .await
            .unwrap()
            .unwrap();
    s.binding = stale;
    assert_eq!(s.trim().await, nothing(Stop::Inactive));
    s.binding = active;

    // Any saved database, even one that keeps no repair of its own, and a failed scan.
    let undo = s.f.root.join("data.sqlite.before-restore");
    s.f.db.backup_into(&undo, || false).await.unwrap();
    assert_eq!(s.trim().await, nothing(Stop::Rollback));
    std::fs::write(&undo, b"").unwrap();
    assert_eq!(s.trim().await, nothing(Stop::Rollback));
    assert!(s.repairs.cleanup_pause().is_some());
    std::fs::remove_file(&undo).unwrap();

    s.cancel.cancel();
    assert_eq!(s.trim().await, nothing(Stop::Cancelled));
    s.kept().await;
    assert_eq!(s.reads(), 0, "no pass read the object");
    s.cancel = CancellationToken::new();
    assert_eq!(s.trim().await.files, 1);
    s.close().await;
}

#[tokio::test]
async fn an_outage_or_a_bad_object_keeps_the_local_copy() {
    let s = setup().await;
    // The marker read is refused: the destination is unclear.
    s.server.fake.fault(403, "AccessDenied");
    assert_eq!(s.trim().await, nothing(Stop::Outage(Problem::Permission)));
    s.kept().await;

    let id = s.f.patch.id;
    lock(&s.server.fake.objects).remove(&s.stored);
    let missing = s.trim().await;
    assert_eq!(missing.unconfirmed, [(id, Problem::Missing)]);
    assert_eq!((missing.files, missing.stop), (0, Stop::Candidates));
    s.kept().await;

    let mut other = s.object.clone();
    *other.last_mut().unwrap() ^= 1;
    lock(&s.server.fake.objects).insert(s.stored.clone(), other.into());
    assert_eq!(s.trim().await.unconfirmed, [(id, Problem::Mismatch)]);
    s.kept().await;

    // A refused object read, unlike a missing key, stops the pass.
    lock(&s.server.fake.objects).remove(&s.stored);
    *lock(&s.server.fake.absent) = Absent::Denied;
    assert_eq!(s.trim().await, nothing(Stop::Outage(Problem::Permission)));
    s.kept().await;

    *lock(&s.server.fake.absent) = Absent::NoSuchKey;
    lock(&s.server.fake.objects).insert(s.stored.clone(), s.object.clone().into());
    assert_eq!(s.trim().await.files, 1);
    s.close().await;
}

#[tokio::test]
async fn new_pins_readers_and_a_changed_binding_are_rechecked_after_the_read() {
    let mut s = setup().await;
    // An open file pins its repairs: no object read.
    let reader = s.open().await;
    assert_eq!(s.trim().await, nothing(Stop::Candidates));
    drop(reader);
    assert_eq!(s.reads(), 0);

    // A file opened while the object is read.
    let lifecycle = s.repairs.lifecycle.lock().await;
    let pass = s.spawn();
    s.object_reads(1).await;
    let reader = s.open().await;
    drop(lifecycle);
    assert_eq!(pass.await.unwrap(), nothing(Stop::Candidates));
    s.kept().await;
    drop(reader);

    // The binding changes while the object is read.
    let lifecycle = s.repairs.lifecycle.lock().await;
    let pass = s.spawn();
    s.object_reads(2).await;
    let revised =
        s.f.db
            .revise_repair_bucket(&s.binding, Mode::Active)
            .await
            .unwrap()
            .unwrap();
    drop(lifecycle);
    assert_eq!(pass.await.unwrap(), nothing(Stop::Inactive));
    s.kept().await;
    s.binding = revised;

    // A local read in progress finishes before the file goes.
    let reading = Arc::clone(&s.repairs.readers)
        .acquire_owned()
        .await
        .unwrap();
    let pass = s.spawn();
    // The drain holds every other permit while it waits for this one.
    for _ in 0..500 {
        if s.repairs.readers.available_permits() == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(s.repairs.readers.available_permits(), 0);
    assert_eq!(s.reads(), 3);
    assert!(!pass.is_finished());
    assert!(s.file.exists());
    drop(reading);
    assert_eq!(pass.await.unwrap().files, 1);
    assert!(!s.file.exists());
    s.close().await;
}
