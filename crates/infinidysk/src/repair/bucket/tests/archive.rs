//! Kept PAR2 indexes and recovery packets against the loopback HTTPS server.

use std::sync::Arc;

use infinidysk_db::repair_bucket::{Binding, Mode};
use infinidysk_par2::{CriticalSet, Id, Reader, Recovery};
use infinidysk_queue::repair::{Captured, Context, Error, Fetched, Limits, Seed, discover_seeded};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

use super::super::WriteMode;
use super::super::archive::{Archive, Kept, Stop};
use super::super::format::Envelope;
use super::{Server, lock, server};
use crate::repair::tests::Fixture;

const INDEX: &[u8] = include_bytes!("../../../../../par2/tests/fixtures/set.par2");
const VOLUME: &[u8] = include_bytes!("../../../../../par2/tests/fixtures/set.vol0+3.par2");
const SLICE: usize = 4096;
/// A recovery packet of the fixture set: PAR2 header, exponent and one slice.
const PACKET: usize = SLICE + 68;

fn set() -> Id {
    infinidysk_par2::read(INDEX).set_id.unwrap()
}

fn critical() -> CriticalSet {
    let mut reader = Reader::default();
    reader.push(INDEX);
    reader.end_volume();
    reader.critical_set(set(), usize::MAX).unwrap()
}

/// The fixture volume's recovery packets, exactly as posted.
fn packets() -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    let mut at = 0;
    while at < VOLUME.len() {
        let len = usize::try_from(u64::from_le_bytes(
            VOLUME[at + 8..at + 16].try_into().unwrap(),
        ))
        .unwrap();
        let packet = &VOLUME[at..at + len];
        if Recovery::read(packet, set(), SLICE).is_ok() {
            out.push(packet.to_vec());
        }
        at += len;
    }
    out
}

fn exponent(packet: &[u8]) -> u32 {
    Recovery::read(packet, set(), SLICE).unwrap().exponent()
}

struct Setup {
    f: Fixture,
    server: Server,
    binding: Binding,
    archive: Archive,
}

async fn setup() -> Setup {
    let f = Fixture::new().await;
    let server = server().await;
    let bucket = server.connect();
    let marker = bucket.write_marker(WriteMode::Conditional).await.unwrap();
    lock(&server.fake.seen).clear();
    let binding =
        f.db.bind_repair_bucket([7; 32], marker.key.as_str(), marker.sha256, Mode::Active, 1)
            .await
            .unwrap()
            .unwrap();
    let archive = Archive {
        bucket,
        binding: binding.clone(),
        mode: Some(WriteMode::Conditional),
        slot: Arc::new(Semaphore::new(1)),
        cancel: CancellationToken::new(),
        retry_indexes: Arc::default(),
    };
    Setup {
        f,
        server,
        binding,
        archive,
    }
}

impl Setup {
    async fn offer(&self, critical: Option<CriticalSet>, recovery: Vec<Vec<u8>>) -> Kept {
        self.archive
            .offer(
                &self.f.db,
                &self.f.source,
                set(),
                SLICE,
                Captured { critical, recovery },
            )
            .await
    }

    async fn record_inventory(&self, sets: &[Id]) {
        assert!(
            self.f
                .db
                .record_set_inventory(&self.binding, &self.f.source, sets)
                .await
                .unwrap()
        );
    }

    fn requests(&self) -> usize {
        self.server.fake.seen().len()
    }

    /// The full server key of the one stored object whose key starts with `kind`.
    fn key(&self, kind: &str, exponent: Option<u32>) -> String {
        let keys = self.server.fake.keys();
        keys.into_iter()
            .find(|k| {
                k.starts_with(&format!("infinidysk/v1/{kind}/"))
                    && exponent.is_none_or(|e| k.contains(&format!("/{e}.")))
            })
            .unwrap()
    }

    async fn close(self) {
        self.f.close().await;
    }
}

