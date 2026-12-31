//! Reading hosted files from both simulated services, with every fault their file hosts
//! can have.
#![allow(clippy::unwrap_used)] // Test helpers outside `#[test]` fns; panics are the assertions.
#![allow(clippy::significant_drop_tightening)] // Readers stay open on purpose.
#![allow(clippy::single_range_in_vec_init)] // One range is what these lists should hold.

mod common;

use std::collections::HashSet;
use std::io::SeekFrom;
use std::ops::Range;
use std::panic::{AssertUnwindSafe, catch_unwind};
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
/// The longest request, and the window of a fresh position.
const REQUEST: u64 = 64 * MB;
const FIRST_WINDOW: u64 = 4 * MB;
/// More than the client ever takes off a connection at once.
const CHUNK: u64 = MB / 2;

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

type Read = Result<u64, (u64, Error)>;

/// Reads `len` bytes at the position, checks them and returns the first failure.
async fn read(reader: &mut RangeReader, pack: &Pack, at: u64, len: u64) -> Read {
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

/// Moves to `at` and reads `len` bytes there.
async fn read_at(reader: &mut RangeReader, pack: &Pack, at: u64, len: u64) -> Read {
    reader.seek(SeekFrom::Start(at)).await.unwrap();
    read(reader, pack, at, len).await
}

/// Reads on to the end in the background while time passes in small steps. Returns the
/// result and how many seconds went by on the client's clock.
async fn read_while_time_flies(mut reader: RangeReader, pack: &Pack, at: u64) -> (Read, u64) {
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

/// Waits until `check` holds.
async fn soon(what: &str, check: impl Fn() -> bool) {
    let begun = std::time::Instant::now();
    while !check() {
        assert!(
            begun.elapsed() < Duration::from_secs(5),
            "{what} takes too long"
        );
        sleep(Duration::from_millis(5)).await;
    }
}

/// Time for everything that runs to finish what it can.
async fn settle() {
    sleep(Duration::from_millis(150)).await;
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

    /// The verified ranges with neighbors joined, and the proofs they came with.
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_file_plays_from_start_to_end_in_long_requests() {
    let tasks = Rig::both().await.map(|rig| {
        tokio::spawn(async move {
            let size = REQUEST + 12 * MB + 345;
            let (pack, file) = video(&rig, size).await;
            let events = Events::default();
            let mode = ReadMode::Playback;
            let mut reader = rig
                .account
                .open(file.clone(), mode, Some(events.callback()))
                .unwrap();
            assert_eq!(rig.fake.host().requests(), [], "opening costs nothing");
            assert_eq!(read(&mut reader, &pack, 0, u64::MAX).await, Ok(size));
            assert_eq!(
                read(&mut reader, &pack, size, 1).await,
                Ok(0),
                "the end stays"
            );

            let ranges = rig.fake.host().ranges(&pack, 0);
            assert_eq!(ranges, [0..REQUEST, REQUEST..size]);
            assert_eq!(rig.fake.host().peak_transfers(), 1, "one request at a time");
            assert_eq!(rig.fake.host().links_made(), 1);
            let (verified, proofs) = events.verified();
            assert_eq!(verified, [0..size]);
            let proof = format!("{}/{}", file.remote, file.file);
            assert!(proofs.iter().map(Proof::as_str).eq([proof.as_str()]));

            let usage = rig.account.usage();
            assert_eq!((usage.fetched_bytes, usage.served_bytes), (size, size));
            assert_eq!((usage.abandoned_bytes, usage.open_reads), (0, 1));
            assert_eq!(usage.file_requests, 2);
            drop(reader);
            assert_eq!(rig.account.usage().open_reads, 0);
            assert!(rig.fake.host().requests().iter().all(|r| !r.credentials));
        })
    });
    for task in tasks {
        task.await.unwrap();
    }
}

#[tokio::test]
async fn any_mix_of_seeks_and_reads_gives_the_right_bytes() {
    // The other service would lock us out for this many requests.
    let rig = Rig::real_debrid().await;
    let size = 12 * MB + 7;
    let (pack, file) = video(&rig, size).await;
    for mode in [ReadMode::Playback, ReadMode::Probe] {
        let mut reader = rig.account.open(file.clone(), mode, None).unwrap();
        let mut random = 1025_u64;
        let mut next = |most: u64| {
            random = random
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040);
            (random >> 33) % most
        };
        let mut at = 0;
        for _ in 0..120 {
            at = match next(6) {
                0 => next(size + 10),
                1 => at + next(900_000),
                2 => at.saturating_sub(next(900_000)),
                3 => size - next(100),
                _ => at,
            };
            let len = 1 + next(700_000);
            let got = read_at(&mut reader, &pack, at, len).await.unwrap();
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
    settle().await;
    let wanted = [0..1000, 4 * MB..4 * MB + 64_000];
    assert_eq!(rig.fake.host().ranges(&pack, 0), wanted);
    assert_eq!(events.verified().0, wanted, "told before the reader closes");
}

#[tokio::test]
async fn bytes_are_taken_only_as_far_as_the_window_goes() {
    let rig = Rig::torbox().await;
    let (pack, file) = video(&rig, 100 * MB).await;
    let fetched = || rig.account.usage().fetched_bytes;

    let mut reader = play(&rig, &file);
    read(&mut reader, &pack, 0, 1000).await.unwrap();
    settle().await;
    let first = fetched();
    assert!(
        (FIRST_WINDOW..=FIRST_WINDOW + CHUNK).contains(&first),
        "{first}"
    );
    read(&mut reader, &pack, 1000, 20 * MB).await.unwrap();
    settle().await;
    let ahead = fetched() - 20 * MB;
    assert!((32 * MB..=32 * MB + CHUNK).contains(&ahead), "{ahead}");
    assert_eq!(rig.fake.host().ranges(&pack, 0), [0..REQUEST]);

    // Nothing is requested past the end a caller names, unless it goes there itself.
    let mut bounded = play(&rig, &file);
    bounded.seek(SeekFrom::Start(60 * MB)).await.unwrap();
    bounded.set_end(62 * MB + 5);
    read(&mut bounded, &pack, 60 * MB, 2 * MB).await.unwrap();
    settle().await;
    let ranges = rig.fake.host().ranges(&pack, 0);
    assert_eq!(ranges.last(), Some(&(60 * MB..62 * MB + 5)));
    read(&mut bounded, &pack, 62 * MB, 1000).await.unwrap();

    // Without read-ahead the request is the same. Its bytes wait at the host.
    rig.accounts.set_limits(ReadLimits::NO_READ_AHEAD);
    let before = fetched();
    let mut plain = play(&rig, &file);
    read_at(&mut plain, &pack, 80 * MB, 1000).await.unwrap();
    settle().await;
    let taken = fetched() - before;
    assert!(taken <= CHUNK, "{taken}");
    read(&mut plain, &pack, 80 * MB + 1000, 5 * MB)
        .await
        .unwrap();
    let ranges = rig.fake.host().ranges(&pack, 0);
    assert_eq!(ranges.last(), Some(&(80 * MB..100 * MB)));
}

#[tokio::test]
async fn a_request_without_room_ends_and_the_next_waits_for_half_the_window() {
    let rig = Rig::torbox().await;
    let (pack, file) = video(&rig, 60 * MB).await;
    let mut reader = play(&rig, &file);
    read(&mut reader, &pack, 0, 10_000).await.unwrap();
    settle().await;
    assert_eq!(rig.fake.host().open_transfers(), 1);
    skip(Duration::from_secs(21)).await;
    soon("the parked request", || {
        rig.fake.host().open_transfers() == 0
    })
    .await;
    read(&mut reader, &pack, 10_000, MB).await.unwrap();
    settle().await;
    assert_eq!(
        rig.fake.host().requests().len(),
        1,
        "the buffer is still long"
    );
    read(&mut reader, &pack, MB + 10_000, 2 * MB).await.unwrap();
    settle().await;
    let ranges = rig.fake.host().ranges(&pack, 0);
    assert_eq!(ranges.len(), 2);
    assert!(ranges[1].start >= FIRST_WINDOW, "{ranges:?}");
    // It was no failure, and the link is still the first one.
    read(&mut reader, &pack, 3 * MB + 10_000, 20 * MB)
        .await
        .unwrap();
    assert_eq!(rig.fake.calls(Call::Link), 1);
}

#[tokio::test]
async fn paused_players_make_room_for_one_that_reads() {
    let rig = Rig::real_debrid().await;
    let (pack, file) = video(&rig, 60 * MB).await;
    let mut paused = Vec::new();
    for _ in 0..16 {
        let mut reader = play(&rig, &file);
        read(&mut reader, &pack, 0, 1000).await.unwrap();
        paused.push(reader);
    }
    settle().await;
    assert_eq!(rig.fake.host().open_transfers(), 16);
    let begun = std::time::Instant::now();
    let mut player = play(&rig, &file);
    read_at(&mut player, &pack, 30 * MB, MB).await.unwrap();
    assert!(
        begun.elapsed() < Duration::from_secs(2),
        "it waited for a pause to end"
    );
    assert_eq!(rig.fake.host().open_transfers(), 16, "one left for it");
    // The one that left goes on when it is read.
    for reader in &mut paused {
        read(reader, &pack, 1000, 100_000).await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_fault_of_a_file_host_costs_no_byte() {
    let status = |code| HostFault::Status {
        code,
        retry_after: None,
    };
    let faults = [
        status(400),
        status(403),
        status(503),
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
            let (pack, file) = video(&rig, 6 * MB).await;
            for fault in &faults {
                // At a request that a player waits for, and at one for the second part.
                for at in [0, 5 * MB] {
                    // The same dead link again for a while is another matter.
                    rig.fake.advance(Duration::from_mins(2));
                    let target = Target::file(&pack, 0).starting(at..at + 1);
                    rig.fake.host().fault(target, When::Once, fault.clone());
                    let mut reader = play(&rig, &file);
                    let result = read_at(&mut reader, &pack, at, u64::MAX).await;
                    assert_eq!(result, Ok(6 * MB - at), "{fault:?} at {at}");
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
    let failing: Check = |e| matches!(e, Error::Unavailable(_));
    let faults: [(HostFault, Check); 8] = [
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
            failing,
        ),
    ];
    for rig in Rig::both().await {
        let (pack, file) = video(&rig, 12 * MB).await;
        for (fault, is_right) in faults.clone() {
            let later = Target::file(&pack, 0).starting(1..12 * MB);
            let events = Events::default();
            let mode = ReadMode::Playback;
            let mut reader = rig
                .account
                .open(file.clone(), mode, Some(events.callback()))
                .unwrap();
            // The first connection ends after 3 MB, and nothing works after that.
            let first = Target::file(&pack, 0).starting(0..1);
            rig.fake
                .host()
                .fault(first, When::Once, HostFault::Truncate(3 * MB));
            rig.fake.host().fault(later, When::Always, fault.clone());
            read(&mut reader, &pack, 0, 1).await.unwrap();
            // It fails while the player is far behind. Nobody hears of it.
            settle().await;
            let quiet = |e: &ReadEvent| matches!(e, ReadEvent::Verified { .. });
            assert!(events.take().iter().all(quiet), "{fault:?}");
            let (good, error) = read(&mut reader, &pack, 1, u64::MAX).await.unwrap_err();
            assert_eq!(good + 1, 3 * MB, "{fault:?}");
            assert!(is_right(&error), "{fault:?}: {error:?}");
            let Some(ReadEvent::Failed {
                range,
                proof,
                error: told,
            }) = events.take().pop()
            else {
                panic!("no event for {fault:?}");
            };
            assert_eq!((range, proof.is_some()), (3 * MB..4 * MB, true));
            assert_eq!(*told, error);

            rig.fake.host().clear_faults();
            // Time enough for the account to ask for links again.
            skip(Duration::from_secs(31)).await;
            let again = read(&mut reader, &pack, 3 * MB, 1000).await;
            if error == Error::Changed {
                assert_eq!(again, Err((0, Error::Changed)), "the handle has ended");
            } else {
                assert_eq!(again, Ok(1000), "{fault:?}: a later read may work");
            }
        }
    }
}

#[tokio::test]
async fn an_expired_link_is_renewed_once_for_all_readers() {
    for rig in Rig::both().await {
        let (pack, file) = video(&rig, 9 * MB).await;
        let mut readers: Vec<_> = (0..6).map(|_| play(&rig, &file)).collect();
        for reader in &mut readers {
            reader.set_end(MB);
            read(reader, &pack, 0, 1000).await.unwrap();
        }
        assert_eq!(rig.fake.calls(Call::Link), 1);
        settle().await;
        rig.fake.host().expire_links();
        // Real-Debrid hands out the same dead link for a while.
        rig.fake.advance(Duration::from_mins(2));
        let tasks: Vec<_> = readers
            .into_iter()
            .map(|mut reader| {
                let pack = pack.clone();
                reader.set_end(u64::MAX);
                tokio::spawn(async move { read(&mut reader, &pack, 1000, u64::MAX).await })
            })
            .collect();
        for task in tasks {
            assert_eq!(task.await.unwrap(), Ok(9 * MB - 1000));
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
        for _ in 0..3 {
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
async fn a_link_that_is_only_suspected_stays_in_use() {
    for rig in Rig::both().await {
        let (pack, file) = video(&rig, 6 * MB).await;
        read(&mut play(&rig, &file), &pack, 0, 1).await.unwrap();
        // The connection breaks twice, and no new link is to be had.
        let refusal = if rig.is_torbox() {
            "DAILY_BANDWIDTH_LIMIT_EXCEEDED"
        } else {
            "19"
        };
        rig.fake
            .fault(Call::Link, When::Always, ApiFault::error(refusal));
        let target = Target::file(&pack, 0);
        rig.fake
            .host()
            .fault(target, When::Times(2), HostFault::Drop);
        let mut reader = play(&rig, &file);
        assert_eq!(read(&mut reader, &pack, 0, u64::MAX).await, Ok(6 * MB));
        let asked = rig.fake.calls(Call::Link);
        assert!(asked > 1, "another link was wanted");
        // Others use it too.
        read(&mut play(&rig, &file), &pack, 0, 1).await.unwrap();
        assert_eq!(rig.fake.calls(Call::Link), asked);
    }
}

#[tokio::test]
async fn a_link_that_is_a_moment_old_gets_a_second_try() {
    let rig = Rig::torbox().await;
    let (pack, file) = video(&rig, 6 * MB).await;
    let early = HostFault::Status {
        code: 400,
        retry_after: None,
    };
    rig.fake.host().fault(Target::default(), When::Once, early);
    let mut reader = play(&rig, &file);
    assert_eq!(read(&mut reader, &pack, 0, u64::MAX).await, Ok(6 * MB));
    assert_eq!(rig.fake.calls(Call::Link), 1);
}

#[tokio::test]
async fn a_failed_renewal_says_why() {
    for rig in Rig::both().await {
        let (pack, file) = video(&rig, 9 * MB).await;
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
        read(&mut reader, &pack, 1000, 8 * MB).await.unwrap();
        rig.fake.host().expire_links();
        let error = read(&mut play(&rig, &file), &pack, 0, 1)
            .await
            .unwrap_err()
            .1;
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
        rig.fake.advance(Duration::from_mins(2));
        read(&mut play(&rig, &file), &pack, 0, 1).await.unwrap();

        // The item is gone when the link has to be renewed.
        rig.fake.remove_item(file.remote.as_str());
        read(&mut play(&rig, &file), &pack, 0, 1).await.unwrap();
        rig.fake.host().expire_links();
        let error = read(&mut play(&rig, &file), &pack, 0, 1)
            .await
            .unwrap_err()
            .1;
        assert_eq!(error, Error::Gone);
    }
}

#[tokio::test]
async fn spent_traffic_is_a_quota_whoever_says_so() {
    for rig in Rig::both().await {
        let (pack, file) = video(&rig, 9 * MB).await;
        rig.fake.set_quota_spent(true);
        let begun = Instant::now();
        let error = read(&mut play(&rig, &file), &pack, 0, 1)
            .await
            .unwrap_err()
            .1;
        assert!(matches!(error, Error::Quota { .. }), "{error:?}");
        assert!(begun.elapsed() < Duration::from_secs(5));
        assert_eq!(rig.account.suspension(), None);
    }
}

#[tokio::test]
async fn a_short_api_outage_during_a_renewal_is_waited_out() {
    for rig in Rig::both().await {
        let (pack, file) = video(&rig, 6 * MB).await;
        rig.fake
            .fault(Call::Item, When::Times(2), ApiFault::Status(502));
        let mut reader = play(&rig, &file);
        assert_eq!(read(&mut reader, &pack, 0, u64::MAX).await, Ok(6 * MB));
    }
}

#[tokio::test]
async fn an_item_that_changed_is_never_read() {
    for rig in Rig::both().await {
        for (n, shape) in [Shape::Renamed, Shape::Resized, Shape::FileMissing]
            .into_iter()
            .enumerate()
        {
            let (pack, file) = video(&rig, 12 * MB + n as u64).await;
            rig.fake.shape(&pack, shape);
            let mut reader = play(&rig, &file);
            let failed = read(&mut reader, &pack, 0, 1).await;
            assert_eq!(failed, Err((0, Error::Changed)), "{shape:?}");
        }
        assert_eq!(rig.fake.host().requests(), []);
    }
}

/// Without any validator only the bytes themselves can tell.
#[tokio::test]
async fn a_new_link_has_to_serve_the_same_bytes() {
    for rig in Rig::both().await {
        for changed in [false, true] {
            let (pack, file) = video(&rig, 30 * MB).await;
            let events = Events::default();
            let mode = ReadMode::Playback;
            let mut reader = rig
                .account
                .open(file.clone(), mode, Some(events.callback()))
                .unwrap();
            read_at(&mut reader, &pack, 5 * MB, 1000).await.unwrap();
            if changed {
                rig.fake.host().change_bytes(&pack, 0, false);
            }
            rig.fake.host().expire_links();
            rig.fake.advance(Duration::from_mins(2));
            let after = read_at(&mut reader, &pack, 20 * MB, 1000).await;
            if !changed {
                assert_eq!(after, Ok(1000));
                let ranges = rig.fake.host().ranges(&pack, 0);
                let sample = 5 * MB..5 * MB + 64 * 1024;
                assert_eq!(ranges[ranges.len() - 2..], [sample, 20 * MB..30 * MB]);
                continue;
            }
            assert_eq!(after, Err((0, Error::Changed)));
            // The handle is over, also for the bytes that were good.
            for at in [5 * MB, 20 * MB, 30 * MB] {
                let again = read_at(&mut reader, &pack, at, 1).await;
                assert_eq!(again, Err((0, Error::Changed)), "at {at}");
            }
            assert!(matches!(
                events.take().last(),
                Some(ReadEvent::Failed { error, .. }) if **error == Error::Changed
            ));
            // A new handle takes the file as it is now.
            play(&rig, &file).read_u8().await.unwrap();
        }
    }
}

#[tokio::test]
async fn a_validator_that_changes_makes_the_bytes_decide() {
    for changed in [false, true] {
        let mut options = Options::torbox();
        options.host.etag = ETag::Strong;
        let rig = Rig::new(options, ReadLimits::BALANCED).await;
        let (pack, file) = video(&rig, 30 * MB).await;
        let mut reader = play(&rig, &file);
        read(&mut reader, &pack, 0, 1000).await.unwrap();
        if changed {
            rig.fake.host().change_bytes(&pack, 0, true);
        } else {
            rig.fake.host().change_etag(&pack, 0);
        }
        let after = read_at(&mut reader, &pack, 20 * MB, 1000).await;
        let wanted = if changed {
            Err((0, Error::Changed))
        } else {
            Ok(1000)
        };
        assert_eq!(after, wanted);
        assert_eq!(rig.fake.calls(Call::Link), 1, "the link was never in doubt");
        // The new validator counts from then on.
        if !changed {
            let before = rig.fake.host().requests().len();
            read_at(&mut reader, &pack, 10 * MB, 1000).await.unwrap();
            assert_eq!(rig.fake.host().requests().len(), before + 1);
        }
    }
}

#[tokio::test]
async fn links_in_another_order_still_lead_to_their_files() {
    let rig = Rig::real_debrid().await;
    let pack = Pack::season("placeholder-pack", 5, 2 * MB);
    rig.fake.hold(&pack, Supply::Cached);
    rig.fake.shape(&pack, Shape::LinksReversed);
    let item = rig.item(&rig.ready(&pack)).await;
    let mut heads = HashSet::new();
    for video in pack.visible().filter(|f| f.size == 2 * MB) {
        let file = common::bind(&item, &pack, video.index).unwrap();
        let mut reader = rig.account.open(file, ReadMode::Probe, None).unwrap();
        let mut head = vec![0; 1000];
        reader.read_exact(&mut head).await.unwrap();
        assert!(pack.matches(video.index, 0, &head));
        assert!(heads.insert(head));
    }
}

#[tokio::test]
async fn links_that_are_shared_or_not_there_yet_end_a_read_at_once() {
    for (shape, refused) in [(Shape::LinkShared, true), (Shape::LinkMissing, false)] {
        let rig = Rig::real_debrid().await;
        let pack = Pack::season("placeholder-pack", 5, 2 * MB);
        rig.fake.hold(&pack, Supply::Cached);
        rig.fake.shape(&pack, shape);
        let file = rig.file(&pack, 0).await;
        let begun = Instant::now();
        let (_, error) = read(&mut play(&rig, &file), &pack, 0, 1).await.unwrap_err();
        // The list of links fills up while the service finishes, so that is no refusal.
        assert_eq!(matches!(error, Error::Refused(_)), refused, "{error:?}");
        assert_eq!(
            matches!(error, Error::Unavailable(_)),
            !refused,
            "{error:?}"
        );
        assert!(begun.elapsed() < Duration::from_secs(5));
        assert_eq!(rig.fake.host().links_made(), 0);
    }
}

#[tokio::test]
async fn files_the_service_lost_fail_quickly() {
    for rig in Rig::both().await {
        let (pack, file) = video(&rig, 9 * MB).await;
        rig.fake.expire_item(file.remote.as_str());
        let begun = Instant::now();
        let (_, error) = read(&mut play(&rig, &file), &pack, 0, 1).await.unwrap_err();
        assert!(matches!(error, Error::Unavailable(_)), "{error:?}");
        assert!(
            begun.elapsed() < Duration::from_secs(5),
            "a scan would hang"
        );
    }
}

#[tokio::test]
async fn a_suspension_ends_a_full_buffer_and_a_waiting_read_at_once() {
    for rig in Rig::both().await {
        let (pack, file) = video(&rig, 60 * MB).await;
        let mut full = play(&rig, &file);
        read(&mut full, &pack, 0, 5 * MB).await.unwrap();
        settle().await;
        // This one waits for a host that never answers.
        let hang = Target::file(&pack, 0).starting(50 * MB..60 * MB);
        rig.fake.host().fault(hang, When::Always, HostFault::Hang);
        let mut waiting = play(&rig, &file);
        waiting.seek(SeekFrom::Start(50 * MB)).await.unwrap();
        let waiting = tokio::spawn(async move { waiting.read_u8().await });
        settle().await;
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
        let ended = Error::Suspended(Suspension::Unauthorized);
        let failed = read_at(first, &pack, 30 * MB, 1).await;
        assert_eq!(failed, Err((0, ended.clone())));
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
    read_at(&mut reader, &pack, 40 * MB, 1000).await.unwrap();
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
    assert_eq!(usage.fetched_bytes, usage.abandoned_bytes + 2000);
}

#[tokio::test]
async fn a_callback_that_panics_leaks_nothing() {
    let rig = Rig::torbox().await;
    let (pack, file) = video(&rig, 9 * MB).await;
    let callback: ReadEvents = Arc::new(|_| panic!("placeholder"));
    let mode = ReadMode::Playback;
    let mut reader = rig.account.open(file, mode, Some(callback)).unwrap();
    read(&mut reader, &pack, 0, 1000).await.unwrap();
    let dropped = catch_unwind(AssertUnwindSafe(|| drop(reader)));
    assert!(dropped.is_err());
    assert_eq!(rig.account.usage().open_reads, 0);
    soon("the transfer", || rig.fake.host().open_transfers() == 0).await;
}

#[tokio::test]
async fn idle_opens_fill_the_memory_limit_and_block_nobody() {
    let limits = ReadLimits {
        window: 8 * MB,
        total: 5 * MB,
    };
    let rig = Rig::new(Options::real_debrid(), limits).await;
    let (pack, file) = video(&rig, 60 * MB).await;
    let mut idle = Vec::new();
    for _ in 0..12 {
        let mut reader = play(&rig, &file);
        read(&mut reader, &pack, 0, 1).await.unwrap();
        idle.push(reader);
    }
    settle().await;
    // Each holds its own first piece, and some read ahead with the 5 MB they share.
    let held = rig.account.usage().fetched_bytes;
    assert!(held <= 17 * MB, "{held}");
    let mut player = play(&rig, &file);
    let whole = read(&mut player, &pack, 0, 30 * MB).await;
    assert_eq!(whole, Ok(30 * MB));
    // An hour later the others have given their share back.
    let before = rig.account.usage().fetched_bytes;
    for _ in 0..4 {
        settle().await;
        skip(Duration::from_secs(21)).await;
    }
    settle().await;
    read(&mut player, &pack, 30 * MB, 10 * MB).await.unwrap();
    settle().await;
    let ahead = rig.account.usage().fetched_bytes - before - 10 * MB;
    assert!(ahead > 3 * MB, "{ahead}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn many_opens_on_one_account_share_its_connections() {
    for rig in Rig::both().await {
        let (pack, file) = video(&rig, 5 * MB).await;
        rig.fake.host().set_speed(Speed {
            first_byte_ms: 5,
            ..Speed::default()
        });
        // Below the requests a minute that one of the hosts allows.
        let readers: Vec<_> = (0..36)
            .map(|_| {
                let (mut reader, pack) = (play(&rig, &file), pack.clone());
                tokio::spawn(async move { read(&mut reader, &pack, 0, u64::MAX).await })
            })
            .collect();
        for reader in readers {
            assert_eq!(reader.await.unwrap(), Ok(5 * MB));
        }
        assert!(rig.fake.host().peak_transfers() <= 16);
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
        (HostFault::Hang, 50..=63),
        (status(503, None), 50..=63),
        // No use to wait for longer than a read may take.
        (status(503, Some(3600)), 0..=3),
    ] {
        for rig in Rig::both().await {
            let (pack, reader) = reader_at_5_mb(&rig, fault.clone(), When::Always).await;
            let (result, took) = read_while_time_flies(reader, &pack, 5 * MB).await;
            let (good, error) = result.unwrap_err();
            assert!(good == 0 && error.is_transient(), "{fault:?}: {error:?}");
            assert!(seconds.contains(&took), "{fault:?}: {took} s");
        }
    }
}

#[tokio::test]
async fn a_silent_or_crawling_connection_is_replaced() {
    let stall = |after| HostFault::Stall {
        after,
        millis: None,
    };
    let rig = Rig::real_debrid().await;
    let (pack, reader) = reader_at_5_mb(&rig, stall(500_000), When::Once).await;
    let (result, took) = read_while_time_flies(reader, &pack, 5 * MB).await;
    assert_eq!(result, Ok(7 * MB));
    assert!((14..=18).contains(&took), "{took} s");

    // A host that sends a little every now and then is no better.
    let (pack, mut reader) = reader_at_5_mb(&rig, HostFault::Drop, When::Times(0)).await;
    rig.fake.host().set_speed(Speed {
        per_connection: Some(20_000),
        ..Speed::default()
    });
    read(&mut reader, &pack, 5 * MB, 1000).await.unwrap();
    let before = rig.fake.host().requests().len();
    for _ in 0..31 {
        skip(Duration::from_secs(1)).await;
        sleep(Duration::from_millis(15)).await;
    }
    rig.fake.host().set_speed(Speed::default());
    let rest = read(&mut reader, &pack, 5 * MB + 1000, MB).await;
    assert_eq!(rest, Ok(MB));
    assert!(rig.fake.host().requests().len() > before);
}

#[tokio::test]
async fn a_host_that_turns_us_away_is_left_alone_by_everyone() {
    let rig = Rig::torbox().await;
    let (pack, file) = video(&rig, 30 * MB).await;
    let mut running = play(&rig, &file);
    read(&mut running, &pack, 0, 1000).await.unwrap();
    let limited = HostFault::Status {
        code: 429,
        retry_after: Some(3600),
    };
    let target = Target::file(&pack, 0).starting(9 * MB..30 * MB);
    rig.fake.host().fault(target, When::Always, limited);
    // No pause is longer than ten minutes, whatever the host asks for.
    let throttled = |read: &Read| {
        matches!(read, Err((0, Error::Throttled { after }))
            if (590..=600).contains(&after.as_secs()))
    };
    let begun = Instant::now();
    let mut player = play(&rig, &file);
    let first = read_at(&mut player, &pack, 9 * MB, 1).await;
    assert!(throttled(&first), "{first:?}");
    let sent = rig.fake.host().requests().len();
    for _ in 0..3 {
        let other = read(&mut play(&rig, &file), &pack, 0, 1).await;
        assert!(throttled(&other), "{other:?}");
    }
    assert!(begun.elapsed() < Duration::from_secs(2), "all at once");
    assert_eq!(rig.fake.host().requests().len(), sent, "nothing was sent");
    // The request that ran before is not touched.
    read(&mut running, &pack, 1000, 10 * MB).await.unwrap();
}

/// What a real host does after too many requests: silence, and one waiting player at a time
/// may find out when it ends.
#[tokio::test]
async fn silence_locks_a_host_until_one_request_gets_through() {
    let rig = Rig::torbox().await;
    let (pack, file) = video(&rig, 30 * MB).await;
    read(&mut play(&rig, &file), &pack, 0, 1).await.unwrap();
    let before = rig.fake.host().requests().len();
    rig.fake
        .host()
        .fault(Target::default(), When::Times(1), HostFault::Hang);
    let readers: Vec<_> = (0..4)
        .map(|n| {
            let (mut reader, pack) = (play(&rig, &file), pack.clone());
            tokio::spawn(async move {
                // The first runs into the silence before the others come.
                sleep(Duration::from_millis(if n == 0 { 0 } else { 14_900 })).await;
                read_at(&mut reader, &pack, 10 * MB, 1000).await
            })
        })
        .collect();
    while !readers.iter().all(tokio::task::JoinHandle::is_finished) {
        sleep(Duration::from_millis(20)).await;
        skip(Duration::from_millis(500)).await;
    }
    for reader in readers {
        let read = reader.await.unwrap();
        assert!(matches!(read, Ok(1000)), "{read:?}");
    }
    // The one that found out, and then one more for each reader.
    let sent = rig.fake.host().requests().len() - before;
    assert!(sent <= 6, "{sent} requests to a closed host");
}

#[tokio::test]
async fn read_ahead_hides_what_a_host_needs_to_start() {
    /// Plays 30 MB at 10 MB/s from a host that pauses now and then. Returns how often the
    /// player waited after the first 4 MB.
    async fn waits(limits: ReadLimits) -> u64 {
        let rig = Rig::new(Options::real_debrid(), limits).await;
        let (pack, file) = video(&rig, 40 * MB).await;
        rig.fake.host().set_speed(Speed {
            first_byte_ms: 200,
            per_connection: Some(60 * MB),
            stall: Some(infinidysk_testkit::debrid::Stall {
                every_bytes: 5 * MB,
                millis: 150,
            }),
            ..Speed::default()
        });
        let mut reader = play(&rig, &file);
        read(&mut reader, &pack, 0, 4 * MB).await.unwrap();
        let opening = rig.account.usage().waits;
        let begun = Instant::now();
        for n in 0..260 {
            tokio::time::sleep_until(begun + Duration::from_millis(10) * n).await;
            let at = 4 * MB + u64::from(n) * 100_000;
            read(&mut reader, &pack, at, 100_000).await.unwrap();
        }
        rig.account.usage().waits - opening
    }
    let (with, without) = tokio::join!(
        waits(ReadLimits::BALANCED),
        waits(ReadLimits::NO_READ_AHEAD)
    );
    assert!(with * 3 < without, "{with} waits against {without}");
}
