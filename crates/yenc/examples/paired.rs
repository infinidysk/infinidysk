//! Paired throughput of rapidyenc and the Rust codec on one machine (issue 1966).
//!
//! `cargo run --release -p infinidysk-yenc --example paired`
//!
//! Each row times rapidyenc, rapidyenc again, and the Rust codec, in turn, seven times,
//! and prints the median of each. The second rapidyenc column shows the noise. A row
//! passes when the Rust median is not below the lower rapidyenc median. The rows in
//! `PARITY` pass from 90% of it.
//!
//! The spread of a row is the larger of two numbers: the difference of its two rapidyenc
//! medians, and the range of the middle five of the seven timings of one column. A row is
//! noisy when its spread is above `NOISE` and also above the distance of the Rust median
//! from the floor. Such a row cannot be judged, so it prints `noisy` and never fails the
//! gate. A row far above or far below its floor keeps its verdict.
//!
//! The article rows decode `ARTICLES` different articles, as a stream does. Each article
//! is first copied into one buffer, as it arrives in the read buffer of the NNTP client,
//! and only the decoding is timed.
#![allow(unsafe_code)] // Asks rapidyenc which kernels it chose.

use std::ffi::c_int;
use std::hint::black_box;
use std::time::Instant;

use infinidysk_yenc::{self as rapidyenc, DecodeEnd, DecoderState, rust};

unsafe extern "C" {
    fn rapidyenc_decode_kernel() -> c_int;
    fn rapidyenc_crc_kernel() -> c_int;
}

const ROUNDS: usize = 7;
/// About 700 KB, the usual article size.
const ARTICLE: usize = 716_800;
/// Different articles in the corpus. One article decoded over and over lets the CPU learn
/// the branches of that article, which no stream allows. On a Ryzen 7 5800X3D rapidyenc
/// took 18.9 cycles per 64-byte block with 0.03 mispredicted branches on one repeated
/// article, and 26.7 cycles with 0.22 on 16 different ones; 64 gave the same as 16. The
/// Rust AVX2 kernel has no such branch and took 23 cycles either way.
const ARTICLES: usize = 32;
/// Payload bytes of the small-article row: this many 4 KiB articles are too many to learn.
const SMALL_ARTICLES_FROM: usize = 12 * ARTICLE;
/// About this many payload bytes are decoded for one timing.
const BYTES_PER_TIMING: usize = 300 * ARTICLE;

type Decode = fn(&[u8], &mut Vec<u8>, &mut DecoderState) -> (usize, DecodeEnd);
type Crc = fn(u32, &[u8]) -> u32;
/// One article: its payload and its NNTP wire form.
type Part<'a> = (&'a [u8], Vec<u8>);

/// `SplitMix64` with the benchmark corpus seed.
fn payload(len: usize) -> Vec<u8> {
    let mut state = 1025u64;
    let mut data = Vec::with_capacity(len + 8);
    while data.len() < len {
        state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        data.extend_from_slice(&(z ^ (z >> 31)).to_le_bytes());
    }
    data.truncate(len);
    data
}

/// `data` as articles of `size` bytes.
fn articles(data: &[u8], size: usize) -> Vec<Part<'_>> {
    let parts = data.chunks_exact(size);
    parts
        .map(|part| (part, wire_body(&rapidyenc::encode(part, 128))))
        .collect()
}

/// The NNTP wire form: dot-stuffed lines, then `=yend` and the terminator.
fn wire_body(encoded: &[u8]) -> Vec<u8> {
    let mut wire = Vec::with_capacity(encoded.len() + 64);
    let mut line_start = true;
    for &byte in encoded {
        if line_start && byte == b'.' {
            wire.push(b'.');
        }
        wire.push(byte);
        line_start = byte == b'\n';
    }
    wire.extend_from_slice(b"\r\n=yend size=1 part=1 pcrc32=00000000\r\n.\r\n");
    wire
}

/// Spare output bytes past the decoded length, as `DECODE_SLACK` in the NNTP client.
const DECODE_SLACK: usize = 64;

