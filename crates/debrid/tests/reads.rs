//! Reading hosted files from both simulated services, with every fault their file hosts
//! can have.
#![allow(clippy::unwrap_used)] // Test helpers outside `#[test]` fns; panics are the assertions.
#![allow(clippy::significant_drop_tightening)] // Readers stay open on purpose.
#![allow(clippy::single_range_in_vec_init)] // One range is what these lists should hold.

mod common;

use std::collections::HashSet;
use std::io::SeekFrom;
use std::ops::Range;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{Rig, skip};
use infinidysk_debrid::{
    Error, FileRef, Proof, RangeReader, ReadEvent, ReadEvents, ReadLimits, ReadMode, Suspension,
};
use infinidysk_testkit::debrid::{
    ApiFault, Call, ETag, HostFault, Options, Pack, Shape, Speed, Supply, Target, When,
};
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio::time::{Instant, sleep, timeout};

const MB: u64 = 1_000_000;

/// One video of `size` bytes, held by `rig`.
async fn video(rig: &Rig, size: u64) -> (Pack, FileRef) {
    let pack = Pack::builder("placeholder-pack")
        .file("a/video.mkv", size)
        .file("b/other.mkv", 3 * MB + 1)
        .build();
    rig.fake.hold(&pack, Supply::Cached);
    let file = rig.file(&pack, 0).await;
    (pack, file)
}

fn play(rig: &Rig, file: &FileRef) -> RangeReader {
    let mode = ReadMode::Playback;
    rig.account.open(file.clone(), mode, None).unwrap()
}

/// Reads `len` bytes at the position, checks them and returns the first failure.
async fn read(
    reader: &mut RangeReader,
    pack: &Pack,
    at: u64,
    len: u64,
) -> Result<u64, (u64, Error)> {
    let mut buf = vec![0; 128 * 1024];
    let mut done = 0;
    while done < len {
        let want = buf.len().min(usize::try_from(len - done).unwrap());
        match reader.read(&mut buf[..want]).await {
            Ok(0) => break,
            Ok(n) => {
                assert!(
                    pack.matches(0, at + done, &buf[..n]),
                    "wrong bytes at {}",
                    at + done
                );
                done += n as u64;
            }
            Err(e) => return Err((done, Error::of(&e).expect("a hosted error").clone())),
        }
    }
    Ok(done)
}

/// Waits until `check` holds.
async fn soon(what: &str, check: impl Fn() -> bool) {
    let begun = Instant::now();
    while !check() {
        assert!(
            begun.elapsed() < Duration::from_secs(5),
            "{what} takes too long"
        );
        sleep(Duration::from_millis(5)).await;
    }
}

/// Collects the events of a reader.
#[derive(Clone, Default)]
struct Events(Arc<Mutex<Vec<ReadEvent>>>);

impl Events {
    fn callback(&self) -> ReadEvents {
        let events = Arc::clone(&self.0);
        Arc::new(move |event| events.lock().unwrap().push(event))
    }

    fn take(&self) -> Vec<ReadEvent> {
        std::mem::take(&mut self.0.lock().unwrap())
    }

    /// The verified ranges with neighbors joined, and the proof they all have.
    fn verified(&self) -> (Vec<Range<u64>>, HashSet<Proof>) {
        let (mut ranges, mut proofs): (Vec<Range<u64>>, _) = (Vec::new(), HashSet::new());
        for event in self.take() {
            let ReadEvent::Verified { range, proof } = event else {
                panic!("{event:?}");
            };
            proofs.insert(proof);
            match ranges.last_mut() {
                Some(last) if last.end == range.start => last.end = range.end,
                _ => ranges.push(range),
            }
        }
        (ranges, proofs)
    }
}

