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

use common::{Rig, bind, skip};
use infinidysk_core::trace::{Causes, Event, HostedStep, Trace};
use infinidysk_debrid::{
    Account, Error, FileRef, Proof, RangeReader, ReadEvent, ReadEvents, ReadLimits, ReadMode,
    Suspension,
};
use infinidysk_testkit::debrid::{
    ApiFault, Call, ETag, HostFault, Options, Pack, Shape, Speed, Supply, Target, When,
};
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep, timeout};

const MB: u64 = 1_000_000;
/// The longest request.
const REQUEST: u64 = 64 * MB;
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
    let task = tokio::spawn(async move { read(&mut reader, &pack, at, u64::MAX).await });
    let took = time_flies(&task).await;
    (task.await.unwrap(), took)
}

/// Lets time pass in small steps until `task` is done. Returns how many seconds that were.
async fn time_flies<T>(task: &JoinHandle<T>) -> u64 {
    let begun = Instant::now();
    while !task.is_finished() {
        // Long enough for everything that needs no waiting.
        sleep(Duration::from_millis(20)).await;
        skip(Duration::from_secs(1)).await;
    }
    begun.elapsed().as_secs()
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
            let ReadEvent::Verified { range, proof, .. } = event else {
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
async fn traffic_is_counted_by_what_it_was_for() {
    let rig = Rig::torbox().await;
    let (pack, file) = video(&rig, 3 * MB).await;
    let counted = || {
        let usage = rig.account.usage();
        let (player, import, check) = (usage.player_bytes, usage.import_bytes, usage.check_bytes);
        assert_eq!(usage.fetched_bytes, player + import + check);
        (player, import, check)
    };
    let open = |account: &Account, mode| account.open(file.clone(), mode, None).unwrap();
    let mut player = open(&rig.account, ReadMode::Playback);
    read(&mut player, &pack, 0, u64::MAX).await.unwrap();
    assert_eq!(counted(), (3 * MB, 0, 0));
    let mut import = open(&rig.account, ReadMode::Probe);
    read(&mut import, &pack, 0, 1000).await.unwrap();
    assert_eq!(counted(), (3 * MB, 1000, 0));
    let mut check = open(&rig.account.for_health(), ReadMode::Probe);
    read(&mut check, &pack, 0, 500).await.unwrap();
    assert_eq!(counted(), (3 * MB, 1000, 500));
    assert_eq!(rig.account.usage().failed_reads, 0);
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
    assert!((1000..=MB).contains(&first), "a scan costs {first}");
    read(&mut reader, &pack, 1000, 20 * MB).await.unwrap();
    soon("the window", || fetched() >= 52 * MB).await;
    settle().await;
    let ahead = fetched() - 20 * MB;
    assert!((32 * MB..=32 * MB + CHUNK).contains(&ahead), "{ahead}");
    assert_eq!(rig.fake.host().ranges(&pack, 0), [0..REQUEST]);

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
async fn nothing_is_taken_past_the_end_a_caller_names() {
    let rig = Rig::real_debrid().await;
    let (pack, file) = video(&rig, 60 * MB).await;
    let host = rig.fake.host();
    let mut reader = play(&rig, &file);
    reader.seek(SeekFrom::Start(40 * MB)).await.unwrap();
    reader.set_end(42 * MB + 5);
    read(&mut reader, &pack, 40 * MB, 2 * MB).await.unwrap();
    settle().await;
    assert_eq!(host.ranges(&pack, 0), [40 * MB..42 * MB + 5]);
    // Unless the caller goes there itself.
    read(&mut reader, &pack, 42 * MB, 1000).await.unwrap();

    // A request that runs already ends there too.
    let before = rig.account.usage().fetched_bytes;
    let mut reader = play(&rig, &file);
    read(&mut reader, &pack, 0, 1000).await.unwrap();
    reader.set_end(3 * MB);
    read(&mut reader, &pack, 1000, 3 * MB - 1000).await.unwrap();
    soon("the request", || host.open_transfers() == 0).await;
    let taken = rig.account.usage().fetched_bytes - before;
    assert!((3 * MB..=3 * MB + CHUNK).contains(&taken), "{taken}");
}

#[tokio::test]
async fn a_request_without_room_ends_and_the_next_waits_for_half_the_window() {
    let limits = ReadLimits {
        window: 8 * MB,
        ..ReadLimits::BALANCED
    };
    let rig = Rig::new(Options::torbox(), limits).await;
    let (pack, file) = video(&rig, 60 * MB).await;
    let mut reader = play(&rig, &file);
    read(&mut reader, &pack, 0, 4 * MB).await.unwrap();
    settle().await;
    assert_eq!(rig.fake.host().open_transfers(), 1);
    skip(Duration::from_secs(21)).await;
    soon("the parked request", || {
        rig.fake.host().open_transfers() == 0
    })
    .await;
    read(&mut reader, &pack, 4 * MB, 3 * MB).await.unwrap();
    settle().await;
    assert_eq!(
        rig.fake.host().requests().len(),
        1,
        "the buffer is still long"
    );
    read(&mut reader, &pack, 7 * MB, 2 * MB).await.unwrap();
    settle().await;
    let ranges = rig.fake.host().ranges(&pack, 0);
    assert_eq!(ranges.len(), 2);
    assert!(ranges[1].start >= 12 * MB, "{ranges:?}");
    // It was no failure, and the link is still the first one.
    read(&mut reader, &pack, 9 * MB, 10 * MB).await.unwrap();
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
        (HostFault::Redirect("https://169.254.1.1/a".into()), odd),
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
            // Too little time to wait until another link may be made.
            reader.set_deadline(Some(Instant::now() + Duration::from_secs(25)));
            let (good, error) = read(&mut reader, &pack, 1, u64::MAX).await.unwrap_err();
            reader.set_deadline(None);
            assert_eq!(good + 1, 3 * MB, "{fault:?}");
            assert!(is_right(&error), "{fault:?}: {error:?}");
            let Some(ReadEvent::Failed {
                range,
                proof,
                error: told,
                ..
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

/// A scan opens one file after the other, and each needs a new link.
#[tokio::test]
async fn new_links_go_out_as_fast_as_torbox_allows() {
    let rig = Rig::torbox().await;
    let pack = Pack::season("placeholder-pack", 80, 5_000);
    rig.fake.hold(&pack, Supply::Cached);
    let item = rig.item(&rig.ready(&pack)).await;
    let files = pack.visible().take(80);
    let files = files.map(|f| play(&rig, &bind(&item, &pack, f.index).unwrap()));
    let mut files: Vec<_> = files.collect();
    let scan = tokio::spawn(async move {
        for file in &mut files {
            file.read_u8().await.unwrap();
        }
    });
    let took = time_flies(&scan).await;
    scan.await.unwrap();
    // A busy machine adds to the time that flies.
    assert!((15..=60).contains(&took), "{took} s");
    assert_eq!(rig.fake.calls(Call::Link), 80);
}

/// Checks leave a place at the service for a player, who does not wait behind them.
#[tokio::test]
async fn a_player_gets_its_link_before_a_check_that_came_first() {
    let rig = Rig::torbox().await;
    let pack = Pack::season("placeholder-pack", 5, 5_000);
    rig.fake.hold(&pack, Supply::Cached);
    let item = rig.item(&rig.ready(&pack)).await;
    let files = pack.visible().map(|f| bind(&item, &pack, f.index).unwrap());
    let files: Vec<_> = files.collect();
    rig.fake.fault(Call::Link, When::Always, ApiFault::Hang);
    let checks = rig.account.for_health();
    for file in &files[..4] {
        let mut check = checks.open(file.clone(), ReadMode::Probe, None).unwrap();
        tokio::spawn(async move { check.read_u8().await });
    }
    soon("the checks", || rig.fake.calls(Call::Link) == 3).await;
    settle().await;
    let mut player = play(&rig, &files[4]);
    tokio::spawn(async move { player.read_u8().await });
    soon("the player", || rig.fake.calls(Call::Link) == 4).await;
    let asked = rig.fake.log().pop().unwrap();
    assert_eq!(asked.params["file_id"], files[4].file.to_string());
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

/// What a trace says about links and requests. Each step of one that began has ended before
/// its next.
fn told(trace: &Trace) -> Vec<String> {
    let mut open = HashSet::new();
    let mut steps = Vec::new();
    for record in trace.records().0 {
        let Event::Hosted { step } = record.event else {
            continue;
        };
        match step {
            HostedStep::Waiting { .. } | HostedStep::Waited { .. } => continue,
            HostedStep::LinkAsked { request } | HostedStep::Sent { request, .. } => {
                assert!(open.insert(request), "{step:?} after {steps:?}");
            }
            HostedStep::Answered { request } => {
                assert!(open.contains(&request), "{step:?} after {steps:?}");
            }
            HostedStep::LinkGiven { request, .. }
            | HostedStep::LinkRefused { request, .. }
            | HostedStep::Ended { request, .. } => {
                open.remove(&request);
            }
        }
        steps.push(serde_json::to_string(&step).unwrap());
    }
    steps
}

#[tokio::test]
async fn a_question_for_a_link_that_is_given_up_ends_in_the_trace() {
    let rig = Rig::torbox().await;
    let (pack, file) = video(&rig, 6 * MB).await;
    rig.fake.fault(Call::Link, When::Always, ApiFault::Hang);
    let trace = Arc::new(Trace::new(100));
    let mut reader = play(&rig, &file).with_trace(Arc::clone(&trace));
    let waits = read(&mut reader, &pack, 0, 1);
    assert!(timeout(Duration::from_millis(200), waits).await.is_err());
    drop(reader);
    soon("the end", || told(&trace).len() > 1).await;
    assert_eq!(
        told(&trace),
        [
            r#"{"step":"link_asked","request":1}"#,
            r#"{"step":"link_refused","request":1,"reason":"cancelled"}"#,
        ]
    );
}

#[tokio::test]
async fn a_host_that_sends_its_headers_first_has_not_answered_yet() {
    let rig = Rig::torbox().await;
    let (pack, file) = video(&rig, 6 * MB).await;
    let late = HostFault::Stall {
        after: 0,
        millis: Some(600),
    };
    rig.fake
        .host()
        .fault(Target::file(&pack, 0), When::Once, late);
    let trace = Arc::new(Trace::new(1000));
    let mut reader = play(&rig, &file).with_trace(Arc::clone(&trace));
    read(&mut reader, &pack, 0, 1).await.unwrap();
    let causes = trace.summary().causes;
    assert!(causes.latency >= 500_000_000, "{causes:?}");
    assert!(causes.transfer < causes.latency, "{causes:?}");
}

#[tokio::test]
async fn a_trace_tells_how_a_link_was_renewed() {
    for rig in Rig::both().await {
        let (pack, file) = video(&rig, 9 * MB).await;
        let trace = Arc::new(Trace::new(10_000));
        let mut reader = play(&rig, &file).with_trace(Arc::clone(&trace));
        reader.set_end(MB);
        read(&mut reader, &pack, 0, 1000).await.unwrap();
        settle().await;
        rig.fake.host().expire_links();
        // Real-Debrid hands out the same dead link for a while.
        rig.fake.advance(Duration::from_mins(2));
        reader.set_end(u64::MAX);
        let rest = read(&mut reader, &pack, 1000, u64::MAX).await;
        assert_eq!(rest, Ok(9 * MB - 1000));
        settle().await;
        drop(reader);

        let steps = told(&trace);
        assert_eq!(
            steps,
            [
                r#"{"step":"link_asked","request":1}"#,
                r#"{"step":"link_given","request":1,"renewed":false}"#,
                r#"{"step":"sent","request":1,"start":0,"end":1000000}"#,
                r#"{"step":"answered","request":1}"#,
                r#"{"step":"ended","request":1,"how":"complete"}"#,
                r#"{"step":"sent","request":2,"start":1000000,"end":9000000}"#,
                r#"{"step":"ended","request":2,"how":{"failed":"link_refused"}}"#,
                r#"{"step":"link_asked","request":2}"#,
                r#"{"step":"link_given","request":2,"renewed":true}"#,
                // The new link has to serve the same bytes first.
                r#"{"step":"sent","request":2,"start":0,"end":65536}"#,
                r#"{"step":"answered","request":2}"#,
                r#"{"step":"ended","request":2,"how":"complete"}"#,
                r#"{"step":"sent","request":2,"start":1000000,"end":9000000}"#,
                r#"{"step":"answered","request":2}"#,
                r#"{"step":"ended","request":2,"how":"complete"}"#,
            ]
        );
        let waited = trace.records().0.into_iter().map(|r| match r.event {
            Event::Hosted {
                step: HostedStep::Waited { ns, .. },
            } => ns,
            _ => 0,
        });
        let waited = Duration::from_nanos(waited.sum());
        assert_eq!(rig.account.usage().waited, waited, "short waits count too");
        let summary = trace.summary();
        assert!(summary.stalls > 0 && summary.first_byte_ns.is_some());
        let causes = summary.causes;
        assert!(causes.link > 0 && causes.latency > 0, "{causes:?}");
        let split = causes.link + causes.latency + causes.transfer + causes.other;
        assert_eq!(split, summary.stall_ns);
        let word = |failed| serde_json::to_string(&HostedStep::Waited { ns: 1, failed }).unwrap();
        assert_eq!(word(None), r#"{"step":"waited","ns":1}"#);
        let failed = r#"{"step":"waited","ns":1,"failed":"quota"}"#;
        assert_eq!(word(Some("quota")), failed);
    }
    let usenet = serde_json::to_string(&Causes::default()).unwrap();
    assert!(!usenet.contains("link"), "a Usenet trace stays as it was");
}

#[tokio::test]
async fn a_player_waits_for_another_link_after_two_bad_ones() {
    for rig in Rig::both().await {
        let (pack, file) = video(&rig, 12 * MB).await;
        rig.fake.host().refuse_new_links(2);
        // A check does not wait, and neither does a read with too little time.
        for mode in [ReadMode::Probe, ReadMode::Playback, ReadMode::Playback] {
            let mut reader = rig.account.open(file.clone(), mode, None).unwrap();
            reader.set_deadline(Some(Instant::now() + Duration::from_secs(25)));
            let begun = Instant::now();
            let failed = read(&mut reader, &pack, 0, 1).await;
            assert!(
                matches!(failed, Err((0, Error::Unavailable(_)))),
                "{failed:?}"
            );
            assert!(begun.elapsed() < Duration::from_secs(3));
        }
        assert_eq!(rig.fake.calls(Call::Link), 2, "more would not help");
        assert_eq!(rig.account.suspension(), None);
        let (result, took) = read_while_time_flies(play(&rig, &file), &pack, 0).await;
        assert_eq!(result, Ok(12 * MB));
        assert!((26..=45).contains(&took), "{took} s");
        assert_eq!(rig.fake.calls(Call::Link), 3);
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
async fn a_suspicion_costs_a_read_a_moment_at_most() {
    for rig in Rig::both().await {
        let (pack, file) = video(&rig, 6 * MB).await;
        read(&mut play(&rig, &file), &pack, 0, 1).await.unwrap();
        rig.fake.fault(Call::Link, When::Always, ApiFault::Hang);
        let target = Target::file(&pack, 0);
        rig.fake
            .host()
            .fault(target, When::Times(2), HostFault::Drop);
        let trace = Arc::new(Trace::new(10_000));
        let reader = play(&rig, &file).with_trace(Arc::clone(&trace));
        let (result, took) = read_while_time_flies(reader, &pack, 0).await;
        assert_eq!(result, Ok(6 * MB));
        // Time flies while the bytes are read too. Without a limit the question takes 30 s.
        assert!((3..=12).contains(&took), "{took} s");
        let steps = told(&trace);
        let late = |s: &String| s.contains("link_refused") && s.contains("timeout");
        assert!(steps.iter().any(late), "{steps:?}");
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
async fn a_search_that_ends_early_proves_nothing() {
    let rig = Rig::real_debrid().await;
    let pack = Pack::season("placeholder-pack", 70, 5_000);
    rig.fake.hold(&pack, Supply::Cached);
    rig.fake.shape(&pack, Shape::LinksReversed);
    let file = rig.file(&pack, 0).await;
    let (result, _) = read_while_time_flies(play(&rig, &file), &pack, 0).await;
    assert!(
        matches!(result, Err((0, Error::Unavailable(_)))),
        "{result:?}"
    );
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
            assert_eq!(rig.account.usage().failed_reads, n as u64 + 1);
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
        let trace = Arc::new(Trace::new(10_000));
        let mut reader = play(&rig, &file).with_trace(Arc::clone(&trace));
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
        let steps = told(&trace);
        let other = steps.iter().position(|s| s.contains("other_version"));
        let proof = &steps[other.unwrap() + 1];
        assert!(proof.contains(r#""sent""#) && proof.contains(r#""end":65536"#));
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
        // Only Real-Debrid says that they are gone for good.
        let refused = matches!(error, Error::Refused(_));
        assert!(refused != rig.is_torbox(), "{error:?}");
        assert!(
            refused || matches!(error, Error::Unavailable(_)),
            "{error:?}"
        );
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

        rig.account.suspend(Suspension::Plan);
        let ended = Error::Suspended(Suspension::Plan);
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

        assert!(rig.account.resume());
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
async fn closing_after_a_jump_stops_both_transfers() {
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
        begun.elapsed() < Duration::from_secs(5),
        "it waited for old bytes"
    );
    assert_eq!(rig.fake.host().open_transfers(), 2);
    drop(reader);
    soon("the transfers", || rig.fake.host().open_transfers() == 0).await;
    soon("the connections", || {
        rig.fake.host().open_connections() == 0
    })
    .await;
    let usage = rig.account.usage();
    assert_eq!(usage.fetched_bytes, usage.abandoned_bytes + 2000);
}

/// A player that read the first MB of a file and is at 50 MB now. Two requests run.
async fn jumped(rig: &Rig, events: &Events) -> (Pack, RangeReader) {
    let (pack, file) = video(rig, 200 * MB).await;
    let (mode, events) = (ReadMode::Playback, Some(events.callback()));
    let mut reader = rig.account.open(file, mode, events).unwrap();
    read(&mut reader, &pack, 0, MB).await.unwrap();
    read_at(&mut reader, &pack, 50 * MB, 1000).await.unwrap();
    settle().await;
    assert_eq!(rig.fake.host().open_transfers(), 2);
    assert_eq!(rig.account.usage().open_reads, 1, "one open file");
    (pack, reader)
}

#[tokio::test]
async fn jumps_to_and_fro_keep_two_requests_and_leave_nothing_behind() {
    for options in [Options::torbox(), Options::real_debrid()] {
        // Nothing else fits beside one full window.
        let limits = ReadLimits {
            window: 8 * MB,
            total: 8 * MB,
        };
        let rig = Rig::new(options, limits).await;
        let host = rig.fake.host();
        let (pack, file) = video(&rig, 500 * MB).await;
        let trace = Arc::new(Trace::new(10_000));
        let mut reader = play(&rig, &file).with_trace(Arc::clone(&trace));
        // Where to go, and the requests there are after it.
        let mut starts = Vec::new();
        for (at, new) in [
            (0, true),
            (100, true),
            (0, false),
            (100, false),
            (0, false),
            // The third place ends the older one.
            (200, true),
            (0, false),
            (200, false),
            (100, true),
            (0, true),
            (100, false),
        ] {
            read_at(&mut reader, &pack, at * MB, MB).await.unwrap();
            starts.extend(new.then_some(at * MB));
            let sent: Vec<u64> = host.ranges(&pack, 0).iter().map(|r| r.start).collect();
            assert_eq!(sent, starts, "at {at} MB");
            soon("the third one", || host.open_transfers() <= 2).await;
        }
        // The host sees the end of a transfer a moment after the next one began.
        assert!(host.peak_transfers() <= 3);
        drop(reader);
        soon("the last ones", || host.open_transfers() == 0).await;
        let usage = rig.account.usage();
        assert_eq!(usage.open_reads, 0);
        let numbers: Vec<u64> = trace
            .records()
            .0
            .iter()
            .filter_map(|record| match record.event {
                Event::Hosted {
                    step: HostedStep::Sent { request, .. },
                } => Some(request),
                _ => None,
            })
            .collect();
        assert_eq!(numbers, (1..=starts.len() as u64).collect::<Vec<_>>());
        // The trace says which request each read waited for.
        let mut named = None;
        for record in trace.records().0 {
            let Event::Hosted { step } = record.event else {
                continue;
            };
            match step {
                HostedStep::Waiting { request, .. } => named = request,
                HostedStep::Waited { .. } => assert!(named.take().is_some()),
                _ => {}
            }
        }

        // All of the memory is free for the next player.
        let before = rig.account.usage().fetched_bytes;
        read(&mut play(&rig, &file), &pack, 0, 4 * MB)
            .await
            .unwrap();
        let mut next = play(&rig, &file);
        read(&mut next, &pack, 0, 4 * MB).await.unwrap();
        soon("a full window", || {
            rig.account.usage().fetched_bytes >= before + 4 * MB + 11 * MB
        })
        .await;
    }
}

#[tokio::test]
async fn an_account_that_is_refused_ends_both_positions_at_once() {
    for rig in Rig::both().await {
        let (pack, mut reader) = jumped(&rig, &Events::default()).await;
        rig.fake.revoke_token();
        let ended = Error::Suspended(Suspension::Unauthorized);
        assert_eq!(rig.account.profile().await, Err(Error::Unauthorized));
        let usage = rig.account.usage();
        assert_eq!(usage.open_reads, 0);
        let kept = usage.fetched_bytes - usage.abandoned_bytes;
        assert_eq!(kept, MB + 1000, "every other byte is gone already");
        soon("closing", || rig.fake.host().open_connections() == 0).await;
        // Neither position gives anything, and no jump gets a new one.
        for at in [50 * MB, 0, 100 * MB] {
            let failed = read_at(&mut reader, &pack, at, 1).await;
            assert_eq!(failed, Err((0, ended.clone())));
        }
    }
}

#[tokio::test]
async fn a_position_that_nobody_comes_back_to_ends_after_ten_seconds() {
    for rig in Rig::both().await {
        let host = rig.fake.host();
        let (pack, mut reader) = jumped(&rig, &Events::default()).await;
        skip(Duration::from_secs(8)).await;
        settle().await;
        assert_eq!(host.open_transfers(), 2);
        skip(Duration::from_secs(3)).await;
        soon("the first one", || host.open_connections() == 1).await;
        read_at(&mut reader, &pack, 0, 5 * MB).await.unwrap();
        let ranges = host.ranges(&pack, 0);
        assert_eq!(ranges.len(), 3);
        assert_eq!(ranges[2], ranges[0], "a fresh start");
    }
}

#[tokio::test]
async fn a_position_that_is_kept_makes_room_for_who_waits_for_memory() {
    let limits = ReadLimits {
        window: 8 * MB,
        total: 8 * MB,
    };
    let rig = Rig::new(Options::real_debrid(), limits).await;
    let (pack, _reader) = jumped(&rig, &Events::default()).await;
    let (other, file) = video(&rig, 60 * MB).await;
    let mut player = play(&rig, &file);
    read(&mut player, &other, 0, 5 * MB).await.unwrap();
    soon("its end", || rig.fake.host().open_transfers() == 2).await;
    let left = rig.fake.host().ranges(&pack, 0).len();
    assert_eq!(left, 2, "nobody asked for more there");
}

#[tokio::test]
async fn a_connection_that_closes_while_it_waits_is_no_failure() {
    for rig in Rig::both().await {
        let host = rig.fake.host();
        let events = Events::default();
        let (pack, mut reader) = jumped(&rig, &events).await;
        host.drop_connections();
        settle().await;
        let back = read_at(&mut reader, &pack, 0, 40 * MB).await;
        assert_eq!(back, Ok(40 * MB));
        let ranges = host.ranges(&pack, 0);
        let again = ranges.last().unwrap();
        assert!((MB..40 * MB).contains(&again.start), "{ranges:?}");
        drop(reader);
        // It panics at a failure.
        let read = [0..MB, 50 * MB..50 * MB + 1000, 0..40 * MB];
        assert_eq!(events.verified().0, read);
    }
}

#[tokio::test]
async fn a_position_that_is_kept_takes_no_more_bytes() {
    let rig = Rig::real_debrid().await;
    let (pack, file) = video(&rig, 500 * MB).await;
    // A player that reads this fast has nothing ahead when it jumps.
    rig.fake.host().set_speed(Speed {
        per_connection: Some(40 * MB),
        ..Speed::default()
    });
    let mut reader = play(&rig, &file);
    for n in 0..6 {
        read_at(&mut reader, &pack, n * 80 * MB, 8 * MB)
            .await
            .unwrap();
    }
    let more = rig.account.usage().fetched_bytes - 48 * MB;
    assert!(more <= 6 * CHUNK, "{more} bytes that nobody read");
}

#[tokio::test]
async fn a_player_that_comes_back_can_get_another_link_after_old_failures() {
    let mut options = Options::torbox();
    options.host.names = vec!["127.0.0.1".into(), "localhost".into()];
    let rig = Rig::new(options, ReadLimits::BALANCED).await;
    let (pack, file) = video(&rig, 9 * MB).await;
    let mut reader = play(&rig, &file);
    reader.set_end(3 * MB / 2);
    read(&mut reader, &pack, 0, MB).await.unwrap();
    settle().await;
    // The next request closes the host. The one after it waits for another link in vain.
    let first = rig.fake.host().requests()[0].host.clone();
    let nobody = format!("http://{}:1/", first.split(':').next().unwrap());
    let next = Target::file(&pack, 0).starting(MB..9 * MB);
    let fault = HostFault::Redirect(nobody);
    rig.fake.host().fault(next, When::Once, fault);
    rig.fake.fault(Call::Link, When::Always, ApiFault::Hang);
    reader.set_end(u64::MAX);
    soon("the question", || rig.fake.calls(Call::Link) == 2).await;
    // The player looks elsewhere meanwhile, and gives up there.
    let elsewhere = read_at(&mut reader, &pack, 8 * MB, 1);
    let waits = timeout(Duration::from_millis(100), elsewhere).await;
    assert!(waits.is_err(), "the host is closed");
    skip(Duration::from_secs(4)).await;
    settle().await;

    // The service recovers. It repeats a link for as long as that works.
    rig.fake.clear_faults();
    rig.fake.advance(Duration::from_hours(25));
    // The host stays closed for longer than this.
    reader.set_deadline(Some(Instant::now() + Duration::from_secs(15)));
    let back = read_at(&mut reader, &pack, 0, u64::MAX).await;
    assert_eq!(back, Ok(9 * MB));
}

#[tokio::test]
async fn bytes_for_the_position_that_is_kept_do_not_count_as_those_of_others() {
    let rig = Rig::real_debrid().await;
    let host = rig.fake.host();
    let (pack, file) = video(&rig, 200 * MB).await;
    host.set_speed(Speed {
        per_connection: Some(2 * MB),
        ..Speed::default()
    });
    let hang = Target::file(&pack, 0).starting(50 * MB..200 * MB);
    host.fault(hang, When::Always, HostFault::Hang);
    let events = Events::default();
    let (mode, told) = (ReadMode::Playback, Some(events.callback()));
    let mut reader = rig.account.open(file, mode, told).unwrap();
    read(&mut reader, &pack, 0, MB).await.unwrap();
    let before = rig.account.usage().fetched_bytes;
    reader.set_deadline(Some(Instant::now() + Duration::from_secs(1)));
    let failed = read_at(&mut reader, &pack, 50 * MB, 1).await;
    assert_eq!(failed, Err((0, Error::Timeout)));
    let fetched = rig.account.usage().fetched_bytes;
    assert!(fetched > before, "bytes were on their way at the jump");
    let Some(ReadEvent::Failed { others_served, .. }) = events.take().pop() else {
        panic!("a failed read is told")
    };
    assert!(!others_served, "the trouble may be with the service");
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
        total: 10 * MB,
    };
    let rig = Rig::new(Options::real_debrid(), limits).await;
    let (pack, file) = video(&rig, 60 * MB).await;
    let mut idle = Vec::new();
    for _ in 0..6 {
        let mut reader = play(&rig, &file);
        read(&mut reader, &pack, 0, 3 * MB).await.unwrap();
        idle.push(reader);
    }
    settle().await;
    let mut player = play(&rig, &file);
    let start = read(&mut player, &pack, 0, 20 * MB).await;
    assert_eq!(start, Ok(20 * MB), "a read that waits needs no memory");
    // Nobody reads the others, and this one wants to read ahead.
    settle().await;
    skip(Duration::from_secs(11)).await;
    read(&mut player, &pack, 20 * MB, 1000).await.unwrap();
    settle().await;
    let waits = rig.account.usage().waits;
    read(&mut player, &pack, 20 * MB + 1000, 6 * MB)
        .await
        .unwrap();
    assert_eq!(rig.account.usage().waits, waits);
    // The others go on where they were.
    for reader in &mut idle {
        read(reader, &pack, 3 * MB, MB).await.unwrap();
    }
}

#[tokio::test]
async fn an_open_that_nobody_reads_gives_its_memory_back() {
    let rig = Rig::torbox().await;
    let (pack, file) = video(&rig, 60 * MB).await;
    let mut reader = play(&rig, &file);
    read(&mut reader, &pack, 0, 10 * MB).await.unwrap();
    let usage = || rig.account.usage();
    soon("the window", || usage().fetched_bytes >= 34 * MB).await;
    for _ in 0..5 {
        assert_eq!(usage().abandoned_bytes, 0);
        skip(Duration::from_secs(119)).await;
        settle().await;
    }
    skip(Duration::from_secs(11)).await;
    settle().await;
    assert!(usage().abandoned_bytes > 20 * MB, "{:?}", usage());
    read(&mut reader, &pack, 10 * MB, 20 * MB).await.unwrap();
}

/// Some players load a part and then pause for minutes. Seen with a slow viewer at the real
/// services: after each pause of 86 seconds the whole read-ahead came again.
#[tokio::test]
async fn a_player_that_pauses_between_parts_fetches_each_byte_once() {
    for rig in Rig::both().await {
        let (pack, file) = video(&rig, 60 * MB).await;
        let mut player = play(&rig, &file);
        for part in 0..6 {
            read(&mut player, &pack, part * 10 * MB, 10 * MB)
                .await
                .unwrap();
            settle().await;
            skip(Duration::from_mins(3)).await;
            settle().await;
        }
        drop(player);
        let usage = rig.account.usage();
        assert_eq!((usage.fetched_bytes, usage.abandoned_bytes), (60 * MB, 0));
    }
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
        let places = if rig.is_torbox() { 12 } else { 16 };
        // The host sees the end of a transfer a moment after its reader does.
        let peak = rig.fake.host().peak_transfers();
        assert!(peak <= places + 3, "{peak} transfers at once");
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
    for rig in Rig::both().await {
        // At TorBox two silent requests mean a closed host, and then no time is left to wait
        // for it.
        let silent = if rig.is_torbox() { 29..=34 } else { 50..=63 };
        for (fault, seconds) in [
            (HostFault::Hang, silent),
            (status(503, None), 50..=63),
            // No use to wait for longer than a read may take.
            (status(503, Some(3600)), 0..=3),
        ] {
            let (pack, reader) = reader_at_5_mb(&rig, fault.clone(), When::Always).await;
            let (result, took) = read_while_time_flies(reader, &pack, 5 * MB).await;
            let (good, error) = result.unwrap_err();
            assert!(good == 0 && error.is_transient(), "{fault:?}: {error:?}");
            assert!(seconds.contains(&took), "{fault:?}: {took} s");
            rig.fake.host().clear_faults();
            skip(Duration::from_secs(61)).await;
        }
    }
}

/// One request without an answer is no closed host. The player waits for its end, and nobody
/// else waits at all.
#[tokio::test]
async fn a_request_that_got_lost_is_sent_again() {
    for rig in Rig::both().await {
        let other_pack = Pack::single("placeholder-file.mkv", 3 * MB);
        rig.fake.hold(&other_pack, Supply::Cached);
        let other = rig.file(&other_pack, 0).await;
        let (pack, reader) = reader_at_5_mb(&rig, HostFault::Hang, When::Once).await;
        let (result, took) = read_while_time_flies(reader, &pack, 5 * MB).await;
        assert_eq!(result, Ok(7 * MB));
        assert!((14..=19).contains(&took), "{took} s");

        let begun = Instant::now();
        let result = read(&mut play(&rig, &other), &other_pack, 0, u64::MAX).await;
        assert_eq!(result, Ok(3 * MB));
        assert!(begun.elapsed() < Duration::from_secs(5));
    }
}

#[tokio::test]
async fn a_caller_can_give_up_earlier() {
    let events = Events::default();
    let failing = HostFault::Status {
        code: 503,
        retry_after: None,
    };
    // The host sends a little and stalls, or fails at once.
    let stall = HostFault::Stall {
        after: 100_000,
        millis: None,
    };
    let in_seconds = |n| Some(Instant::now() + Duration::from_secs(n));
    for rig in Rig::both().await {
        for (fault, sent) in [(stall.clone(), 100_000), (failing.clone(), 0)] {
            let (pack, file) = video(&rig, 12 * MB).await;
            let target = Target::file(&pack, 0).starting(5 * MB..12 * MB);
            rig.fake.host().fault(target, When::Always, fault.clone());
            let open = || {
                let mode = ReadMode::Playback;
                let callback = Some(events.callback());
                let mut reader = rig.account.open(file.clone(), mode, callback).unwrap();
                reader.set_deadline(in_seconds(10));
                reader
            };
            let mut reader = open();
            reader.seek(SeekFrom::Start(5 * MB)).await.unwrap();
            let (result, took) = read_while_time_flies(reader, &pack, 5 * MB).await;
            let (good, error) = result.unwrap_err();
            assert_eq!(good, sent, "{fault:?}");
            assert!((9..=11).contains(&took), "{fault:?}: {took} s");
            let reason = matches!(error, Error::Unavailable(_));
            assert_eq!(reason, fault == failing, "{error:?}");
            let failed = events.take().pop();
            assert!(
                matches!(&failed, Some(ReadEvent::Failed { range, error: told, .. })
                    if range.start == 5 * MB + sent && **told == error),
                "{failed:?}"
            );

            // What is here is given out, and nothing else is waited for.
            let mut reader = open();
            read(&mut reader, &pack, 0, 1000).await.unwrap();
            settle().await;
            reader.set_deadline(Some(Instant::now()));
            read(&mut reader, &pack, 1000, 500_000).await.unwrap();
            let sent = rig.account.usage().file_requests;
            let late = read_at(&mut reader, &pack, 9 * MB, 1).await;
            assert_eq!(late, Err((0, Error::Timeout)));
            settle().await;
            assert_eq!(rig.account.usage().file_requests, sent);
            rig.fake.host().clear_faults();
            reader.set_deadline(None);
            read_at(&mut reader, &pack, 9 * MB, 1000).await.unwrap();
        }
    }
}

/// A little at every request is nothing a player can play, and it must hear of that.
#[tokio::test]
async fn a_host_that_always_stalls_after_a_little_fails_the_read() {
    for rig in Rig::both().await {
        let stall = HostFault::Stall {
            after: 1024,
            millis: None,
        };
        let (pack, reader) = reader_at_5_mb(&rig, stall, When::Times(12)).await;
        let links = rig.fake.calls(Call::Link);
        let (result, took) = read_while_time_flies(reader, &pack, 5 * MB).await;
        let (good, error) = result.unwrap_err();
        assert_eq!(error, Error::Timeout);
        assert!((1..10_000).contains(&good), "{good}");
        assert!((57..=63).contains(&took), "{took} s");
        assert!(rig.fake.calls(Call::Link) <= links + 1, "one is enough");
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
    // Time flies while the bytes are read too. A connection that only crawls gets 30 s.
    assert!((14..=25).contains(&took), "{took} s");

    // A host that sends a little every now and then is no better.
    let (pack, mut reader) = reader_at_5_mb(&rig, HostFault::Drop, When::Times(0)).await;
    rig.fake.host().set_speed(Speed {
        per_connection: Some(20_000),
        ..Speed::default()
    });
    read(&mut reader, &pack, 5 * MB, 1000).await.unwrap();
    // The transfer that runs stays slow.
    rig.fake.host().set_speed(Speed::default());
    let before = rig.fake.host().requests().len();
    for _ in 0..31 {
        skip(Duration::from_secs(1)).await;
        sleep(Duration::from_millis(15)).await;
    }
    let rest = read(&mut reader, &pack, 5 * MB + 1000, MB).await;
    assert_eq!(rest, Ok(MB));
    assert!(rig.fake.host().requests().len() > before);
}

#[tokio::test]
async fn a_host_that_asks_for_a_pause_is_left_alone_by_everyone() {
    for code in [429, 503] {
        let rig = Rig::torbox().await;
        let (pack, file) = video(&rig, 30 * MB).await;
        let mut running = play(&rig, &file);
        read(&mut running, &pack, 0, 1000).await.unwrap();
        let limited = HostFault::Status {
            code,
            retry_after: Some(3600),
        };
        let target = Target::file(&pack, 0).starting(9 * MB..30 * MB);
        rig.fake.host().fault(target, When::Always, limited);
        // It asks for an hour, and no pause is longer than ten minutes.
        let begun = Instant::now();
        let mut player = play(&rig, &file);
        let first = read_at(&mut player, &pack, 9 * MB, 1).await;
        let after = Duration::from_mins(10);
        assert_eq!(first, Err((0, Error::Throttled { after })), "{code}");
        let sent = rig.fake.host().requests().len();
        for _ in 0..3 {
            let other = read(&mut play(&rig, &file), &pack, 0, 1).await;
            assert!(
                matches!(other, Err((0, Error::Throttled { after }))
                    if (590..=600).contains(&after.as_secs())),
                "{other:?}"
            );
        }
        assert!(begun.elapsed() < Duration::from_secs(2), "all at once");
        let now = rig.fake.host().requests().len();
        assert_eq!(now, sent, "nothing was sent");
        // The request that ran before is not touched.
        read(&mut running, &pack, 1000, 10 * MB).await.unwrap();
    }
}

#[tokio::test]
async fn too_many_connections_cost_five_seconds() {
    let limited = HostFault::Status {
        code: 429,
        retry_after: None,
    };
    let rig = Rig::torbox().await;
    let (pack, reader) = reader_at_5_mb(&rig, limited, When::Once).await;
    let (result, took) = read_while_time_flies(reader, &pack, 5 * MB).await;
    assert_eq!(result, Ok(7 * MB));
    assert!((4..=8).contains(&took), "{took} s");
}

/// Without time to wait for a host, a read asks once for a link to another one.
#[tokio::test]
async fn a_read_looks_for_an_open_host_before_it_gives_up() {
    let mut options = Options::torbox();
    options.host.names = vec!["127.0.0.1".into(), "localhost".into()];
    let rig = Rig::new(options, ReadLimits::BALANCED).await;
    let (pack, file) = video(&rig, 9 * MB).await;
    read(&mut play(&rig, &file), &pack, 0, 1).await.unwrap();
    let first = rig.fake.host().requests()[0].host.clone();
    let closed = Target::host(first.split(':').next().unwrap());
    let pause = HostFault::Status {
        code: 429,
        retry_after: Some(600),
    };
    rig.fake.host().fault(closed, When::Always, pause);
    let told = read(&mut play(&rig, &file), &pack, 0, 1).await;
    assert!(
        matches!(told, Err((0, Error::Throttled { .. }))),
        "{told:?}"
    );
    // The service repeats a link for as long as it works.
    rig.fake.advance(Duration::from_hours(25));
    let mut reader = play(&rig, &file);
    assert_eq!(read(&mut reader, &pack, 0, u64::MAX).await, Ok(9 * MB));
    assert_eq!(rig.fake.calls(Call::Link), 2);
}

#[tokio::test]
async fn a_torbox_host_that_drops_two_connection_attempts_is_closed() {
    // It never says a word, so the connection is never ready.
    let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = silent.local_addr().unwrap().port();
    let to = |host| HostFault::Redirect(format!("https://{host}:{port}/a"));
    for rig in Rig::both().await {
        let (pack, reader) = reader_at_5_mb(&rig, to("127.0.0.1"), When::Once).await;
        let (result, took) = read_while_time_flies(reader, &pack, 5 * MB).await;
        assert_eq!(result, Ok(7 * MB));
        // For the attempt alone. A closed host would keep it waiting for 30 more.
        assert!((9..=14).contains(&took), "{took} s");
    }
    for rig in Rig::both().await {
        // Another name, because the redirect is an answer of the first host.
        let (pack, reader) = reader_at_5_mb(&rig, to("localhost"), When::Always).await;
        let (result, took) = read_while_time_flies(reader, &pack, 5 * MB).await;
        let (good, error) = result.unwrap_err();
        assert_eq!(good, 0);
        // Closed after 20 seconds. The read waits out the pause, because another one may open
        // the host. It has no time left for a test of its own.
        assert!((49..=63).contains(&took), "{took} s");
        let closed = matches!(error, Error::Throttled { .. });
        assert_eq!(closed, rig.is_torbox(), "{error:?}");
    }
}

#[tokio::test]
async fn a_test_of_a_closed_host_that_breaks_makes_the_pause_longer() {
    for rig in Rig::both().await {
        let nobody = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let refused = format!("http://{}/a", nobody.local_addr().unwrap());
        drop(nobody);
        let refused = HostFault::Redirect(refused);
        let (pack, reader) = reader_at_5_mb(&rig, refused, When::Once).await;
        rig.fake
            .host()
            .fault(Target::default(), When::Once, HostFault::Drop);
        let (result, took) = read_while_time_flies(reader, &pack, 5 * MB).await;
        let after = Duration::from_mins(1);
        assert_eq!(result, Err((0, Error::Throttled { after })));
        assert!((29..=33).contains(&took), "{took} s");
    }
}

/// All readers of a closed host wait for the same moment. None of them may hold a place that
/// a file on another host needs.
#[tokio::test]
async fn a_closed_host_takes_no_place_from_the_others() {
    let mut options = Options::torbox();
    options.host.names = vec!["127.0.0.1".into(), "localhost".into()];
    let rig = Rig::new(options, ReadLimits::BALANCED).await;
    let (pack, closed) = video(&rig, 9 * MB).await;
    let (other_pack, healthy) = {
        let pack = Pack::single("placeholder-file.mkv", 30 * MB);
        rig.fake.hold(&pack, Supply::Cached);
        let file = rig.file(&pack, 0).await;
        (pack, file)
    };
    // The links lead to one host each.
    read(&mut play(&rig, &closed), &pack, 0, 1).await.unwrap();
    let mut player = play(&rig, &healthy);
    read(&mut player, &other_pack, 0, 1).await.unwrap();
    let hosts: HashSet<String> = {
        let requests = rig.fake.host().requests();
        requests.into_iter().map(|r| r.host).collect()
    };
    assert_eq!(hosts.len(), 2);
    let pause = HostFault::Status {
        code: 429,
        retry_after: Some(40),
    };
    rig.fake
        .host()
        .fault(Target::host("127.0.0.1"), When::Once, pause);
    let first = {
        let (mut reader, pack) = (play(&rig, &closed), pack.clone());
        tokio::spawn(async move { read(&mut reader, &pack, 0, 1000).await })
    };
    settle().await;
    let waiting: Vec<_> = (0..20)
        .map(|_| {
            let (mut reader, pack) = (play(&rig, &closed), pack.clone());
            tokio::spawn(async move { read(&mut reader, &pack, 0, 1000).await })
        })
        .collect();
    settle().await;
    let begun = std::time::Instant::now();
    for at in [5 * MB, 25 * MB, 15 * MB] {
        read_at(&mut player, &other_pack, at, MB).await.unwrap();
    }
    assert!(begun.elapsed() < Duration::from_secs(1));
    assert!(waiting.iter().all(|reader| !reader.is_finished()));
    skip(Duration::from_secs(41)).await;
    for reader in waiting.into_iter().chain([first]) {
        assert_eq!(reader.await.unwrap(), Ok(1000));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_torbox_host_gets_twelve_requests_at_once_from_all_accounts() {
    let rig = Rig::torbox().await;
    let (pack, file) = video(&rig, 3 * MB).await;
    let second = infinidysk_debrid::AccountConfig {
        id: uuid::Uuid::from_u128(8),
        ..common::config(&rig.fake)
    };
    let id = second.id;
    rig.accounts.apply(vec![common::config(&rig.fake), second]);
    let second = rig.accounts.get(id).unwrap();
    assert!(second.resume());
    // So slow that none of the first ones ends.
    rig.fake.host().set_speed(Speed {
        per_connection: Some(100_000),
        ..Speed::default()
    });
    let mut readers = tokio::task::JoinSet::new();
    for account in [&rig.account, &second] {
        for _ in 0..14 {
            let mode = ReadMode::Playback;
            let mut reader = account.open(file.clone(), mode, None).unwrap();
            let pack = pack.clone();
            readers.spawn(async move { read(&mut reader, &pack, 0, u64::MAX).await });
        }
    }
    let running = || rig.fake.host().open_transfers();
    soon("the first requests", || running() == 12).await;
    settle().await;
    assert_eq!((running(), rig.fake.host().peak_transfers()), (12, 12));
    readers.shutdown().await;
}

#[tokio::test]
async fn events_tell_how_old_bytes_are_and_whether_others_got_some() {
    let now = || {
        let since = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
        i64::try_from(since.unwrap().as_millis()).unwrap()
    };
    let rig = Rig::real_debrid().await;
    let (pack, file) = video(&rig, 60 * MB).await;
    let events = Events::default();
    let open = || {
        let mode = ReadMode::Playback;
        let callback = Some(events.callback());
        rig.account.open(file.clone(), mode, callback).unwrap()
    };
    let mut reader = open();
    let before = now();
    read(&mut reader, &pack, 0, 5 * MB).await.unwrap();
    settle().await;
    let later = now();
    // These bytes were read ahead, so they are older than the read.
    read(&mut reader, &pack, 5 * MB, 5 * MB).await.unwrap();
    for event in events.take() {
        let ReadEvent::Verified { requested_at, .. } = event else {
            panic!("{event:?}");
        };
        assert!((before..later).contains(&requested_at));
    }

    let dead = HostFault::Status {
        code: 404,
        retry_after: None,
    };
    let target = Target::file(&pack, 0).starting(50 * MB..51 * MB);
    // The first reader has read ahead as far as it goes, so it is quiet now.
    let fetched = || rig.account.usage().fetched_bytes;
    soon("the window", || fetched() >= 35 * MB).await;
    settle().await;
    for others in [false, true] {
        rig.fake.advance(Duration::from_mins(2));
        rig.fake.host().set_speed(Speed {
            first_byte_ms: 100,
            ..Speed::default()
        });
        let dead = dead.clone();
        rig.fake.host().fault(target.clone(), When::Always, dead);
        let mut failing = open();
        failing.set_deadline(Some(Instant::now() + Duration::from_secs(25)));
        let failed = async { read_at(&mut failing, &pack, 50 * MB, 1).await };
        let other = async {
            if others {
                read(&mut reader, &pack, 10 * MB, 30 * MB).await.unwrap();
            }
        };
        let (failed, ()) = tokio::join!(failed, other);
        assert!(failed.is_err());
        let told = events.take().into_iter().find_map(|event| match event {
            ReadEvent::Failed { others_served, .. } => Some(others_served),
            ReadEvent::Verified { .. } => None,
        });
        assert_eq!(told, Some(others));
        rig.fake.host().clear_faults();
        skip(Duration::from_secs(31)).await;
    }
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
        .fault(Target::default(), When::Times(2), HostFault::Hang);
    let readers: Vec<_> = (0..4)
        .map(|n| {
            let (mut reader, pack) = (play(&rig, &file), pack.clone());
            tokio::spawn(async move {
                // The first asks twice and gets no answer before the others come.
                sleep(Duration::from_millis(if n == 0 { 0 } else { 31_000 })).await;
                read_at(&mut reader, &pack, 10 * MB, 1000).await
            })
        })
        .collect();
    while !readers.iter().all(tokio::task::JoinHandle::is_finished) {
        sleep(Duration::from_millis(20)).await;
        skip(Duration::from_millis(500)).await;
    }
    let mut results = Vec::new();
    for reader in readers {
        results.push(reader.await.unwrap());
    }
    // The one that found out had no time left to wait. The others had.
    let found_out = results.remove(0);
    assert!(
        matches!(found_out, Err((0, Error::Throttled { .. }))),
        "{found_out:?}"
    );
    assert_eq!(results, [Ok(1000), Ok(1000), Ok(1000)]);
    // The two that found out, and then one for each other reader.
    let sent = rig.fake.host().requests().len() - before;
    assert!(sent <= 7, "{sent} requests to a closed host");
}