/// The BODY loop of the NNTP client (`infinidysk-nntp`, `connection.rs`): decode each read,
/// then continue the CRC over the new bytes when a CRC function is given.
///
/// `out` holds the decoded length plus [`DECODE_SLACK`], as the client reserves. The
/// decoders take no more input than `out` has room for, so a call near the end of an
/// article leaves part of its read behind. The client then decodes that rest in a call of
/// its own before it reads again, and so does this loop: a 4 KiB article takes two calls.
fn body(decode: Decode, crc: Option<Crc>, wire: &[u8], read: usize, out: &mut Vec<u8>) -> u32 {
    out.clear();
    let mut state = DecoderState::default();
    let mut sum = 0;
    // The unread part of the current read.
    let (mut from, mut to) = (0, read.min(wire.len()));
    while from < to {
        if out.capacity() == out.len() {
            out.reserve(read);
        }
        let before = out.len();
        let (used, end) = decode(&wire[from..to], out, &mut state);
        if let Some(crc) = crc {
            sum = crc(sum, &out[before..]);
        }
        from += used;
        if end != DecodeEnd::None {
            break;
        }
        if from == to {
            to = wire.len().min(to + read);
        }
    }
    sum
}

/// Rows where the maintainer accepted parity in issue 1966.
///
/// The first two are payloads no article has: all zeros and all escapes. On `x86_64` the
/// Rust AVX2 kernel decodes them as fast as rapidyenc within the noise (95 to 99% on a
/// Skylake Xeon).
///
/// The CRC-32 rows time `crc32fast` against rapidyenc's CRC-32 with no decoding. The two tie
/// within about 1% on a Zen 3 and on a Neoverse-N2, so the row fell either way. The
/// decode-then-CRC row, which is what playback does, stays gated at 100%.
const PARITY: [&str; 4] = [
    "no escapes, line breaks only",
    "every byte escaped",
    "CRC-32, 128 KiB chunks",
    "CRC-32, 64 KiB chunks",
];

/// The largest spread, as a part of the median, that a row may have and still be judged.
const NOISE: f64 = 0.05;

/// What one row says about the gate.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Verdict {
    Pass,
    Fail,
    Noisy,
}

/// Times the three columns in rotating order and prints their medians in MB/s. One
/// timing is `passes` calls of `pass(column)`, which returns the seconds it spent on
/// `bytes` payload bytes. Returns the verdict of the row.
fn row(
    title: &str,
    bytes: usize,
    passes: usize,
    gated: bool,
    pass: &mut dyn FnMut(usize) -> f64,
) -> Verdict {
    let megabytes = f64::from(u32::try_from(bytes * passes).expect("below 4 GB")) / 1e6;
    let mut samples: [Vec<f64>; 3] = Default::default();
    for round in 0..ROUNDS {
        // Another column goes first in each round, so that none always runs in the same
        // position.
        for turn in 0..3 {
            let column = (round + turn) % 3;
            let seconds: f64 = (0..passes).map(|_| pass(column)).sum();
            samples[column].push(megabytes / seconds);
        }
    }
    // The spread leaves out the fastest and the slowest timing of each column.
    let mut spread = 0f64;
    let [first, second, rust] = samples.map(|mut column| {
        column.sort_by(f64::total_cmp);
        let median = column[ROUNDS / 2];
        spread = spread.max((column[ROUNDS - 2] - column[1]) / median);
        median
    });
    spread = spread.max((first - second).abs() / first.min(second));
    let parity = PARITY.contains(&title);
    let floor = if parity { 0.9 } else { 1.0 };
    let margin = (rust / first.min(second) - floor).abs();
    let verdict = if spread > NOISE && spread > margin {
        Verdict::Noisy
    } else if rust >= floor * first.min(second) {
        Verdict::Pass
    } else {
        Verdict::Fail
    };
    println!(
        "| {title} | {first:.0} | {second:.0} | {rust:.0} | {:.1}% | {} |",
        100.0 * rust / first,
        match (gated, verdict) {
            (_, Verdict::Noisy) => "noisy",
            (false, _) => "not gated",
            (true, Verdict::Pass) if parity => "pass (parity)",
            (true, Verdict::Pass) => "pass",
            (true, Verdict::Fail) => "FAIL",
        },
    );
    verdict
}

