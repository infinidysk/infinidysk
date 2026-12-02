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
//! Exit codes: 0 when no row failed, `TIMING_MISS` when a row was below its floor. Any other
//! code means that the benchmark stopped before its end: a wrong decoded byte, a wrong CRC
//! or a crash. The caller must not take that for a timing result.
//!
//! The article rows decode `ARTICLES` different articles, as a stream does. Each article
//! is first copied into one buffer, as it arrives in the read buffer of the NNTP client,
//! and only the decoding is timed.
#![allow(unsafe_code)] // Asks rapidyenc which kernels it chose.

use std::ffi::{c_int, c_void};
use std::hint::black_box;
use std::time::Instant;

use infinidysk_yenc::{self as rapidyenc, DecodeEnd, DecoderState, rust};

unsafe extern "C" {
    fn rapidyenc_decode_kernel() -> c_int;
    fn rapidyenc_crc_kernel() -> c_int;
    // For the probe: a child process without a new program.
    fn fork() -> c_int;
    fn pipe(fds: *mut c_int) -> c_int;
    fn read(fd: c_int, buffer: *mut c_void, count: usize) -> isize;
    fn write(fd: c_int, buffer: *const c_void, count: usize) -> isize;
    fn close(fd: c_int) -> c_int;
    fn waitpid(pid: c_int, status: *mut c_int, options: c_int) -> c_int;
    fn _exit(status: c_int) -> !;
    fn madvise(address: *mut c_void, length: usize, advice: c_int) -> c_int;
}

#[cfg(target_os = "linux")]
unsafe extern "C" {
    fn prctl(option: c_int, ...) -> c_int;
}

/// Turns on the Linux mitigation Speculative Store Bypass Disable for this process and the
/// processes it starts, when `YENC_SSBD` is set. Returns whether the kernel refused.
///
/// With the mitigation, a load waits until the CPU knows the address of every earlier
/// store. Kernels before Linux 5.16 turn it on for every process with a seccomp filter,
/// which a Docker container has by default; newer kernels only for a process that asks.
#[cfg(target_os = "linux")]
fn store_bypass_off() -> bool {
    const PR_SET_SPECULATION_CTRL: c_int = 53;
    const PR_SPEC_STORE_BYPASS: std::ffi::c_ulong = 0;
    const PR_SPEC_DISABLE: std::ffi::c_ulong = 1 << 2;
    const UNUSED: std::ffi::c_ulong = 0;
    if std::env::var_os("YENC_SSBD").is_none() {
        return false;
    }
    // SAFETY: the call changes only how this process speculates.
    let result = unsafe {
        prctl(
            PR_SET_SPECULATION_CTRL,
            PR_SPEC_STORE_BYPASS,
            PR_SPEC_DISABLE,
            UNUSED,
            UNUSED,
        )
    };
    result != 0
}

#[cfg(not(target_os = "linux"))]
fn store_bypass_off() -> bool {
    std::env::var_os("YENC_SSBD").is_some()
}

/// What Linux says about Speculative Store Bypass for this process, for example
/// `thread vulnerable` (no mitigation) or `thread force mitigated`.
fn store_bypass() -> String {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    status
        .lines()
        .find_map(|line| line.strip_prefix("Speculation_Store_Bypass:"))
        .map_or_else(|| "unknown".to_owned(), |state| state.trim().to_owned())
}