/// Discovery from `seed` alone: no provider and no posting to fall back on.
async fn discover(seed: &Seed) -> Result<Vec<Id>, Error> {
    let client = infinidysk_nntp::Client::new([]);
    let limits = Limits {
        requests: 100,
        decoded_bytes: 1_000_000,
        memory_bytes: 64_000_000,
        comparisons: 1_000_000,
        retained_bytes: 1_000_000,
    };
    discover_seeded(
        &client,
        &infinidysk_queue::nzb::Nzb::default(),
        limits,
        Context::default(),
        seed,
        &CancellationToken::new(),
    )
    .await
    .map(|seeded| {
        assert!(seeded.provider_skipped && seeded.rejected.is_empty());
        seeded.reader.sets()
    })
}

#[tokio::test]
async fn an_offered_set_seeds_discovery_and_repair_from_exact_verified_objects() {
    let s = setup().await;
    let packets = packets();
    assert_eq!(packets.len(), 3);
    // Before a full discovery recorded the set, nothing uploads.
    let kept = s.offer(Some(critical()), packets.clone()).await;
    assert_eq!(kept.stopped, Some(Stop::NoInventory));
    assert_eq!(s.requests(), 0);

    s.record_inventory(&[set()]).await;
    let kept = s.offer(Some(critical()), packets.clone()).await;
    assert_eq!(
        kept,
        Kept {
            index: true,
            packets: 3,
            stopped: None
        }
    );
    assert_eq!(s.server.fake.keys().len(), 5); // marker, index, three packets

    let seeding = s
        .archive
        .seed(&s.f.db, &s.f.source, usize::MAX)
        .await
        .unwrap();
    assert!(seeding.rejected.is_empty() && seeding.missing.is_empty() && !seeding.unavailable);
    assert_eq!(seeding.seed.inventory, [set()]);
    let [(id, index)] = seeding.seed.indexes.as_slice() else {
        panic!("one index");
    };
    assert_eq!((*id, index.as_slice()), (set(), critical().as_bytes()));
    // The payload stays in the read's buffer: header bytes remain as spare capacity.
    let key = s.key("index", None);
    let object = lock(&s.server.fake.objects)[&key].len();
    assert_eq!((index.capacity(), seeding.held_bytes), (object, object));
    assert_eq!(discover(&seeding.seed).await.unwrap(), [set()]);

    let [saved] = seeding.sets.as_slice() else {
        panic!("one saved set");
    };
    let kept_rows = s.archive.recovery(&s.f.db, &s.f.source, saved).unwrap();
    let mut exponents: Vec<u32> = packets.iter().map(|p| exponent(p)).collect();
    exponents.sort_unstable();
    assert_eq!(kept_rows.exponents, exponents);
    for packet in &packets {
        let Fetched::Packet(found) = (kept_rows.fetch)(exponent(packet), PACKET).await else {
            panic!("the packet reads back");
        };
        assert_eq!(&found, packet);
        assert_eq!(found.capacity(), PACKET + 78);
    }

    // A second offer of the same data sends nothing.
    let before = s.requests();
    let kept = s.offer(Some(critical()), packets).await;
    assert_eq!((kept.index, kept.packets, kept.stopped), (true, 0, None));
    assert_eq!(s.requests(), before);
    s.close().await;
}

#[tokio::test]
async fn a_partial_archive_still_needs_full_discovery() {
    let s = setup().await;
    let other = [9; 16];
    s.record_inventory(&[set(), other]).await;
    assert_eq!(s.offer(Some(critical()), vec![]).await.stopped, None);
    let seeding = s
        .archive
        .seed(&s.f.db, &s.f.source, usize::MAX)
        .await
        .unwrap();
    let mut inventory = vec![other, set()];
    inventory.sort_unstable();
    assert_eq!(seeding.seed.inventory, inventory);
    assert_eq!(seeding.seed.indexes.len(), 1);
    assert!(matches!(
        discover(&seeding.seed).await,
        Err(Error::Unavailable(_))
    ));

    // An index over the allowance is left out without a request: still not complete.
    let before = s.requests();
    let small = s.archive.seed(&s.f.db, &s.f.source, 100).await.unwrap();
    assert!(small.seed.indexes.is_empty() && !small.unavailable);
    assert_eq!((small.seed.inventory.len(), s.requests()), (2, before));
    s.close().await;
}