/// One decode row over `parts`: each payload must come back, then the three columns are
/// timed. `batch` articles at a time are copied into the read buffer and then decoded, so
/// that the timer runs seldom on small articles.
fn decode_row(title: &str, parts: &[Part], batch: usize, read: usize, with_crc: bool) -> Verdict {
    let (native_crc, rust_crc): (Option<Crc>, Option<Crc>) = if with_crc {
        (Some(rapidyenc::crc32), Some(rust::crc32))
    } else {
        (None, None)
    };
    let columns = [
        (rapidyenc::decode_incremental as Decode, native_crc),
        (rapidyenc::decode_incremental as Decode, native_crc),
        (rust::decode_incremental as Decode, rust_crc),
    ];
    // Every article of a row has the same length, so one buffer has the capacity that the
    // client gives each of them.
    let decoded = parts.first().map_or(0, |(payload, _)| payload.len());
    assert!(
        parts.iter().all(|(payload, _)| payload.len() == decoded),
        "{title}: articles differ in length"
    );
    let mut out = Vec::with_capacity(decoded + DECODE_SLACK);
    for (decode, crc) in &columns[1..] {
        for (payload, wire) in parts {
            let sum = body(*decode, *crc, wire, read, &mut out);
            assert!(out == *payload, "{title}: wrong output");
            assert!(
                crc.is_none() || sum == rapidyenc::crc32(0, payload),
                "{title}: wrong CRC"
            );
        }
    }
    // The read buffer and where each article of the batch ends in it.
    let (mut buffer, mut ends) = (Vec::new(), Vec::new());
    let bytes: usize = parts.iter().map(|(payload, _)| payload.len()).sum();
    let mut pass = |column: usize| {
        let (decode, crc) = columns[column];
        let mut seconds = 0.0;
        for batch in parts.chunks(batch) {
            buffer.clear();
            ends.clear();
            for (_, wire) in batch {
                buffer.extend_from_slice(wire);
                ends.push(buffer.len());
            }
            let started = Instant::now();
            let mut from = 0;
            for &end in &ends {
                black_box(body(
                    decode,
                    crc,
                    black_box(&buffer[from..end]),
                    read,
                    &mut out,
                ));
                from = end;
            }
            black_box(&out);
            seconds += started.elapsed().as_secs_f64();
        }
        seconds
    };
    row(
        title,
        bytes,
        (BYTES_PER_TIMING / bytes).max(1),
        true,
        &mut pass,
    )
}

/// One CRC row over `data` in continuation chunks.
fn crc_row(title: &str, data: &[u8], chunk: usize, gated: bool) -> Verdict {
    let sum = |crc: Crc| data.chunks(chunk).fold(0, crc);
    assert_eq!(
        sum(rust::crc32),
        sum(rapidyenc::crc32),
        "{title}: wrong CRC"
    );
    let columns: [Crc; 3] = [rapidyenc::crc32, rapidyenc::crc32, rust::crc32];
    let mut pass = |column: usize| {
        let started = Instant::now();
        black_box(sum(columns[column]));
        started.elapsed().as_secs_f64()
    };
    row(title, data.len(), 2000, gated, &mut pass)
}

/// New processes per kernel in the probe.
const PROBES: usize = 12;
/// Different articles in the probe, and articles decoded for one of its timings.
const PROBE_ARTICLES: usize = 8;
const PROBE_TIMING: usize = 160;
/// Where the article starts in the read buffer, for the four article timings of one probe
/// process. 16 moves every 32-byte load to the other half of its cache line. 2048 moves the
/// input half a page away from the output. The last timing repeats the first: when those
/// two differ, the speed changed in time, not with the offset.
const OFFSETS: [usize; 4] = [0, 16, 2048, 0];
/// Two speeds are the same level when they differ by less than this part.
const SAME_LEVEL: f64 = 0.07;

/// The Rust decoder alone on `parts` with 128 KiB reads, in MB/s: the median of three
/// timings after one that is not counted.
fn probe_speed(parts: &[Part], offset: usize) -> f64 {
    let decoded = parts.first().map_or(0, |(payload, _)| payload.len());
    let passes = (PROBE_TIMING / parts.len()).max(1);
    let megabytes =
        f64::from(u32::try_from(decoded * parts.len() * passes).expect("below 4 GB")) / 1e6;
    let mut out = Vec::with_capacity(decoded + DECODE_SLACK);
    let mut buffer = Vec::new();
    let mut timing = || {
        let mut seconds = 0.0;
        for _ in 0..passes {
            for (_, wire) in parts {
                buffer.clear();
                buffer.resize(offset, 0);
                buffer.extend_from_slice(wire);
                let started = Instant::now();
                black_box(body(
                    rust::decode_incremental,
                    None,
                    black_box(&buffer[offset..]),
                    128 * 1024,
                    &mut out,
                ));
                black_box(&out);
                seconds += started.elapsed().as_secs_f64();
            }
        }
        megabytes / seconds
    };
    timing();
    let mut samples = [timing(), timing(), timing()];
    samples.sort_by(f64::total_cmp);
    samples[1]
}