const ROUNDS: usize = 7;
/// The exit code for a row below its floor. A panic exits with 101.
const TIMING_MISS: i32 = 3;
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
fn decode_row(
    title: &str,
    parts: &[Part],
    batch: usize,
    read: usize,
    rust_crc: Option<Crc>,
) -> Verdict {
    let native_crc: Option<Crc> = rust_crc.map(|_| rapidyenc::crc32 as Crc);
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
fn crc_row(title: &str, data: &[u8], chunk: usize, gated: bool, rust_crc: Crc) -> Verdict {
    let sum = |crc: Crc| data.chunks(chunk).fold(0, crc);
    assert_eq!(sum(rust_crc), sum(rapidyenc::crc32), "{title}: wrong CRC");
    let columns: [Crc; 3] = [rapidyenc::crc32, rapidyenc::crc32, rust_crc];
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
/// More input offsets, timed last in each probe process and printed in the raw line only.
/// A Celeron J4125 decoded 8% faster with the input at offset 16 than at offset 0, in every
/// process. These show which positions in a 64-byte cache line are slow.
const MORE_OFFSETS: [usize; 5] = [1, 8, 24, 32, 48];
/// Two speeds are the same level when they differ by less than this part.
const SAME_LEVEL: f64 = 0.07;
/// What one probe process does before each timing with fixed buffers, after the first.
const STEPS: [&str; 13] = [
    "nothing",
    "new output pages",
    "new input pages",
    "other page faults",
    "sleep",
    "fork (child)",
    "fork (parent)",
    "stack 16 bytes lower",
    "stack 32 bytes lower",
    "stack 48 bytes lower",
    "buffers at 2 MiB, small pages",
    "huge pages",
    "huge pages, input moved by 2048",
];
/// For each of `STEPS`, the timing it is compared with: 0 is the first timing with fixed
/// buffers, and n is the timing after step n. The fork steps both follow the sleep. The
/// stack steps and the 2 MiB step follow the parent of the fork. Each huge-page step
/// follows the step before it.
const BEFORE: [usize; 13] = [0, 1, 2, 3, 4, 5, 5, 7, 7, 7, 7, 11, 12];
/// The first of `STEPS` that needs huge pages.
const FIRST_HUGE_STEP: usize = 11;
/// The size of a huge page on `x86_64`.
const HUGE: usize = 2 << 20;

/// The median of three timings after one that is not counted.
fn median_speed(mut timing: impl FnMut() -> f64) -> f64 {
    timing();
    let mut samples = [timing(), timing(), timing()];
    samples.sort_by(f64::total_cmp);
    samples[1]
}

/// The Rust decoder alone on `parts` with 128 KiB reads, in MB/s. Each article is first
/// copied into one read buffer. The buffers are new in each call.
fn probe_speed(parts: &[Part], offset: usize) -> f64 {
    let decoded = parts.first().map_or(0, |(payload, _)| payload.len());
    let passes = (PROBE_TIMING / parts.len()).max(1);
    let megabytes =
        f64::from(u32::try_from(decoded * parts.len() * passes).expect("below 4 GB")) / 1e6;
    let mut out = Vec::with_capacity(decoded + DECODE_SLACK);
    let mut buffer = Vec::new();
    median_speed(|| {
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
    })
}

/// The Rust decoder alone on one article, in MB/s, from `input` into `out`. Nothing is
/// copied or allocated: every call with the same two buffers uses the same memory.
fn fixed_speed(input: &[u8], out: &mut Vec<u8>) -> f64 {
    let megabytes = f64::from(u32::try_from(ARTICLE * PROBE_TIMING).expect("below 4 GB")) / 1e6;
    median_speed(|| {
        let started = Instant::now();
        for _ in 0..PROBE_TIMING {
            black_box(body(
                rust::decode_incremental,
                None,
                black_box(input),
                128 * 1024,
                out,
            ));
        }
        black_box(&*out);
        megabytes / started.elapsed().as_secs_f64()
    })
}

/// Gives the whole pages inside the `len` bytes at `memory` back to the kernel. The next
/// touch of each gets a new page of zeros at the same address.
///
/// SAFETY: the bytes are one allocated block that the caller may overwrite.
unsafe fn drop_pages(memory: *mut u8, len: usize) {
    const PAGE: usize = 4096;
    const MADV_DONTNEED: c_int = 4;
    let skip = memory.align_offset(PAGE);
    if let Some(whole) = len.checked_sub(skip).map(|len| len & !(PAGE - 1)) {
        // SAFETY: the range is inside the block of the caller. The allocator keeps nothing
        // of its own inside an allocated block.
        unsafe { madvise(memory.add(skip).cast(), whole, MADV_DONTNEED) };
    }
}

/// `timing` in a child made with `fork`, or 0 when that failed. The child has the addresses
/// of this process and shares each page with it until one of the two writes to the page.
fn forked_speed(mut timing: impl FnMut() -> f64) -> f64 {
    let mut fds = [0; 2];
    let mut bits = [0u8; 8];
    // SAFETY: this process has one thread, so the child can allocate. `fds` has room for
    // the two descriptors, and each read and write stays inside its 8-byte array.
    let got = unsafe {
        if pipe(fds.as_mut_ptr()) != 0 {
            return 0.0;
        }
        let child = fork();
        if child == 0 {
            let speed = timing().to_bits().to_ne_bytes();
            write(fds[1], speed.as_ptr().cast(), speed.len());
            _exit(0);
        }
        close(fds[1]);
        let got = if child > 0 {
            read(fds[0], bits.as_mut_ptr().cast(), bits.len())
        } else {
            0
        };
        close(fds[0]);
        if child > 0 {
            waitpid(child, std::ptr::null_mut(), 0);
        }
        got
    };
    if got == 8 {
        f64::from_bits(u64::from_ne_bytes(bits))
    } else {
        0.0
    }
}

/// The Rust decoder alone on one article, in MB/s, with the input and the output each at
/// the start of a huge page, and the megabytes of huge pages that this process then has.
/// `shift` moves the input that far into its huge page. With `huge` false, the same two
/// addresses get small pages: that timing shows what the addresses and this code path do
/// without huge pages.
///
/// The kernel gives a huge page only when it has one free, so the caller must read the
/// second number: below 4, one of the two buffers is on small pages.
fn huge_speed(wire: &[u8], shift: usize, huge: bool) -> (f64, usize) {
    // MADV_HUGEPAGE and MADV_NOHUGEPAGE.
    let advice: c_int = if huge { 14 } else { 15 };
    // Untouched zero pages, three huge pages long: one whole huge page is inside.
    let mut input = vec![0u8; 3 * HUGE];
    let start = input.as_ptr().align_offset(HUGE);
    // SAFETY: the 2 MiB after `start` are inside `input`. The advice changes no content.
    unsafe { madvise(input.as_mut_ptr().add(start).cast(), HUGE, advice) };
    let input = &mut input[start + shift..start + shift + wire.len()];
    input.copy_from_slice(wire);
    let mut out = Vec::<u8>::with_capacity(3 * HUGE);
    let keep = out.as_ptr().align_offset(HUGE);
    out.resize(keep, 0);
    // SAFETY: the 2 MiB after `keep` are inside the capacity of `out` and not yet in use.
    unsafe { madvise(out.as_mut_ptr().add(keep).cast(), HUGE, advice) };
    let megabytes = f64::from(u32::try_from(ARTICLE * PROBE_TIMING).expect("below 4 GB")) / 1e6;
    let speed = median_speed(|| {
        let started = Instant::now();
        for _ in 0..PROBE_TIMING {
            // As `body`, but the output starts at `keep`.
            out.truncate(keep);
            let mut state = DecoderState::default();
            let (mut from, mut to) = (0, (128 * 1024).min(input.len()));
            while from < to {
                let (used, end) =
                    rust::decode_incremental(black_box(&input[from..to]), &mut out, &mut state);
                from += used;
                if end != DecodeEnd::None {
                    break;
                }
                if from == to {
                    to = input.len().min(to + 128 * 1024);
                }
            }
        }
        black_box(&out);
        megabytes / started.elapsed().as_secs_f64()
    });
    assert!(out.len() == keep + ARTICLE, "probe: wrong output length");
    let rollup = std::fs::read_to_string("/proc/self/smaps_rollup").unwrap_or_default();
    let huge = rollup
        .lines()
        .find_map(|line| line.strip_prefix("AnonHugePages:"))
        .and_then(|rest| rest.split_whitespace().next()?.parse::<usize>().ok());
    (speed, huge.unwrap_or(0) / 1024)
}

/// `timing` with the stack pointer `shift` bytes lower than a plain call has it. `shift` is
/// a multiple of 16, as the calling convention needs.
///
/// Linux starts each process with its stack at a random multiple of 16 bytes. So the local
/// variables of a kernel are at another place in their 64-byte cache line in each process,
/// and a 32-byte variable can then cross the end of a line. This step moves them on purpose.
#[cfg(target_arch = "x86_64")]
fn on_lower_stack(shift: usize, timing: &mut dyn FnMut() -> f64) -> f64 {
    type Slot<'a> = (&'a mut dyn FnMut() -> f64, f64);
    extern "C" fn run(slot: *mut c_void) {
        // SAFETY: `on_lower_stack` passes a pointer to its own `Slot`, which lives until
        // this function returns.
        let slot = unsafe { &mut *slot.cast::<Slot>() };
        slot.1 = (slot.0)();
    }
    let mut slot: Slot = (timing, 0.0);
    // SAFETY: the block lowers the stack pointer, calls `run` by the C convention and puts
    // the stack pointer back. `r12` keeps its value across a C call. The block is not
    // `nostack`, so the compiler keeps nothing below the stack pointer.
    unsafe {
        core::arch::asm!(
            "sub rsp, r12",
            "call {run}",
            "add rsp, r12",
            run = sym run,
            in("rdi") &raw mut slot,
            in("r12") shift,
            clobber_abi("C"),
        );
    }
    slot.1
}

/// Other CPUs do not run the probe.
#[cfg(not(target_arch = "x86_64"))]
fn on_lower_stack(_shift: usize, timing: &mut dyn FnMut() -> f64) -> f64 {
    timing()
}

/// One probe process. Prints its speeds on one line.
///
/// First the six of the earlier probes, each with new buffers: the article at each of
/// `OFFSETS`, twice the escape rate, every byte escaped.
///
/// Then one article with two buffers that stay: once, and once more after each of `STEPS`.
/// A step that changes the speed level shows what selects the level.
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

    let wire = &article[0].1;
    let mut input = wire.clone();
    let mut out = Vec::with_capacity(ARTICLE + DECODE_SLACK);
    speeds.push(fixed_speed(&input, &mut out));
    assert!(out == article[0].0, "probe: wrong output");
    // "nothing"
    speeds.push(fixed_speed(&input, &mut out));
    // "new output pages"
    // SAFETY: the capacity of `out` is one block, and the next timing writes it again.
    unsafe { drop_pages(out.as_mut_ptr(), out.capacity()) };
    speeds.push(fixed_speed(&input, &mut out));
    // "new input pages"
    // SAFETY: `input` is one block, and the next line fills it again.
    unsafe { drop_pages(input.as_mut_ptr(), input.len()) };
    input.copy_from_slice(wire);
    speeds.push(fixed_speed(&input, &mut out));
    // "other page faults": 2048 new pages that the decoder never uses.
    drop(black_box(vec![1u8; 8 << 20]));
    speeds.push(fixed_speed(&input, &mut out));
    // "sleep". The CPU clock can fall while the process sleeps, so one timing is not
    // counted.
    std::thread::sleep(std::time::Duration::from_millis(100));
    fixed_speed(&input, &mut out);
    speeds.push(fixed_speed(&input, &mut out));
    // "fork (child)": the child reads the input pages of this process and writes to its
    // own copies of the output pages.
    speeds.push(forked_speed(|| fixed_speed(&input, &mut out)));
    // "fork (parent)"
    speeds.push(fixed_speed(&input, &mut out));
    // The three stack steps: the same buffers and the same code, only the stack moves.
    for shift in [16, 32, 48] {
        speeds.push(on_lower_stack(shift, &mut || fixed_speed(&input, &mut out)));
    }
    // "buffers at 2 MiB, small pages", "huge pages", "huge pages, input moved by 2048",
    // then the megabytes of huge pages that this process had during "huge pages".
    speeds.push(huge_speed(wire, 0, false).0);
    let (speed, megabytes) = huge_speed(wire, 0, true);
    speeds.push(speed);
    speeds.push(huge_speed(wire, 2048, true).0);
    speeds.push(f64::from(u32::try_from(megabytes).expect("below 4 GB")));
    speeds.extend(
        MORE_OFFSETS
            .iter()
            .map(|&offset| probe_speed(&article, offset)),
    );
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
/// Each process is pinned to one of the first four CPUs in turn, with `taskset`. When the
/// container may not do that, no process is pinned and the output says so. The timings of
/// every process are printed after the table, with its CPU.
///
/// Exits with 1 when a probe process failed.
fn probe() {
    use std::process::Command;
    let exe = std::env::current_exe().expect("the path of this benchmark");
    let cpus = std::thread::available_parallelism()
        .map_or(1, usize::from)
        .min(4);
    let pinned = (0..cpus).all(|cpu| {
        let pin = Command::new("taskset")
            .args(["-c", &cpu.to_string(), "true"])
            .output();
        pin.is_ok_and(|output| output.status.success())
    });
    println!(
        "Rust only, {PROBES} new processes per kernel. MB/s as: lowest to highest (processes)."
    );
    if pinned {
        println!(
            "Each process is pinned to one CPU, in turn CPU 0 to {}. The levels in a row mix \
             these CPUs; the column \"CPUs with two levels\" and the raw timings do not.",
            cpus - 1
        );
    } else {
        println!(
            "NOT PINNED: this container may not choose a CPU, so a process can move between \
             CPUs. A speed difference can then come from the CPU."
        );
    }
    println!();
    println!(
        "The last column is for one article with two buffers that stay. It counts the \
         processes where the speed changed level after: {}.",
        STEPS.join(" / ")
    );
    println!();
    println!(
        "| Kernel | article, 128 KiB reads | changed with input offset / in time | twice the \
         escape rate | every byte escaped | one article, fixed buffers | CPUs with two levels \
         | level changed after |"
    );
    println!("|---|---|---|---|---|---|---|---|");
    let same_level = |a: f64, b: f64| (a - b).abs() <= SAME_LEVEL * a.min(b);
    let mut raw = Vec::new();
    let mut failures = 0;
    // `--probe product` times only the kernel that this CPU selects, and the kernels named
    // after it: the candidates to replace it.
    let named: Vec<String> = std::env::args().skip(2).collect();
    let product_only = named.first().is_some_and(|name| name == "product");
    let kernels = rust::kernels();
    let product = kernels.first().copied().unwrap_or_default();
    let wanted = |kernel: &&str| {
        !product_only || *kernel == product || named[1..].iter().any(|name| name == kernel)
    };
    for kernel in kernels.into_iter().filter(wanted) {
        let mut columns: [Vec<f64>; 4] = Default::default();
        let (mut with_offset, mut in_time) = (0, 0);
        let mut changed = [0; STEPS.len()];
        let mut fork_failed = false;
        let mut huge_processes = 0;
        // The first fixed-buffer speed of each process, by CPU.
        let mut by_cpu = vec![Vec::new(); cpus];
        for process in 0..PROBES {
            let cpu = process % cpus;
            let mut command = if pinned {
                let mut command = Command::new("taskset");
                command.args(["-c", &cpu.to_string()]).arg(&exe);
                command
            } else {
                Command::new(&exe)
            };
            let output = command
                .arg("--probe-one")
                .env("YENC_KERNEL", kernel)
                .output()
                .expect("the benchmark starts itself");
            let text = String::from_utf8_lossy(&output.stdout);
            let speeds: Vec<f64> = text
                .split_whitespace()
                .filter_map(|speed| speed.parse().ok())
                .collect();
            let before_offsets = OFFSETS.len() + 2 + 1 + STEPS.len() + 1;
            let expected = before_offsets + MORE_OFFSETS.len();
            if !output.status.success() || speeds.len() != expected {
                failures += 1;
                raw.push(format!(
                    "{kernel} FAILED ({}): {} {}",
                    output.status,
                    text.trim(),
                    String::from_utf8_lossy(&output.stderr).trim()
                ));
                continue;
            }
            let (first, shifted, far, again) = (speeds[0], speeds[1], speeds[2], speeds[3]);
            let (twice, escaped) = (speeds[4], speeds[5]);
            // The first timing with fixed buffers, then the timing after each step.
            let fixed = &speeds[6..=6 + STEPS.len()];
            let base = fixed[0];
            let huge_megabytes = speeds[before_offsets - 1];
            let cpu_name = if pinned {
                cpu.to_string()
            } else {
                "-".to_owned()
            };
            raw.push(format!("{kernel} {cpu_name} {}", text.trim()));
            if !same_level(first, again) {
                in_time += 1;
            } else if !same_level(first, shifted) || !same_level(first, far) {
                with_offset += 1;
            }
            fork_failed |= fixed[6] == 0.0;
            // Two buffers on huge pages are 4 MB. With less, the huge-page steps say nothing.
            let on_huge_pages = huge_megabytes >= 4.0;
            huge_processes += usize::from(on_huge_pages);
            for (step, count) in changed.iter_mut().enumerate() {
                let (before, after) = (fixed[BEFORE[step]], fixed[step + 1]);
                let counts = step < FIRST_HUGE_STEP || on_huge_pages;
                *count += usize::from(counts && after > 0.0 && !same_level(before, after));
            }
            by_cpu[cpu].push(base);
            columns[0].push(first);
            columns[1].push(twice);
            columns[2].push(escaped);
            columns[3].push(base);
        }
        let [article, twice, escaped, fixed] = columns.map(levels);
        // A CPU has two levels when two of its own processes differ.
        let two_levels = by_cpu.iter().filter(|speeds| {
            let lowest = speeds.iter().copied().fold(f64::INFINITY, f64::min);
            speeds.iter().any(|&speed| !same_level(lowest, speed))
        });
        let two_levels = if pinned {
            format!("{} of {cpus}", two_levels.count())
        } else {
            "not pinned".to_owned()
        };
        let mut changed: Vec<String> = changed.iter().map(usize::to_string).collect();
        if fork_failed {
            changed[5] = "no fork".to_owned();
        }
        // The huge-page steps count only the processes that got huge pages.
        for step in &mut changed[FIRST_HUGE_STEP..] {
            *step = format!("{step} of {huge_processes}");
        }
        println!(
            "| {kernel} | {article} | {with_offset} / {in_time} | {twice} | {escaped} | {fixed} \
             | {two_levels} | {} |",
            changed.join(" / ")
        );
    }
    println!();
    println!(
        "Raw probe timings, MB/s. Each line is one process: kernel, CPU, the article with the \
         input at offset 0, 16, 2048 and 0, twice the escape rate, every byte escaped, then \
         fixed buffers: first, and after each step in the order above; last, the megabytes of \
         huge pages that the process had in the huge-page steps (below 4: not on huge \
         pages); last, the article again with the input at offset {MORE_OFFSETS:?}."
    );
    println!();
    for line in raw {
        println!("{line}");
    }
    if failures > 0 {
        println!();
        println!("ERROR: {failures} probe processes failed. Their lines above say how.");
        std::process::exit(1);
    }
}

/// For the `perf` mode of the volunteer image: one article with two buffers that stay,
/// decoded the same number of times in every process. Prints the speed in MB/s. With the
/// same work in each process, an event count differs only with the speed level.
fn probe_level() {
    let corpus = payload(ARTICLE);
    let input = articles(&corpus, ARTICLE).remove(0).1;
    let mut out = Vec::with_capacity(ARTICLE + DECODE_SLACK);
    let mut speeds: Vec<f64> = (0..9).map(|_| fixed_speed(&input, &mut out)).collect();
    assert!(out == corpus, "probe: wrong output");
    speeds.sort_by(f64::total_cmp);
    println!("{:.0}", speeds[speeds.len() / 2]);
}

/// The rows with a CRC, for the CRC of the product and then for each candidate that this
/// CPU can run. A short run for one question: is a candidate as fast as rapidyenc's CRC
/// here? A row below 100% is a result, so this mode has no exit code for it.
fn crc_mode() {
    let corpus = payload(ARTICLES * ARTICLE);
    let article = &corpus[..ARTICLE];
    let parts = articles(&corpus, ARTICLE);
    // SAFETY: plain getter, called after `articles` above initialised rapidyenc.
    let crc_kernel = unsafe { rapidyenc_crc_kernel() };
    println!(
        "{} {}: rapidyenc CRC kernel {crc_kernel:#x}; Rust decode kernel {}",
        std::env::consts::OS,
        std::env::consts::ARCH,
        rust::kernel(),
    );
    let product: (&str, Crc) = ("product (crc32fast)", rust::crc32);
    for (name, crc) in std::iter::once(product).chain(rust::crc_candidates()) {
        println!();
        println!("CRC: {name}");
        println!();
        println!(
            "| Row | rapidyenc MB/s | rapidyenc again | Rust MB/s | Rust / rapidyenc | Gate |"
        );
        println!("|---|---:|---:|---:|---:|---|");
        let title = "article, decode then CRC, 128 KiB reads";
        decode_row(title, &parts, 1, 128 * 1024, Some(crc));
        crc_row("CRC-32, 128 KiB chunks", article, 128 * 1024, true, crc);
        crc_row("CRC-32, 64 KiB chunks", article, 65_536, true, crc);
        crc_row("CRC-32, 1 KiB chunks", article, 1024, false, crc);
        crc_row("CRC-32, 32-byte chunks", article, 32, false, crc);
    }
}

fn main() {
    if store_bypass_off() {
        println!("The kernel refused to turn the store bypass mitigation on.");
    }
    match std::env::args().nth(1).as_deref() {
        // For the volunteer image: the store bypass state of this process.
        Some("--store-bypass") => return println!("{}", store_bypass()),
        // For the volunteer image: the kernels to time one after the other.
        Some("--kernels") => return println!("{}", rust::kernels().join(" ")),
        Some("--probe") => return probe(),
        Some("--probe-one") => return probe_one(),
        Some("--probe-level") => return probe_level(),
        Some("--crc") => return crc_mode(),
        _ => {}
    }
    let corpus = payload(ARTICLES * ARTICLE);
    let article = &corpus[..ARTICLE];
    let parts = articles(&corpus, ARTICLE);
    // SAFETY: plain getters, called after `encode` above initialised rapidyenc.
    let (decode_kernel, crc_kernel) =
        unsafe { (rapidyenc_decode_kernel(), rapidyenc_crc_kernel()) };
    println!(
        "{} {}: rapidyenc decode kernel {decode_kernel:#x}, CRC kernel {crc_kernel:#x}; Rust decode kernel {}; store bypass: {}",
        std::env::consts::OS,
        std::env::consts::ARCH,
        rust::kernel(),
        store_bypass(),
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
        gate(title, decode_row(title, &parts, 1, read, None));
    }
    let title = "article, decode then CRC, 128 KiB reads";
    gate(
        title,
        decode_row(title, &parts, 1, 128 * 1024, Some(rust::crc32)),
    );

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
        gate(title, decode_row(title, &parts, 1, 128 * 1024, None));
    }
    let title = "4 KiB articles, each one different";
    let small = articles(&corpus[..SMALL_ARTICLES_FROM], 4096);
    gate(
        title,
        decode_row(title, &small, ARTICLE / 4096, 128 * 1024, None),
    );
    // rapidyenc's encoder escapes a leading dot; many posters do not, and NNTP stuffs it.
    let title = "every line starts with a stuffed dot";
    let stuffed = [&b".."[..], &[b'.'; 127], b"\r\n"]
        .concat()
        .repeat(ARTICLE / 128);
    let stuffed = [&stuffed[..], b"=yend\r\n.\r\n"].concat();
    let stuffed = [(&dots[..ARTICLE / 128 * 128], stuffed)];
    gate(title, decode_row(title, &stuffed, 1, 128 * 1024, None));

    // The CRC rows do not depend on the decode kernel, so a run that only compares decode
    // kernels leaves them out.
    if std::env::var_os("YENC_DECODE_ONLY").is_none() {
        for (title, chunk) in [
            ("CRC-32, 128 KiB chunks", 128 * 1024),
            ("CRC-32, 64 KiB chunks", 65_536),
        ] {
            gate(title, crc_row(title, article, chunk, true, rust::crc32));
        }
        // The per-call cost on short buffers, as archive headers are. Speed does not matter
        // there.
        let short = crc_row("CRC-32, 32-byte chunks", article, 32, false, rust::crc32);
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
        std::process::exit(TIMING_MISS);
    }
}
