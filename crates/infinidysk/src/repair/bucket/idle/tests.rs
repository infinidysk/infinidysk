//! Rounds against the trim fixture: one published repair with a verified copy on the
//! loopback S3 server, in a store one byte short of the reserve.

use axum::http::Method;

use super::super::tests::lock;
use super::super::trim::tests::{Setup, setup};
use super::*;
use crate::repair::tests::DATA;

fn start(s: &Setup) -> Idler<'_> {
    Idler {
        repairs: &s.repairs,
        vfs: &s.vfs,
        binding: &s.binding,
        bucket: &s.bucket,
        slot: &s.slot,
        cancel: &s.cancel,
        room: s.room(),
        suspects: HashMap::new(),
        failures: 0,
        troubled: false,
    }
}

/// The key the server stores `key` below the prefix as.
fn stored(s: &Setup, key: &str) -> String {
    lock(&s.server.fake.objects)
        .keys()
        .find(|stored| stored.ends_with(key))
        .unwrap()
        .clone()
}

#[tokio::test]
async fn cleanup_runs_before_trim_and_may_leave_live_copies_alone() {
    let s = setup().await;
    // An unused file of the same size: removing it alone makes room.
    let mut unused = s.f.patch.clone();
    unused.id = infinidysk_core::PatchId::new();
    unused.source.message_id = Some("unused@loopback".into());
    drop(
        s.repairs
            .store(u64::MAX)
            .unwrap()
            .write(&unused, DATA, || false)
            .unwrap(),
    );
    let mut idler = start(&s);
    idler.room = Room {
        capacity: s.size + 1,
        reserve: 1,
    };
    assert_eq!(idler.round().await, Next::Wake);
    assert_eq!(s.reads(), 0, "trim found room without reading the bucket");
    s.kept().await;
    let store = s.repairs.store(u64::MAX).unwrap();
    assert!(store.read_untouched(&unused).is_err());
    assert_eq!(store.used_bytes().unwrap(), s.size);
    drop(store);

    // Without that file, the verified copy goes.
    let mut idler = start(&s);
    assert_eq!(idler.round().await, Next::Wake);
    assert!(!s.file.exists());
    drop(idler);
    s.close().await;
}

/// Whether the copy is still verified; its local file always stays.
async fn verified(s: &Setup) -> bool {
    let copy = s.f.db.patch_copy(s.f.patch.id).await.unwrap().unwrap();
    assert!(copy.on_disk, "the local file stays");
    copy.verified_at.is_some()
}

#[tokio::test]
async fn a_copy_is_lost_only_after_two_matching_reads_and_a_good_marker() {
    let s = setup().await;
    let id = s.f.patch.id;
    let object = lock(&s.server.fake.objects).remove(&s.stored).unwrap();
    let mut idler = start(&s);
    assert_eq!(idler.round().await, Next::Pause(PAUSE_MIN));
    assert!(verified(&s).await, "one missing read is not a loss");
    assert_eq!(idler.suspects.get(&id), Some(&Problem::Missing));

    // A destination without its marker proves nothing about the object.
    let marker = stored(&s, &s.binding.marker_key);
    let saved = lock(&s.server.fake.objects).remove(&marker).unwrap();
    assert!(matches!(idler.round().await, Next::Pause(_)));
    assert!(idler.troubled);
    assert!(verified(&s).await);
    lock(&s.server.fake.objects).insert(marker, saved);

    // Wrong bytes after a missing read start over.
    let mut other = object.to_vec();
    *other.last_mut().unwrap() ^= 1;
    lock(&s.server.fake.objects).insert(s.stored.clone(), other.into());
    idler.round().await;
    assert!(verified(&s).await);
    assert_eq!(idler.suspects.get(&id), Some(&Problem::Mismatch));
    assert!(!idler.troubled);

    idler.round().await;
    assert!(
        !verified(&s).await,
        "the second matching read records the loss"
    );
    let copy = s.f.db.patch_copy(id).await.unwrap().unwrap();
    assert_eq!(copy.error.as_deref(), Some("mismatch"));
    let pending =
        s.f.db
            .pending_patch_copies(&s.binding, None, now_ms(), 16)
            .await
            .unwrap();
    assert_eq!(
        pending.iter().map(|w| w.patch.id).collect::<Vec<_>>(),
        [id],
        "the copy loop uploads it again"
    );
    s.kept().await;
    assert!(
        s.server
            .fake
            .seen()
            .iter()
            .all(|seen| seen.method != Method::DELETE)
    );
    drop(idler);
    s.close().await;
}

#[tokio::test]
async fn uploads_do_not_cut_a_pause_short_but_a_cleanup_wake_does() {
    let s = setup().await;
    let object = lock(&s.server.fake.objects).remove(&s.stored).unwrap();
    let runtime = s.repairs.bucket();
    runtime.start(&crate::config::Par2Bucket::default(), s.cancel.clone());
    runtime.publish(Some((s.binding.clone(), s.bucket.clone(), None)));
    let task = tokio::spawn(follow(
        Arc::clone(&s.repairs),
        Arc::clone(&s.vfs),
        s.repairs.bucket_changes(),
        s.cancel.clone(),
        s.room(),
    ));
    // A read-only session cannot evict even under pressure. Testing writes
    // replaces that session and starts trim without restarting the server.
    tokio::task::yield_now().await;
    assert_eq!(s.reads(), 0);
    runtime.publish(Some((
        s.binding.clone(),
        s.bucket.clone(),
        Some(crate::repair::bucket::WriteMode::Conditional),
    )));
    // The first round starts at once, finds nothing to remove and pauses.
    s.object_reads(1).await;
    s.repairs.trim_wake.notify_one();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(s.reads(), 1, "an upload wake waits for the pause");
    assert!(s.file.exists());

    lock(&s.server.fake.objects).insert(s.stored.clone(), object);
    s.repairs.wake_cleanup();
    for _ in 0..500 {
        if !s.file.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(!s.file.exists(), "a cleanup wake starts a round");
    assert_eq!(s.reads(), 2);
    s.cancel.cancel();
    tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap();
    s.close().await;
}

#[test]
fn pauses_double_up_to_the_cap() {
    assert_eq!(backoff(0), PAUSE_MIN);
    assert_eq!(backoff(1), PAUSE_MIN * 2);
    assert_eq!(backoff(40), PAUSE_MAX);
}