/// One probe process: the article at each of `OFFSETS`, then twice the escape rate, then
/// every byte escaped. Prints the six speeds on one line.
fn probe_one() {
    let corpus = payload(PROBE_ARTICLES * ARTICLE);
    let mut twice = corpus.clone();
    for byte in &mut twice {
        if (64..192).contains(byte) {
            *byte = byte.wrapping_add(128);
        }
    }
    let escaped = vec![214u8; ARTICLE];
    let article = articles(&corpus, ARTICLE);
    // Not counted: the CPU clock rises and the pages of the buffers arrive.
    let started = Instant::now();
    while started.elapsed().as_millis() < 300 {
        probe_speed(&article, 0);
    }
    let mut speeds: Vec<f64> = OFFSETS
        .iter()
        .map(|&offset| probe_speed(&article, offset))
        .collect();
    speeds.push(probe_speed(&articles(&twice, ARTICLE), 0));
    speeds.push(probe_speed(&articles(&escaped, ARTICLE), 0));
    let speeds: Vec<String> = speeds.iter().map(|speed| format!("{speed:.0}")).collect();
    println!("{}", speeds.join(" "));
}

/// `speeds` as levels: runs of sorted speeds where each is within `SAME_LEVEL` of the one
/// before. Each level prints as `lowest to highest (count)`.
fn levels(mut speeds: Vec<f64>) -> String {
    speeds.sort_by(f64::total_cmp);
    let mut text = Vec::new();
    let mut from = 0;
    for at in 1..=speeds.len() {
        if at < speeds.len() && speeds[at] <= speeds[at - 1] * (1.0 + SAME_LEVEL) {
            continue;
        }
        let (low, high) = (speeds[from], speeds[at - 1]);
        text.push(if at - from == 1 {
            format!("{low:.0} (1)")
        } else {
            format!("{low:.0} to {high:.0} ({})", at - from)
        });
        from = at;
    }
    text.join(", ")
}

/// Times each kernel that this CPU supports in `PROBES` new processes. A kernel that has
/// two speeds between processes shows two levels in its row.
///
/// Each process is pinned to one of the first four CPUs in turn, with `taskset`. The last
/// column lists the article speeds by CPU: a level that belongs to a CPU shows there.
fn probe() {
    use std::process::Command;
    let exe = std::env::current_exe().expect("the path of this benchmark");
    let cpus = std::thread::available_parallelism()
        .map_or(1, usize::from)
        .min(4);
    println!(
        "Rust only, {PROBES} new processes per kernel. MB/s as: lowest to highest (processes)."
    );
    println!();
    println!(
        "| Kernel | article, 128 KiB reads | changed with input offset / in time | twice the \
         escape rate | every byte escaped | article, by CPU |"
    );
    println!("|---|---|---|---|---|---|");
    for kernel in rust::kernels() {
        let mut columns: [Vec<f64>; 3] = Default::default();
        let (mut with_offset, mut in_time) = (0, 0);
        let mut by_cpu = vec![Vec::new(); cpus];
        let mut pinned = true;
        for process in 0..PROBES {
            let cpu = process % cpus;
            let on_cpu = Command::new("taskset")
                .args(["-c", &cpu.to_string()])
                .arg(&exe)
                .arg("--probe-one")
                .env("YENC_KERNEL", kernel)
                .output();
            let output = match on_cpu {
                Ok(output) if output.status.success() => output,
                // No `taskset`, or the container may not use that CPU.
                _ => {
                    pinned = false;
                    Command::new(&exe)
                        .arg("--probe-one")
                        .env("YENC_KERNEL", kernel)
                        .output()
                        .expect("the benchmark starts itself")
                }
            };
            let speeds: Vec<f64> = String::from_utf8_lossy(&output.stdout)
                .split_whitespace()
                .filter_map(|speed| speed.parse().ok())
                .collect();
            let [first, shifted, far, again, twice, escaped] = speeds[..] else {
                println!("| {kernel} | a probe process failed | | | | |");
                continue;
            };
            let same = |a: f64, b: f64| (a - b).abs() <= SAME_LEVEL * a.min(b);
            if !same(first, again) {
                in_time += 1;
            } else if !same(first, shifted) || !same(first, far) {
                with_offset += 1;
            }
            by_cpu[cpu].push(format!("{first:.0}"));
            columns[0].push(first);
            columns[1].push(twice);
            columns[2].push(escaped);
        }
        let [article, twice, escaped] = columns.map(levels);
        let by_cpu = if pinned {
            let cpus = by_cpu.iter().enumerate();
            let cpus: Vec<String> = cpus
                .map(|(cpu, speeds)| format!("{cpu}: {}", speeds.join(" ")))
                .collect();
            cpus.join("; ")
        } else {
            "not pinned".to_owned()
        };
        println!(
            "| {kernel} | {article} | {with_offset} / {in_time} | {twice} | {escaped} | {by_cpu} |"
        );
    }
}