#[tokio::test]
async fn damaged_missing_or_unreachable_objects_are_told_apart() {
    let s = setup().await;
    s.record_inventory(&[set()]).await;
    let packets = packets();
    let kept = s.offer(Some(critical()), packets.clone()).await;
    assert_eq!(kept.packets, 3);
    let seeding = s
        .archive
        .seed(&s.f.db, &s.f.source, usize::MAX)
        .await
        .unwrap();
    let rows = s
        .archive
        .recovery(&s.f.db, &s.f.source, &seeding.sets[0])
        .unwrap();
    let [first, second, third] = [0, 1, 2].map(|i| exponent(&packets[i]));

    // A length the repair did not reserve is refused before any request.
    let before = s.requests();
    assert!(matches!((rows.fetch)(first, PACKET - 4).await, Fetched::Packet(p) if p.is_empty()));
    assert!(matches!(
        (rows.fetch)(60_000, PACKET).await,
        Fetched::Missing
    ));
    assert_eq!(s.requests(), before);

    // A transient miss cannot quarantine a healthy row.
    s.server.fake.fault(404, "NoSuchKey");
    assert!(matches!((rows.fetch)(first, PACKET).await, Fetched::Packet(p) if !p.is_empty()));

    // Corrupt bytes, a longer object and a missing object at the exact keys.
    let [corrupt_key, longer_key, missing_key] =
        [first, second, third].map(|e| s.key("recovery", Some(e)));
    {
        let mut objects = lock(&s.server.fake.objects);
        let mut corrupt = objects[&corrupt_key].to_vec();
        *corrupt.last_mut().unwrap() ^= 1;
        objects.insert(corrupt_key, corrupt.into());
        let longer = [objects[&longer_key].as_ref(), b"x"].concat();
        objects.insert(longer_key, longer.into());
        objects.remove(&missing_key);
    }
    let remaining = async || {
        s.f.db
            .bucket_sets(s.f.source.nzb(), s.f.source.generation())
            .await
            .unwrap()[0]
            .recovery
            .len()
    };
    let marker_key = s
        .server
        .fake
        .keys()
        .into_iter()
        .find(|k| k.ends_with(&s.binding.marker_key))
        .unwrap();
    let marker = lock(&s.server.fake.objects).remove(&marker_key).unwrap();
    assert!(matches!(
        (rows.fetch)(first, PACKET).await,
        Fetched::Unavailable
    ));
    assert_eq!(remaining().await, 3);
    lock(&s.server.fake.objects).insert(marker_key, marker);
    assert!(matches!((rows.fetch)(first, PACKET).await, Fetched::Packet(p) if p.is_empty()));
    assert!(matches!((rows.fetch)(second, PACKET).await, Fetched::Packet(p) if p.is_empty()));
    assert!(matches!(
        (rows.fetch)(third, PACKET).await,
        Fetched::Missing
    ));

    assert_eq!(remaining().await, 0);

    // An outage gives no verdict, for packets and for the seed.
    for _ in 0..8 {
        s.server.fake.fault(503, "ServiceUnavailable");
    }
    assert!(matches!(
        (rows.fetch)(first, PACKET).await,
        Fetched::Unavailable
    ));
    lock(&s.server.fake.faults).clear();
    for _ in 0..8 {
        s.server.fake.fault(503, "ServiceUnavailable");
    }
    let unreachable = s
        .archive
        .seed(&s.f.db, &s.f.source, usize::MAX)
        .await
        .unwrap();
    assert!(unreachable.unavailable && unreachable.seed.indexes.is_empty());
    lock(&s.server.fake.faults).clear();

    // A damaged index is rejected, and the recorded inventory still asks for discovery.
    let key = s.key("index", None);
    {
        let mut objects = lock(&s.server.fake.objects);
        let mut corrupt = objects[&key].to_vec();
        corrupt[100] ^= 1;
        objects.insert(key, corrupt.into());
    }
    let damaged = s
        .archive
        .seed(&s.f.db, &s.f.source, usize::MAX)
        .await
        .unwrap();
    assert_eq!(damaged.rejected, [set()]);
    assert_eq!(damaged.seed.inventory, [set()]);
    assert_eq!(damaged.seed.indexes, []);

    // After the revision ends nothing is read.
    s.archive.cancel.cancel();
    let before = s.requests();
    assert!(matches!(
        (rows.fetch)(first, PACKET).await,
        Fetched::Unavailable
    ));
    assert_eq!(s.requests(), before);
    s.close().await;
}