#[tokio::test]
async fn a_file_plays_from_start_to_end_in_growing_ranges() {
    for rig in Rig::both().await {
        let size = 45 * MB + 12_345;
        let (pack, file) = video(&rig, size).await;
        let events = Events::default();
        let mut reader = rig
            .account
            .open(file, ReadMode::Playback, Some(events.callback()))
            .unwrap();
        assert_eq!(rig.fake.host().requests().len(), 0, "opening costs nothing");
        assert_eq!(read(&mut reader, &pack, 0, u64::MAX).await, Ok(size));
        assert_eq!(
            read(&mut reader, &pack, size, 1).await,
            Ok(0),
            "the end stays"
        );

        let ranges = rig.fake.host().ranges(&pack, 0);
        assert_eq!(ranges.first(), Some(&(0..MB)));
        assert_eq!(ranges.last().unwrap().end, size);
        assert!(
            ranges.windows(2).all(|w| w[0].end == w[1].start),
            "{ranges:?}"
        );
        let longest = ranges.iter().map(|r| r.end - r.start).max().unwrap();
        assert!(longest > 4 * MB && longest <= 8 * MB, "{longest}");
        assert_eq!(rig.fake.host().peak_transfers(), 1, "one request at a time");
        assert_eq!(rig.fake.host().links_made(), 1);
        assert_eq!(events.verified().0, [0..size]);

        let usage = rig.account.usage();
        assert_eq!((usage.fetched_bytes, usage.served_bytes), (size, size));
        assert_eq!((usage.abandoned_bytes, usage.open_reads), (0, 1));
        assert_eq!(usage.file_requests, ranges.len() as u64);
        drop(reader);
        assert_eq!(rig.account.usage().open_reads, 0);
        assert!(rig.fake.host().requests().iter().all(|r| !r.credentials));
    }
}

#[tokio::test]
async fn any_mix_of_seeks_and_reads_gives_the_right_bytes() {
    for (rig, mode) in Rig::both()
        .await
        .into_iter()
        .zip([ReadMode::Playback, ReadMode::Probe])
    {
        let size = 12 * MB + 7;
        let (pack, file) = video(&rig, size).await;
        let mut reader = rig.account.open(file, mode, None).unwrap();
        let mut random = 1025_u64;
        let mut next = |most: u64| {
            random = random
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040);
            (random >> 33) % most
        };
        let mut at = 0;
        for _ in 0..150 {
            at = match next(6) {
                0 => next(size + 10),
                1 => at + next(900_000),
                2 => at.saturating_sub(next(900_000)),
                3 => size - next(100),
                _ => at,
            };
            assert_eq!(reader.seek(SeekFrom::Start(at)).await.unwrap(), at);
            let len = 1 + next(700_000);
            let got = read(&mut reader, &pack, at, len).await.unwrap();
            assert_eq!(got, len.min(size.saturating_sub(at)), "at {at}");
            at += got;
        }
        assert!(reader.seek(SeekFrom::End(-i64::MAX)).await.is_err());
    }
}

#[tokio::test]
async fn an_empty_file_and_the_last_byte_need_no_guess() {
    for rig in Rig::both().await {
        let (pack, mut file) = video(&rig, 5 * MB).await;
        let mut reader = rig
            .account
            .open(file.clone(), ReadMode::Probe, None)
            .unwrap();
        reader.seek(SeekFrom::End(-1)).await.unwrap();
        assert_eq!(read(&mut reader, &pack, 5 * MB - 1, 10).await, Ok(1));
        assert_eq!(rig.fake.host().ranges(&pack, 0), [5 * MB - 1..5 * MB]);

        file.size = 0;
        let before = rig.fake.log().len();
        let mut empty = rig.account.open(file, ReadMode::Playback, None).unwrap();
        assert_eq!(empty.read(&mut [0; 9]).await.unwrap(), 0);
        assert_eq!(rig.fake.log().len(), before);
    }
}

#[tokio::test]
async fn a_probe_requests_only_what_is_read() {
    let rig = Rig::torbox().await;
    let (pack, file) = video(&rig, 9 * MB).await;
    let events = Events::default();
    let mut reader = rig
        .account
        .open(file, ReadMode::Probe, Some(events.callback()))
        .unwrap();
    let mut buf = [0; 1000];
    reader.read_exact(&mut buf).await.unwrap();
    reader.seek(SeekFrom::Start(4 * MB)).await.unwrap();
    // A known end replaces the size of each read.
    reader.set_end(4 * MB + 64_000);
    while reader.stream_position().await.unwrap() < 4 * MB + 64_000 {
        reader.read_exact(&mut buf).await.unwrap();
    }
    sleep(Duration::from_millis(50)).await;
    let wanted = [0..1000, 4 * MB..4 * MB + 64_000];
    assert_eq!(rig.fake.host().ranges(&pack, 0), wanted);
    assert_eq!(events.verified().0, wanted, "told before the reader closes");
}