fn main() {
    match std::env::args().nth(1).as_deref() {
        // For the volunteer image: the kernels to time one after the other.
        Some("--kernels") => return println!("{}", rust::kernels().join(" ")),
        Some("--probe") => return probe(),
        Some("--probe-one") => return probe_one(),
        _ => {}
    }
    let corpus = payload(ARTICLES * ARTICLE);
    let article = &corpus[..ARTICLE];
    let parts = articles(&corpus, ARTICLE);
    // SAFETY: plain getters, called after `encode` above initialised rapidyenc.
    let (decode_kernel, crc_kernel) =
        unsafe { (rapidyenc_decode_kernel(), rapidyenc_crc_kernel()) };
    println!(
        "{} {}: rapidyenc decode kernel {decode_kernel:#x}, CRC kernel {crc_kernel:#x}; Rust decode kernel {}",
        std::env::consts::OS,
        std::env::consts::ARCH,
        rust::kernel(),
    );
    println!();
    println!("| Row | rapidyenc MB/s | rapidyenc again | Rust MB/s | Rust / rapidyenc | Gate |");
    println!("|---|---:|---:|---:|---:|---|");

    let mut failed = Vec::new();
    let mut noisy = 0;
    let mut gate = |title: &str, verdict: Verdict| match verdict {
        Verdict::Pass => {}
        Verdict::Fail => failed.push(title.to_owned()),
        Verdict::Noisy => noisy += 1,
    };

    for (title, read) in [
        ("article, 128 KiB reads", 128 * 1024),
        ("article, 16 KiB reads", 16 * 1024),
        ("article, 4 KiB reads", 4096),
        ("article, 1 KiB reads", 1024),
        ("article, 1460-byte reads", 1460),
    ] {
        gate(title, decode_row(title, &parts, 1, read, false));
    }
    let title = "article, decode then CRC, 128 KiB reads";
    gate(title, decode_row(title, &parts, 1, 128 * 1024, true));

    // The speed-test inputs of node-yencode, and a stuffed dot on every line. The first
    // two repeat one byte, so one article of each says everything.
    let plain = vec![0u8; ARTICLE];
    let escaped = vec![214u8; ARTICLE];
    let dots = vec![4u8; ARTICLE];
    let mut twice = corpus.clone();
    for byte in &mut twice {
        if (64..192).contains(byte) {
            *byte = byte.wrapping_add(128);
        }
    }
    for (title, data) in [
        ("no escapes, line breaks only", &plain[..]),
        ("every byte escaped", &escaped[..]),
        ("twice the escape rate", &twice[..]),
    ] {
        let parts = articles(data, ARTICLE);
        gate(title, decode_row(title, &parts, 1, 128 * 1024, false));
    }
    let title = "4 KiB articles, each one different";
    let small = articles(&corpus[..SMALL_ARTICLES_FROM], 4096);
    gate(
        title,
        decode_row(title, &small, ARTICLE / 4096, 128 * 1024, false),
    );
    // rapidyenc's encoder escapes a leading dot; many posters do not, and NNTP stuffs it.
    let title = "every line starts with a stuffed dot";
    let stuffed = [&b".."[..], &[b'.'; 127], b"\r\n"]
        .concat()
        .repeat(ARTICLE / 128);
    let stuffed = [&stuffed[..], b"=yend\r\n.\r\n"].concat();
    let stuffed = [(&dots[..ARTICLE / 128 * 128], stuffed)];
    gate(title, decode_row(title, &stuffed, 1, 128 * 1024, false));

    // The CRC rows do not depend on the decode kernel, so a run that only compares decode
    // kernels leaves them out.
    if std::env::var_os("YENC_DECODE_ONLY").is_none() {
        for (title, chunk) in [
            ("CRC-32, 128 KiB chunks", 128 * 1024),
            ("CRC-32, 64 KiB chunks", 65_536),
        ] {
            gate(title, crc_row(title, article, chunk, true));
        }
        // The per-call cost on short buffers, as archive headers are. Speed does not matter
        // there.
        let short = crc_row("CRC-32, 32-byte chunks", article, 32, false);
        noisy += usize::from(short == Verdict::Noisy);
    }

    println!();
    if noisy > 0 {
        println!(
            "NOISY: {noisy} rows had timings that spread too much to judge. Something \
             else used the CPU. Please run again on a quiet machine."
        );
    }
    if failed.is_empty() && noisy > 0 {
        println!("GATE: no verdict on the noisy rows, pass on the others");
    } else if failed.is_empty() {
        println!("GATE: pass");
    } else {
        println!("GATE: FAIL in {}", failed.join("; "));
        std::process::exit(1);
    }
}
