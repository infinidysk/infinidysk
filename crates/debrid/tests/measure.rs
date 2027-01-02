//! What players would notice on hosts like the real ones. Takes 60 seconds:
//!
//!     cargo test -p infinidysk-debrid --test measure -- --ignored --nocapture
#![allow(clippy::unwrap_used)] // Test helpers outside `#[test]` fns; panics are the assertions.
#![allow(clippy::significant_drop_tightening)] // Readers stay open on purpose.

mod common;

use std::io::SeekFrom;
use std::sync::Arc;
use std::time::Duration;

use common::Rig;
use infinidysk_debrid::{RangeReader, ReadLimits, ReadMode};
use infinidysk_testkit::debrid::{Options, Pack, Speed};
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio::task::JoinSet;
use tokio::time::{Instant, sleep, sleep_until};

const MB: u64 = 1_000_000;
const PLAY: Duration = Duration::from_secs(36);
/// What a player spends on filling its own buffer.
const START: Duration = Duration::from_secs(3);
const READ: u32 = 100_000;
/// Time for the others to fill their windows.
const AHEAD_OF_FIFTH: Duration = Duration::from_secs(10);

const NONE: ReadLimits = ReadLimits::NO_READ_AHEAD;
/// Megabytes per second, and the limits.
const PLAYERS: [(u64, &str, ReadLimits); 6] = [
    (2, "Balanced", ReadLimits::BALANCED),
    (10, "Balanced", ReadLimits::BALANCED),
    (15, "Balanced", ReadLimits::BALANCED),
    (10, "Low resources", ReadLimits::LOW_RESOURCES),
    (2, "no read-ahead", NONE),
    (10, "no read-ahead", NONE),
];

async fn first_byte(reader: &mut RangeReader, at: u64) -> Duration {
    let begun = Instant::now();
    reader.seek(SeekFrom::Start(at)).await.unwrap();
    reader.read_u8().await.unwrap();
    begun.elapsed()
}

async fn play(options: Options, player: (u64, &str, ReadLimits)) -> String {
    let (rate, name, limits) = player;
    let service = options.service;
    let rig = Rig::new(options, limits).await;
    let pack = Pack::single("placeholder-file.mkv", 9_000 * MB);
    let file = rig.file(&pack, 0).await;
    rig.fake.host().set_speed(Speed::measured(service));
    let mut reader = rig.account.open(file, ReadMode::Playback, None).unwrap();
    let start = first_byte(&mut reader, 0).await;
    let opening = rig.account.usage();
    let begun = Instant::now();
    let mut buf = vec![0; READ as usize];
    let step = Duration::from_secs(1) * READ / u32::try_from(rate * MB).unwrap();
    let mut n = 0;
    let mut started = None;
    while begun.elapsed() < PLAY {
        sleep_until(begun + step * n).await;
        reader.read_exact(&mut buf).await.unwrap();
        n += 1;
        if begun.elapsed() > START {
            started.get_or_insert_with(|| rig.account.usage());
        }
    }
    let (started, played) = (started.unwrap(), rig.account.usage());
    let starts: Vec<u64> = rig
        .fake
        .host()
        .ranges(&pack, 0)
        .iter()
        .map(|r| r.start)
        .collect();
    let (first, last) = (starts[0], starts[starts.len() - 1]);
    let per_gb = (starts.len() as u64 - 1) * 1000 * MB / (last - first).max(1);
    let mut seeks = Duration::ZERO;
    for n in 1..=5 {
        seeks += first_byte(&mut reader, 1_000 * MB * n).await;
    }
    format!(
        "| {service:?} | {rate} MB/s | {name} | {} ms | {} | {} ms | {per_gb} | {} ms | {} ms |",
        started.waited.saturating_sub(opening.waited).as_millis(),
        played.waits - started.waits,
        played.waited.saturating_sub(started.waited).as_millis(),
        start.as_millis(),
        (seeks / 5).as_millis(),
    )
}

