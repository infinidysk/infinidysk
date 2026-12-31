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
use infinidysk_testkit::debrid::{HostFault, Options, Pack, Speed, Supply, Target, When};
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio::time::{Instant, sleep_until};

const MB: u64 = 1_000_000;
const PLAY: Duration = Duration::from_secs(36);
const READ: u32 = 100_000;

/// Close to what others measured in December 2026.
#[derive(Clone, Copy)]
struct Host {
    name: &'static str,
    /// To the response head, and from there to the first megabyte.
    head: u64,
    start: u64,
    rate: u64,
}

const HOSTS: [Host; 2] = [
    Host {
        name: "like TorBox",
        head: 35,
        start: 0,
        rate: 36 * MB,
    },
    Host {
        name: "like Real-Debrid",
        head: 460,
        start: 900,
        rate: 26 * MB,
    },
];

async fn first_byte(reader: &mut RangeReader, at: u64) -> Duration {
    let begun = Instant::now();
    reader.seek(SeekFrom::Start(at)).await.unwrap();
    reader.read_u8().await.unwrap();
    begun.elapsed()
}

async fn play(host: Host, rate: u64, ahead: bool) -> String {
    let limits = if ahead {
        ReadLimits::BALANCED
    } else {
        ReadLimits::NO_READ_AHEAD
    };
    let options = if host.start == 0 {
        Options::torbox()
    } else {
        Options::real_debrid()
    };
    let rig = Rig::new(options, limits).await;
    let pack = Pack::single("placeholder-file.mkv", 9_000 * MB);
    rig.fake.hold(&pack, Supply::Cached);
    let file = rig.file(&pack, 0).await;
    rig.fake.host().set_speed(Speed {
        first_byte_ms: host.head,
        per_connection: Some(host.rate),
        ..Speed::default()
    });
    if host.start > 0 {
        let slow = HostFault::Stall {
            after: 1000,
            millis: Some(host.start),
        };
        rig.fake.host().fault(Target::default(), When::Always, slow);
    }
    let mut reader = rig.account.open(file, ReadMode::Playback, None).unwrap();
    first_byte(&mut reader, 0).await;
    let opening = rig.account.usage();
    let begun = Instant::now();
    let mut buf = vec![0; READ as usize];
    let step = Duration::from_secs(1) * READ / u32::try_from(rate).unwrap();
    let mut n = 0;
    while begun.elapsed() < PLAY {
        sleep_until(begun + step * n).await;
        reader.read_exact(&mut buf).await.unwrap();
        n += 1;
    }
    let played = rig.account.usage();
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
        "| {} | {} MB/s | {} | {} | {} ms | {per_gb} | {} ms |",
        host.name,
        rate / MB,
        if ahead { "yes" } else { "no" },
        played.waits - opening.waits,
        played.waited.saturating_sub(opening.waited).as_millis(),
        (seeks / 5).as_millis(),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
#[ignore = "measures, and takes 45 seconds"]
async fn players_on_hosts_like_the_real_ones() {
    let mut runs = Vec::new();
    for host in HOSTS {
        for rate in [10 * MB, 2 * MB] {
            for ahead in [true, false] {
                runs.push(tokio::spawn(play(host, rate, ahead)));
            }
        }
    }
    println!(
        "| Host | Player | Read-ahead | Waits | Waited | Requests per GB | First byte after a seek |"
    );
    println!("|---|---|---|---|---|---|---|");
    for run in runs {
        println!("{}", run.await.unwrap());
    }
}