#[tokio::test]
async fn read_ahead_stays_in_its_window_and_before_the_end() {
    let rig = Rig::torbox().await;
    let (pack, file) = video(&rig, 200 * MB).await;
    let host = rig.fake.host();
    let last = || {
        host.ranges(&pack, 0)
            .iter()
            .map(|r| r.end)
            .max()
            .unwrap_or(0)
    };

    let mut reader = play(&rig, &file);
    read(&mut reader, &pack, 0, 1000).await.unwrap();
    sleep(Duration::from_millis(200)).await;
    assert_eq!(last(), 2 * MB, "a scan of the head costs two ranges");
    read(&mut reader, &pack, 1000, 30 * MB).await.unwrap();
    sleep(Duration::from_millis(500)).await;
    let ahead = last() - 30 * MB;
    assert!((24 * MB..=32 * MB + 1000).contains(&ahead), "{ahead}");

    let mut bounded = play(&rig, &file);
    bounded.seek(SeekFrom::Start(100 * MB)).await.unwrap();
    bounded.set_end(105 * MB + 5);
    read(&mut bounded, &pack, 100 * MB, 5 * MB).await.unwrap();
    sleep(Duration::from_millis(100)).await;
    assert_eq!(last(), 105 * MB + 5);
    // A read past the hint still works.
    read(&mut bounded, &pack, 105 * MB, 1000).await.unwrap();

    rig.accounts.set_limits(ReadLimits::NO_READ_AHEAD);
    let mut plain = play(&rig, &file);
    plain.seek(SeekFrom::Start(150 * MB)).await.unwrap();
    read(&mut plain, &pack, 150 * MB, MB).await.unwrap();
    sleep(Duration::from_millis(100)).await;
    assert_eq!(last(), 151 * MB);
    read(&mut plain, &pack, 151 * MB, 5 * MB).await.unwrap();
}