#[tokio::test]
async fn stale_or_unfit_offers_record_nothing() {
    let s = setup().await;
    s.record_inventory(&[set()]).await;
    let packets = packets();
    // Packets need a saved index or the critical set.
    assert_eq!(
        s.offer(None, packets.clone()).await.stopped,
        Some(Stop::NoIndex)
    );
    assert_eq!(s.requests(), 0);

    // A damaged packet is skipped, and another object at a packet's key stays as it is.
    let mut damaged = packets[0].clone();
    damaged[40] ^= 1;
    let envelope =
        Envelope::recovery(set(), SLICE as u64, exponent(&packets[1]), &packets[1]).unwrap();
    let planted = format!("infinidysk/{}", envelope.key());
    lock(&s.server.fake.objects).insert(planted.clone(), b"another object".to_vec().into());
    let kept = s
        .offer(Some(critical()), vec![damaged, packets[1].clone()])
        .await;
    assert_eq!(
        kept,
        Kept {
            index: true,
            packets: 0,
            stopped: None
        }
    );
    assert_eq!(
        lock(&s.server.fake.objects)[&planted].as_ref(),
        b"another object"
    );

    // A changed revision records nothing; a paused binding or an ended one sends nothing.
    let paused =
        s.f.db
            .revise_repair_bucket(&s.binding, Mode::Paused)
            .await
            .unwrap()
            .unwrap();
    assert_eq!(
        s.offer(None, vec![packets[2].clone()]).await.stopped,
        Some(Stop::Stale)
    );
    let saved =
        s.f.db
            .bucket_sets(s.f.source.nzb(), s.f.source.generation())
            .await
            .unwrap();
    assert_eq!(saved[0].recovery, []);
    let before = s.requests();
    let read_only = Archive {
        binding: paused,
        ..s.archive.clone()
    };
    let captured = || Captured {
        critical: None,
        recovery: vec![packets[2].clone()],
    };
    let kept = read_only
        .offer(&s.f.db, &s.f.source, set(), SLICE, captured())
        .await;
    assert_eq!(kept.stopped, Some(Stop::ReadOnly));
    let ended = Archive {
        cancel: CancellationToken::new(),
        ..s.archive.clone()
    };
    ended.cancel.cancel();
    let kept = ended
        .offer(&s.f.db, &s.f.source, set(), SLICE, captured())
        .await;
    assert_eq!(kept.stopped, Some(Stop::Cancelled));

    // A new source generation has no recorded inventory.
    s.f.db
        .update_blob(s.f.source.nzb(), b"changed source")
        .await
        .unwrap();
    assert_eq!(
        s.offer(Some(critical()), vec![]).await.stopped,
        Some(Stop::NoInventory)
    );
    assert_eq!(s.requests(), before);
    s.close().await;
}