/// Plays another file of the account after `wait`, and returns how long its reads took in
/// the first seconds and after them.
async fn play_along(rig: Arc<Rig>, index: u64, rate: u64, wait: Duration) -> [u128; 2] {
    let pack = Pack::single("placeholder-file.mkv", 9_000 * MB + index);
    let file = rig.file(&pack, 0).await;
    let mut reader = rig.account.open(file, ReadMode::Playback, None).unwrap();
    let mut buf = vec![0; READ as usize];
    let step = Duration::from_secs(1) * READ / u32::try_from(rate * MB).unwrap();
    let (mut n, mut waited) = (0, [Duration::ZERO; 2]);
    sleep(wait).await;
    first_byte(&mut reader, 0).await;
    let playing = Instant::now();
    while playing.elapsed() + wait < PLAY {
        sleep_until(playing + step * n).await;
        let asked = Instant::now();
        reader.read_exact(&mut buf).await.unwrap();
        // Bytes that are there take no time worth counting.
        if asked.elapsed() > Duration::from_millis(1) {
            waited[usize::from(playing.elapsed() > START)] += asked.elapsed();
        }
        n += 1;
    }
    waited.map(|waited| waited.as_millis())
}

/// Four players fill the shared memory, and a faster one comes later.
async fn five_players() -> String {
    let rig = Rig::new(Options::real_debrid(), ReadLimits::LOW_RESOURCES).await;
    let speed = Speed::measured(rig.fake.service());
    rig.fake.host().set_speed(speed);
    let rig = Arc::new(rig);
    let mut four = JoinSet::new();
    for index in 1..5 {
        four.spawn(play_along(Arc::clone(&rig), index, 2, Duration::ZERO));
    }
    let [first, later] = play_along(rig, 5, 10, AHEAD_OF_FIFTH).await;
    let four = four.join_all().await;
    let worst = |part: usize| four.iter().map(|waited| waited[part]).max().unwrap();
    format!(
        "| fifth, 10 MB/s | {first} ms | {later} ms |\n| worst of four, 2 MB/s | {} ms | {} ms |",
        worst(0),
        worst(1)
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
#[ignore = "measures, and takes 45 seconds"]
async fn players_on_hosts_like_the_real_ones() {
    let mut runs = Vec::new();
    for options in [Options::torbox(), Options::real_debrid()] {
        for player in PLAYERS {
            runs.push(tokio::spawn(play(options.clone(), player)));
        }
    }
    let five = tokio::spawn(five_players());
    println!(
        "| Host | Player | Limits | Waited in the first 3 s | Waits later | Waited later | Requests per GB | First byte | After a seek |"
    );
    println!("|---|---|---|---|---|---|---|---|---|");
    for run in runs {
        println!("{}", run.await.unwrap());
    }
    println!("| Five players | Waited in the first 3 s | Waited later |\n|---|---|---|");
    println!("{}", five.await.unwrap());
}

/// Reads the first MB of a file, its last MB and then from the beginning, as many players do
/// when somebody presses play. Returns how long it takes until 2 s of video at 25 Mbit/s are
/// there, and the requests for it.
async fn press_play(rig: &Rig, size: u64) -> (u128, usize) {
    let pack = Pack::single("placeholder-file.mkv", size);
    let file = rig.file(&pack, 0).await;
    let mut reader = rig.account.open(file, ReadMode::Playback, None).unwrap();
    let mut buf = vec![0; 250_000];
    let begun = Instant::now();
    for (at, len) in [(0, MB), (size - MB, MB), (0, 25 * MB / 4)] {
        reader.seek(SeekFrom::Start(at)).await.unwrap();
        for _ in 0..len / buf.len() as u64 {
            reader.read_exact(&mut buf).await.unwrap();
        }
    }
    let requests = rig.fake.host().ranges(&pack, 0).len();
    (begun.elapsed().as_millis(), requests)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
#[ignore = "measures, and takes 15 seconds"]
async fn pressing_play_on_hosts_like_the_real_ones() {
    println!("| Host | Median of 5 | Fastest | Slowest | Requests |\n|---|---|---|---|---|");
    for options in [Options::torbox(), Options::real_debrid()] {
        let service = options.service;
        let rig = Rig::new(options, ReadLimits::BALANCED).await;
        rig.fake.host().set_speed(Speed::measured(service));
        let mut plays = Vec::new();
        for n in 0..5 {
            plays.push(press_play(&rig, 9_000 * MB + n).await);
        }
        plays.sort_unstable();
        let (ms, requests) = plays[2];
        println!(
            "| {service:?} | {ms} ms | {} ms | {} ms | {requests} |",
            plays[0].0, plays[4].0
        );
    }
}
