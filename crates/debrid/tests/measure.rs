//! What players would notice on hosts like the real ones. Takes 45 seconds:
//!
//!     cargo test -p infinidysk-debrid --test measure -- --ignored --nocapture
#![allow(clippy::unwrap_used)] // Test helpers outside `#[test]` fns; panics are the assertions.
#![allow(clippy::significant_drop_tightening)] // Readers stay open on purpose.

mod common;

use std::io::SeekFrom;
use std::time::Duration;

use common::Rig;
use infinidysk_debrid::{RangeReader, ReadLimits, ReadMode};
use infinidysk_testkit::debrid::{Options, Pack, Speed};
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio::time::{Instant, sleep_until};

const MB: u64 = 1_000_000;
const PLAY: Duration = Duration::from_secs(36);
/// What a player spends on filling its own buffer.
const START: Duration = Duration::from_secs(3);
const READ: u32 = 100_000;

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

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
#[ignore = "measures, and takes 45 seconds"]
async fn players_on_hosts_like_the_real_ones() {
    let mut runs = Vec::new();
    for options in [Options::torbox(), Options::real_debrid()] {
        for player in PLAYERS {
            runs.push(tokio::spawn(play(options.clone(), player)));
        }
    }
    println!(
        "| Host | Player | Limits | Waited in the first 3 s | Waits later | Waited later | Requests per GB | First byte | After a seek |"
    );
    println!("|---|---|---|---|---|---|---|---|---|");
    for run in runs {
        println!("{}", run.await.unwrap());
    }
}