#[tokio::test]
async fn read_ahead_hides_the_gaps_between_ranges() {
    /// Plays at 10 MB/s from a host with a slow first byte. Returns how often the player
    /// waited after the first 8 MB, when the ranges have their full length.
    async fn waits(limits: ReadLimits) -> u64 {
        let rig = Rig::new(Options::torbox(), limits).await;
        let (pack, file) = video(&rig, 60 * MB).await;
        rig.fake.host().set_speed(Speed {
            first_byte_ms: 150,
            per_connection: Some(60 * MB),
            ..Speed::default()
        });
        let mut reader = play(&rig, &file);
        read(&mut reader, &pack, 0, 8 * MB).await.unwrap();
        let opening = rig.account.usage().waits;
        let begun = Instant::now();
        for n in 0..240 {
            tokio::time::sleep_until(begun + Duration::from_millis(10) * n).await;
            let at = 8 * MB + u64::from(n) * 100_000;
            read(&mut reader, &pack, at, 100_000).await.unwrap();
        }
        rig.account.usage().waits - opening
    }
    let (with, without) = tokio::join!(
        waits(ReadLimits::BALANCED),
        waits(ReadLimits::NO_READ_AHEAD)
    );
    println!("{with} waits with read-ahead, {without} without");
    assert!(with * 3 < without, "{with} waits against {without}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_fault_of_a_file_host_costs_no_byte() {
    let faults = [
        HostFault::Status {
            code: 403,
            retry_after: None,
        },
        HostFault::Status {
            code: 429,
            retry_after: Some(1),
        },
        HostFault::Status {
            code: 503,
            retry_after: None,
        },
        HostFault::Expired,
        HostFault::ExpireAfter(300_000),
        HostFault::IgnoreRange,
        HostFault::ShiftedRange(5),
        HostFault::ShortBody(5),
        HostFault::Truncate(0),
        HostFault::Truncate(300_000),
        HostFault::Encoded,
        HostFault::Page,
        HostFault::Redirect("nowhere".into()),
        HostFault::Drop,
    ];
    let tasks = Rig::both().await.map(|rig| {
        let faults = faults.clone();
        tokio::spawn(async move {
            let (pack, file) = video(&rig, 5 * MB).await;
            for fault in &faults {
                // On a range the player waits for, and on one that is read ahead.
                for starts in [0..1, MB..5 * MB] {
                    rig.fake.advance(Duration::from_mins(5));
                    let target = Target::file(&pack, 0).starting(starts.clone());
                    rig.fake.host().fault(target, When::Once, fault.clone());
                    let mut reader = play(&rig, &file);
                    let result = read(&mut reader, &pack, 0, u64::MAX).await;
                    assert_eq!(result, Ok(5 * MB), "{fault:?} in {starts:?}");
                }
            }
        })
    });
    for task in tasks {
        task.await.unwrap();
    }
}

#[tokio::test]
async fn a_lasting_fault_ends_in_an_error_after_the_good_bytes() {
    type Check = fn(&Error) -> bool;
    let odd: Check = |e| matches!(e, Error::Malformed(_));
    let faults: [(HostFault, Check); 9] = [
        (HostFault::IgnoreRange, odd),
        (HostFault::ShiftedRange(5), odd),
        (HostFault::ShortBody(5), odd),
        (HostFault::Encoded, odd),
        (HostFault::Page, odd),
        (HostFault::WrongTotal(9), |e| *e == Error::Changed),
        (HostFault::Redirect("https://192.168.1.1/a".into()), odd),
        (
            HostFault::Status {
                code: 404,
                retry_after: None,
            },
            |e| matches!(e, Error::Unavailable(_)),
        ),
        // Last, as it kills the link for good.
        (HostFault::Expired, |e| matches!(e, Error::Unavailable(_))),
    ];
    for rig in Rig::both().await {
        let (pack, file) = video(&rig, 12 * MB).await;
        for (fault, is_right) in faults.clone() {
            rig.fake.advance(Duration::from_mins(5));
            let target = Target::file(&pack, 0).starting(MB..12 * MB);
            rig.fake.host().fault(target, When::Always, fault.clone());
            let events = Events::default();
            let mode = ReadMode::Playback;
            let mut reader = rig
                .account
                .open(file.clone(), mode, Some(events.callback()))
                .unwrap();
            read(&mut reader, &pack, 0, 1).await.unwrap();
            // The next range fails while the player is far behind it. Nobody hears of it.
            sleep(Duration::from_millis(50)).await;
            assert!(
                events
                    .take()
                    .iter()
                    .all(|e| matches!(e, ReadEvent::Verified { .. }))
            );
            let (good, error) = read(&mut reader, &pack, 1, u64::MAX).await.unwrap_err();
            assert_eq!(good + 1, MB, "{fault:?}");
            assert!(is_right(&error), "{fault:?}: {error:?}");
            let Some(ReadEvent::Failed {
                range,
                proof,
                error: told,
            }) = events.take().pop()
            else {
                panic!("no event for {fault:?}");
            };
            assert_eq!((range, proof.is_some()), (MB..2 * MB, true));
            assert_eq!(*told, error);

            rig.fake.host().clear_faults();
            let again = read(&mut reader, &pack, MB, 1000).await;
            if error == Error::Changed {
                assert_eq!(again, Err((0, Error::Changed)), "the handle has ended");
            } else if !matches!(error, Error::Unavailable(_)) {
                assert_eq!(again, Ok(1000), "{fault:?}: a later read may work");
            }
        }
    }
}

#[tokio::test]
async fn an_expired_link_is_renewed_once_for_all_readers() {
    for rig in Rig::both().await {
        let (pack, file) = video(&rig, 40 * MB).await;
        let mut readers: Vec<_> = (0..6).map(|_| play(&rig, &file)).collect();
        for reader in &mut readers {
            read(reader, &pack, 0, 1000).await.unwrap();
        }
        assert_eq!(rig.fake.calls(Call::Link), 1);
        sleep(Duration::from_millis(100)).await;
        rig.fake.host().expire_links();
        let tasks: Vec<_> = readers
            .into_iter()
            .map(|mut reader| {
                let pack = pack.clone();
                tokio::spawn(async move { read(&mut reader, &pack, 1000, u64::MAX).await })
            })
            .collect();
        for task in tasks {
            assert_eq!(task.await.unwrap(), Ok(40 * MB - 1000));
        }
        assert_eq!(rig.fake.calls(Call::Link), 2, "one new link");
    }
}

#[tokio::test]
async fn a_new_link_that_is_refused_too_ends_the_read() {
    for rig in Rig::both().await {
        let (pack, file) = video(&rig, 12 * MB).await;
        rig.fake.host().refuse_new_links(100);
        let begun = Instant::now();
        for _ in 0..5 {
            let mut reader = play(&rig, &file);
            let failed = read(&mut reader, &pack, 0, 1).await;
            assert!(
                matches!(failed, Err((0, Error::Unavailable(_)))),
                "{failed:?}"
            );
        }
        assert!(begun.elapsed() < Duration::from_secs(5));
        assert_eq!(rig.fake.calls(Call::Link), 2, "more would not help");
        assert_eq!(rig.account.suspension(), None);
    }
}

#[tokio::test]
async fn a_failed_renewal_says_why() {
    for rig in Rig::both().await {
        let (pack, file) = video(&rig, 30 * MB).await;
        let quota = if rig.is_torbox() {
            "DAILY_BANDWIDTH_LIMIT_EXCEEDED"
        } else {
            "36"
        };
        let mut reader = play(&rig, &file);
        read(&mut reader, &pack, 0, 1000).await.unwrap();
        // A used up allowance stops new links and nothing else.
        rig.fake
            .fault(Call::Link, When::Always, ApiFault::error(quota));
        read(&mut reader, &pack, 1000, 10 * MB).await.unwrap();
        rig.fake.host().expire_links();
        let (_, error) = read(&mut reader, &pack, 10 * MB + 1000, u64::MAX)
            .await
            .unwrap_err();
        assert!(matches!(error, Error::Quota { .. }), "{error:?}");
        assert_eq!(rig.account.suspension(), None);
        let asked = rig.fake.calls(Call::Link);
        rig.fake.clear_faults();
        assert!(read(&mut play(&rig, &file), &pack, 0, 1).await.is_err());
        assert_eq!(
            rig.fake.calls(Call::Link),
            asked,
            "no new link until it ends"
        );
        rig.account.resume();
        read(&mut play(&rig, &file), &pack, 0, 1).await.unwrap();

        // The item is gone when the link has to be renewed.
        let mut reader = play(&rig, &file);
        read(&mut reader, &pack, 0, 1000).await.unwrap();
        rig.fake.remove_item(file.remote.as_str());
        read(&mut reader, &pack, 1000, 5 * MB).await.unwrap();
        rig.fake.host().expire_links();
        let (_, error) = read(&mut reader, &pack, 5 * MB + 1000, u64::MAX)
            .await
            .unwrap_err();
        assert_eq!(error, Error::Gone);
    }
}

#[tokio::test]
async fn a_short_api_outage_during_a_renewal_is_waited_out() {
    for rig in Rig::both().await {
        let (pack, file) = video(&rig, 12 * MB).await;
        rig.fake
            .fault(Call::Item, When::Times(2), ApiFault::Status(502));
        let mut reader = play(&rig, &file);
        assert_eq!(read(&mut reader, &pack, 0, u64::MAX).await, Ok(12 * MB));
    }
}

#[tokio::test]
async fn an_item_that_changed_is_never_read() {
    for rig in Rig::both().await {
        for (n, shape) in [Shape::Renamed, Shape::Resized, Shape::FileMissing]
            .into_iter()
            .enumerate()
        {
            let pack = Pack::single("placeholder-file.mkv", 12 * MB + n as u64);
            rig.fake.hold(&pack, Supply::Cached);
            let file = rig.file(&pack, 0).await;
            let mut reader = play(&rig, &file);
            read(&mut reader, &pack, 0, 1000).await.unwrap();
            sleep(Duration::from_millis(50)).await;
            rig.fake.shape(&pack, shape);
            rig.fake.host().expire_links();
            let (good, error) = read(&mut reader, &pack, 1000, u64::MAX).await.unwrap_err();
            assert_eq!((good + 1000, error), (2 * MB, Error::Changed), "{shape:?}");
        }
    }
}

#[tokio::test]
async fn other_bytes_end_the_handle_before_one_is_served() {
    for rig in Rig::both().await {
        let (pack, file) = video(&rig, 40 * MB).await;
        let events = Events::default();
        let mode = ReadMode::Playback;
        let mut reader = rig
            .account
            .open(file.clone(), mode, Some(events.callback()))
            .unwrap();
        read(&mut reader, &pack, 0, 1000).await.unwrap();
        sleep(Duration::from_millis(100)).await;
        rig.fake.host().change_bytes(&pack, 0, true);
        // What came before is still good. Nothing after it is.
        let (good, error) = read(&mut reader, &pack, 1000, u64::MAX).await.unwrap_err();
        assert_eq!((good + 1000, error), (2 * MB, Error::Changed));
        for at in [0, 30 * MB] {
            reader.seek(SeekFrom::Start(at)).await.unwrap();
            assert_eq!(
                read(&mut reader, &pack, at, 1).await,
                Err((0, Error::Changed))
            );
        }
        // A new handle takes the file as it is now.
        let mut fresh = play(&rig, &file);
        fresh.read_u8().await.unwrap();
    }
}

#[tokio::test]
async fn a_validator_must_be_strong_and_stay_the_same() {
    for rig in Rig::both().await {
        let (pack, file) = video(&rig, 40 * MB).await;
        for etag in [ETag::Missing, ETag::Weak] {
            rig.fake.host().configure(|o| o.etag = etag);
            let error = read(&mut play(&rig, &file), &pack, 0, 1).await;
            assert_eq!(error, Err((0, Error::Changed)), "{etag:?}");

            // Also when it goes missing later.
            rig.fake.host().configure(|o| o.etag = ETag::Strong);
            let mut reader = play(&rig, &file);
            read(&mut reader, &pack, 0, 1000).await.unwrap();
            sleep(Duration::from_millis(50)).await;
            rig.fake.host().configure(|o| o.etag = etag);
            let (good, error) = read(&mut reader, &pack, 1000, u64::MAX).await.unwrap_err();
            assert_eq!((good + 1000, error), (2 * MB, Error::Changed), "{etag:?}");
        }
        // A renewed link leads to another host with its own validators.
        rig.fake.host().configure(|o| {
            o.etag = ETag::PerHost;
            o.names = vec!["127.0.0.1".into(), "localhost".into()];
        });
        let mut reader = play(&rig, &file);
        read(&mut reader, &pack, 0, 1000).await.unwrap();
        sleep(Duration::from_millis(50)).await;
        rig.fake.host().expire_links();
        let (_, error) = read(&mut reader, &pack, 1000, u64::MAX).await.unwrap_err();
        assert_eq!(error, Error::Changed);
    }
}

#[tokio::test]
async fn links_in_another_order_still_lead_to_their_files() {
    let rig = Rig::real_debrid().await;
    let pack = Pack::season("placeholder-pack", 5, 2 * MB);
    rig.fake.hold(&pack, Supply::Cached);
    rig.fake.shape(&pack, Shape::LinksReversed);
    // The subtitles have equal names and sizes, so select the videos only.
    let videos: Vec<u32> = pack
        .visible()
        .filter(|f| f.size == 2 * MB)
        .map(|f| f.index)
        .collect();
    let stage = infinidysk_testkit::debrid::Stage::Ready;
    let item = rig
        .item(&rig.fake.users_item_with(&pack, stage, &videos))
        .await;
    let mut hashes = HashSet::new();
    for index in videos {
        let file = common::bind(&item, &pack, index).unwrap();
        let result = async {
            let mut reader = rig.account.open(file, ReadMode::Probe, None).unwrap();
            let mut head = vec![0; 1000];
            reader.read_exact(&mut head).await.map(|_| head)
        }
        .await;
        let head = result.unwrap();
        assert!(pack.matches(index, 0, &head));
        assert!(hashes.insert(head));
    }
}

#[tokio::test]
async fn a_link_shared_by_files_or_missing_is_refused() {
    for shape in [Shape::LinkShared, Shape::LinkMissing] {
        let rig = Rig::real_debrid().await;
        let (pack, _) = video(&rig, 9 * MB).await;
        rig.fake.shape(&pack, shape);
        let file = rig.file(&pack, 0).await;
        let refused = read(&mut play(&rig, &file), &pack, 0, 1).await;
        assert!(
            matches!(refused, Err((0, Error::Refused(_)))),
            "{refused:?}"
        );
        assert_eq!(rig.fake.host().links_made(), 0);
    }
}

#[tokio::test]
async fn a_suspension_ends_a_full_buffer_and_a_waiting_read_at_once() {
    for rig in Rig::both().await {
        let (pack, file) = video(&rig, 60 * MB).await;
        let mut full = play(&rig, &file);
        read(&mut full, &pack, 0, 5 * MB).await.unwrap();
        sleep(Duration::from_millis(200)).await;
        // This one waits for a host that never answers.
        let hang = Target::file(&pack, 0).starting(50 * MB..60 * MB);
        rig.fake.host().fault(hang, When::Always, HostFault::Hang);
        let mut waiting = play(&rig, &file);
        waiting.seek(SeekFrom::Start(50 * MB)).await.unwrap();
        let waiting = tokio::spawn(async move { waiting.read_u8().await });
        sleep(Duration::from_millis(100)).await;
        assert!(rig.fake.host().open_connections() > 0);

        rig.account.suspend(Suspension::Disabled);
        let ended = Error::Suspended(Suspension::Disabled);
        // The first poll after the call already gets nothing.
        let error = full.read(&mut [0; 1]).await.unwrap_err();
        assert_eq!(Error::of(&error), Some(&ended));
        let error = timeout(Duration::from_secs(1), waiting)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(Error::of(&error.unwrap_err()), Some(&ended));
        soon("closing", || rig.fake.host().open_connections() == 0).await;
        assert_eq!(rig.account.usage().open_reads, 0);

        rig.account.resume();
        let error = full.read(&mut [0; 1]).await.unwrap_err();
        assert_eq!(
            Error::of(&error),
            Some(&ended),
            "an ended reader stays ended"
        );
        rig.fake.host().clear_faults();
        read(&mut play(&rig, &file), &pack, 0, 1000).await.unwrap();
    }
}

#[tokio::test]
async fn a_token_revoked_during_playback_ends_every_reader() {
    for rig in Rig::both().await {
        let (pack, file) = video(&rig, 60 * MB).await;
        let mut readers = [play(&rig, &file), play(&rig, &file)];
        for reader in &mut readers {
            read(reader, &pack, 0, 1000).await.unwrap();
        }
        rig.fake.revoke_token();
        rig.fake.host().expire_links();
        let [first, second] = &mut readers;
        let (_, error) = read(first, &pack, 1000, u64::MAX).await.unwrap_err();
        let ended = Error::Suspended(Suspension::Unauthorized);
        assert_eq!(error, ended);
        assert_eq!(read(second, &pack, 1000, 1).await, Err((0, ended)));
    }
}

#[tokio::test]
async fn closing_or_seeking_away_stops_the_transfer() {
    let rig = Rig::torbox().await;
    let (pack, file) = video(&rig, 60 * MB).await;
    rig.fake.host().set_speed(Speed {
        per_connection: Some(2 * MB),
        ..Speed::default()
    });
    let mut reader = play(&rig, &file);
    read(&mut reader, &pack, 0, 1000).await.unwrap();
    let begun = Instant::now();
    reader.seek(SeekFrom::Start(40 * MB)).await.unwrap();
    read(&mut reader, &pack, 40 * MB, 1000).await.unwrap();
    assert!(
        begun.elapsed() < Duration::from_millis(400),
        "it waited for old bytes"
    );
    soon("the old transfer", || rig.fake.host().open_transfers() <= 1).await;
    drop(reader);
    soon("the last transfer", || {
        rig.fake.host().open_transfers() == 0
    })
    .await;
    soon("its connection", || rig.fake.host().open_connections() == 0).await;
    let usage = rig.account.usage();
    assert!(usage.abandoned_bytes > 0);
    assert_eq!(usage.fetched_bytes, usage.abandoned_bytes + 2000);
    assert!(rig.fake.host().bytes_sent(&pack, 0) < 4 * MB);
}

#[tokio::test]
async fn small_steps_need_no_new_request() {
    let rig = Rig::torbox().await;
    let (pack, file) = video(&rig, 60 * MB).await;
    let mut reader = play(&rig, &file);
    read(&mut reader, &pack, 0, 3 * MB).await.unwrap();
    // A mount can see the reads of one player out of order.
    for at in [3 * MB + 500_000, 3 * MB, 2 * MB + 700_000, 3 * MB + 100_000] {
        reader.seek(SeekFrom::Start(at)).await.unwrap();
        read(&mut reader, &pack, at, 100_000).await.unwrap();
    }
    let ranges = rig.fake.host().ranges(&pack, 0);
    assert!(
        ranges.windows(2).all(|w| w[0].end == w[1].start),
        "{ranges:?}"
    );
}

#[tokio::test]
async fn idle_opens_fill_the_memory_limit_and_block_nobody() {
    let options = Options::torbox();
    let limits = ReadLimits {
        window: 8 * MB,
        total: 5 * MB,
    };
    let rig = Rig::new(options, limits).await;
    let (pack, file) = video(&rig, 60 * MB).await;
    let mut idle = Vec::new();
    for _ in 0..12 {
        let mut reader = play(&rig, &file);
        read(&mut reader, &pack, 0, 1).await.unwrap();
        idle.push(reader);
    }
    sleep(Duration::from_millis(300)).await;
    // Each holds its own first piece, and 5 more pieces are read ahead for some of them.
    assert_eq!(rig.account.usage().fetched_bytes, 17 * MB);
    let mut player = play(&rig, &file);
    let whole = read(&mut player, &pack, 0, 30 * MB).await;
    assert_eq!(whole, Ok(30 * MB));
    let ranges = rig.fake.host().ranges(&pack, 0);
    assert!(
        ranges.iter().all(|r| r.end - r.start <= MB),
        "outside the limit: one piece"
    );
    // Closing them frees the memory for the one that plays.
    drop(idle);
    read(&mut player, &pack, 30 * MB, 20 * MB).await.unwrap();
    let longest = rig
        .fake
        .host()
        .ranges(&pack, 0)
        .iter()
        .map(|r| r.end - r.start)
        .max();
    assert!(longest > Some(MB), "{longest:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn many_opens_on_one_account_share_its_connections() {
    for rig in Rig::both().await {
        let (pack, file) = video(&rig, 9 * MB).await;
        rig.fake.host().set_speed(Speed {
            first_byte_ms: 5,
            ..Speed::default()
        });
        let readers: Vec<_> = (0..40)
            .map(|_| {
                let (mut reader, pack) = (play(&rig, &file), pack.clone());
                tokio::spawn(async move { read(&mut reader, &pack, 0, u64::MAX).await })
            })
            .collect();
        for reader in readers {
            assert_eq!(reader.await.unwrap(), Ok(9 * MB));
        }
        assert!(rig.fake.host().peak_transfers() <= 8);
        assert_eq!(rig.fake.calls(Call::Link), 1);
        assert_eq!(rig.account.usage().open_reads, 0);
    }
}

#[tokio::test]
async fn a_129th_open_file_is_refused_with_a_reason() {
    let rig = Rig::torbox().await;
    let (pack, file) = video(&rig, 9 * MB).await;
    let mut open: Vec<_> = (0..128).map(|_| play(&rig, &file)).collect();
    let refused = rig
        .account
        .open(file.clone(), ReadMode::Probe, None)
        .unwrap_err();
    assert!(refused.to_string().contains("128 files"), "{refused}");
    open.pop();
    read(&mut play(&rig, &file), &pack, 0, 1).await.unwrap();
}

/// Reads on in the background while time passes in small steps. Returns the result and how
/// many seconds went by on the client's clock.
async fn read_while_time_flies(
    mut reader: RangeReader,
    pack: &Pack,
    at: u64,
) -> (Result<u64, (u64, Error)>, u64) {
    let pack = pack.clone();
    let begun = Instant::now();
    let task = tokio::spawn(async move { read(&mut reader, &pack, at, u64::MAX).await });
    while !task.is_finished() {
        // Long enough for everything that needs no waiting.
        sleep(Duration::from_millis(20)).await;
        skip(Duration::from_secs(1)).await;
    }
    (task.await.unwrap(), begun.elapsed().as_secs())
}

/// A reader at 5 MB of a file whose link is known.
async fn reader_at_5_mb(rig: &Rig, fault: HostFault, when: When) -> (Pack, RangeReader) {
    let (pack, file) = video(rig, 12 * MB).await;
    read(&mut play(rig, &file), &pack, 0, 1).await.unwrap();
    let target = Target::file(&pack, 0).starting(5 * MB..12 * MB);
    rig.fake.host().fault(target, when, fault);
    let mut reader = play(rig, &file);
    reader.seek(SeekFrom::Start(5 * MB)).await.unwrap();
    (pack, reader)
}

#[tokio::test]
async fn a_host_that_stops_answering_costs_at_most_a_minute() {
    let status = |code, retry_after| HostFault::Status { code, retry_after };
    for (fault, seconds) in [
        (HostFault::Hang, 58..=63),
        (status(503, None), 58..=63),
        // No use to wait for longer than a read may take.
        (status(429, Some(3600)), 0..=3),
    ] {
        let rig = Rig::torbox().await;
        let (pack, reader) = reader_at_5_mb(&rig, fault.clone(), When::Always).await;
        let (result, took) = read_while_time_flies(reader, &pack, 5 * MB).await;
        let (good, error) = result.unwrap_err();
        assert!(good == 0 && error.is_transient(), "{fault:?}: {error:?}");
        assert!(seconds.contains(&took), "{fault:?}: {took} s");
    }
}

#[tokio::test]
async fn a_silent_connection_is_replaced_after_15_seconds() {
    let stall = |after| HostFault::Stall {
        after,
        millis: None,
    };
    let rig = Rig::torbox().await;
    let (pack, reader) = reader_at_5_mb(&rig, stall(500_000), When::Once).await;
    let (result, took) = read_while_time_flies(reader, &pack, 5 * MB).await;
    assert_eq!(result, Ok(7 * MB));
    assert!((14..=18).contains(&took), "{took} s");

    // Every try brings some bytes, so no single read waits for a minute.
    let rig = Rig::torbox().await;
    let (pack, reader) = reader_at_5_mb(&rig, stall(2 * MB - 1), When::Always).await;
    let (result, _) = read_while_time_flies(reader, &pack, 5 * MB).await;
    assert_eq!(result, Ok(7 * MB));
}
