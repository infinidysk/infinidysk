use std::io;
use std::time::{Duration, Instant};

use serde::Serialize;
use tokio_util::sync::CancellationToken;

use super::{SAMPLE_EVERY, now_ms};

const IDLE_FOR: Duration = Duration::from_mins(2);
/// Only call `malloc_trim(0)` when allocator overhead `(RssAnon + VmSwap) - in_use` is at
/// least 64 MB, avoiding unnecessary trims and post-trim page faults on already-clean heaps.
pub(super) const TRIM_OVERHEAD_THRESHOLD: u64 = 64_000_000;
/// Minimum interval between trims when un-trimmable overhead remains above threshold.
const TRIM_COOLDOWN: Duration = Duration::from_mins(10);

/// Outcome of one idle allocator trim, kept in recent history for support packs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub(super) struct TrimRecord {
    /// Unix milliseconds when the trim finished.
    pub(super) at: i64,
    pub(super) released: bool,
    pub(super) rss_before_bytes: Option<u64>,
    pub(super) rss_after_bytes: Option<u64>,
    pub(super) rss_drop_bytes: Option<u64>,
    pub(super) elapsed_ms: u64,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum ReleaseOutcome {
    Trimmed(TrimRecord),
    SkippedBelowThreshold,
    Aborted,
}

pub(super) async fn release(
    sampled_at: Instant,
    cancel: CancellationToken,
    min_overhead_bytes: u64,
) -> ReleaseOutcome {
    tokio::task::spawn_blocking(move || {
        release_with(
            sampled_at,
            &cancel,
            min_overhead_bytes,
            || std::fs::read_to_string("/proc/self/status"),
            || infinidysk_allocator::stats().map(|s| s.in_use_bytes),
            infinidysk_allocator::trim,
        )
    })
    .await
    .unwrap_or_else(|error| {
        tracing::warn!(reason = %error, "idle memory trim did not finish");
        ReleaseOutcome::Aborted
    })
}

fn release_with(
    sampled_at: Instant,
    cancel: &CancellationToken,
    min_overhead_bytes: u64,
    mut read_status: impl FnMut() -> io::Result<String>,
    read_in_use: impl FnOnce() -> Option<u64>,
    run_trim: impl FnOnce() -> bool,
) -> ReleaseOutcome {
    let status_before = read_status();
    if cancel.is_cancelled() || sampled_at.elapsed() >= SAMPLE_EVERY {
        return ReleaseOutcome::Aborted;
    }
    let before = status_before.as_deref().map_or_else(
        |e| Err(io::Error::new(e.kind(), e.to_string())),
        parse_rss_bytes,
    );
    if min_overhead_bytes > 0 {
        let overhead = status_before.ok().as_deref().and_then(|s| {
            let anon = super::kb_field(s, "RssAnon")?;
            let swap = super::kb_field(s, "VmSwap").unwrap_or(0);
            let in_use = read_in_use()?;
            Some(anon.saturating_add(swap).saturating_sub(in_use))
        });
        if overhead.is_none_or(|bytes| bytes < min_overhead_bytes) {
            return ReleaseOutcome::SkippedBelowThreshold;
        }
        // Recheck freshness after `mallinfo2` locks arenas, so playback or shutdown that
        // started while waiting on an arena lock does not still trigger `malloc_trim(0)`.
        if cancel.is_cancelled() || sampled_at.elapsed() >= SAMPLE_EVERY {
            return ReleaseOutcome::Aborted;
        }
    }
    let start = Instant::now();
    let released = run_trim();
    let elapsed_ms = super::ms(start.elapsed());
    let after = read_status().and_then(|s| parse_rss_bytes(&s));
    let rss_before_bytes = before.as_ref().ok().copied();
    let rss_after_bytes = after.as_ref().ok().copied();
    let rss_drop_bytes = rss_before_bytes
        .zip(rss_after_bytes)
        .map(|(b, a)| b.saturating_sub(a));
    log_trim(released, elapsed_ms, before, after);
    ReleaseOutcome::Trimmed(TrimRecord {
        at: now_ms(),
        released,
        rss_before_bytes,
        rss_after_bytes,
        rss_drop_bytes,
        elapsed_ms,
    })
}

fn parse_rss_bytes(status: &str) -> io::Result<u64> {
    super::kb_field(status, "VmRSS")
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing or invalid VmRSS"))
}

/// Routine, so `debug`: a trim runs every few minutes on an idle server, and support packs keep the recent ones.
/// A failed read stays at `info`: the kept trim only lacks its sizes then, and nothing else tells why.
fn log_trim(released: bool, elapsed_ms: u64, before: io::Result<u64>, after: io::Result<u64>) {
    #[allow(clippy::cast_precision_loss)]
    // A process's RSS is below the exact integer limit of f64.
    let mb = |bytes: u64| bytes as f64 / 1_000_000.0;
    match (before, after) {
        (Ok(before), Ok(after)) => tracing::debug!(
            released,
            rss_drop_mb = mb(before.saturating_sub(after)),
            rss_before_mb = mb(before),
            rss_after_mb = mb(after),
            elapsed_ms,
            "idle memory trim"
        ),
        (Err(error), _) | (_, Err(error)) => {
            tracing::info!(released, elapsed_ms, rss_error = %error, "idle memory trim");
        }
    }
}

#[derive(Default)]
enum Phase {
    #[default]
    Disarmed,
    AfterWork,
    Quiet {
        since: Instant,
        last: Instant,
    },
}

#[derive(Default)]
pub(super) struct IdleTrim {
    phase: Phase,
    last_trim: Option<Instant>,
}

impl IdleTrim {
    pub(super) fn mark_trimmed(&mut self, now: Instant) {
        self.phase = Phase::Disarmed;
        self.last_trim = Some(now);
    }

    pub(super) fn rearm(&mut self) {
        self.phase = Phase::AfterWork;
    }

    fn cooldown_elapsed(&self, now: Instant) -> bool {
        self.last_trim
            .is_none_or(|prev| now.saturating_duration_since(prev) >= TRIM_COOLDOWN)
    }

    pub(super) fn sample(&mut self, now: Instant, busy: bool, overhead_high: bool) -> bool {
        self.phase = match self.phase {
            _ if busy => Phase::AfterWork,
            Phase::Disarmed if overhead_high && self.cooldown_elapsed(now) => Phase::Quiet {
                since: now,
                last: now,
            },
            Phase::Disarmed => Phase::Disarmed,
            Phase::Quiet { since, last } if now - last <= SAMPLE_EVERY * 2 => {
                // The cooldown holds every path, not only high-overhead arming: a short
                // busy period after a trim keeps the quiet start and waits it out.
                if now - since >= IDLE_FOR && self.cooldown_elapsed(now) {
                    self.phase = Phase::Disarmed;
                    return true;
                }
                Phase::Quiet { since, last: now }
            }
            Phase::AfterWork | Phase::Quiet { .. } => Phase::Quiet {
                since: now,
                last: now,
            },
        };
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_trim_event_reports_observed_rss_drop_or_read_error() {
        use crate::logs::{Capture, LOGS, Level};
        use tracing_subscriber::layer::SubscriberExt as _;

        let subscriber = tracing_subscriber::registry().with(Capture::MEMORY);
        tracing::subscriber::with_default(subscriber, || {
            let _span = tracing::info_span!("test", task = "trim-rss-test").entered();
            log_trim(true, 21, Ok(12_000_000), Ok(9_500_000));
            log_trim(true, 14, Ok(9_500_000), Ok(10_000_000));
            log_trim(
                false,
                11,
                Ok(10_000_000),
                Err(io::Error::other("unavailable")),
            );
        });
        // The Logs page shows `info` by default, where the routine rows would crowd out the rest.
        let shown = LOGS.snapshot(Level::Info, Some("trim-rss-test"));
        assert_eq!(shown.len(), 1);
        assert_eq!(
            shown[0].fields,
            "released=false elapsed_ms=11 rss_error=unavailable"
        );
        let entries = LOGS.snapshot(Level::Debug, Some("trim-rss-test"));
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].message, "idle memory trim");
        assert_eq!(
            entries[0].fields,
            "released=true rss_drop_mb=2.5 rss_before_mb=12.0 rss_after_mb=9.5 elapsed_ms=21"
        );
        assert!(entries[1].fields.contains("rss_drop_mb=0.0 "));
        assert_eq!(
            entries[2].fields,
            "released=false elapsed_ms=11 rss_error=unavailable"
        );
    }

    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    #[tokio::test]
    async fn idle_trim_calls_glibc_only_for_a_fresh_non_cancelled_sample() {
        let cancel = CancellationToken::new();
        let stale = Instant::now()
            .checked_sub(SAMPLE_EVERY)
            .expect("past sample");
        assert_eq!(
            release(stale, cancel.clone(), 0).await,
            ReleaseOutcome::Aborted
        );
        assert!(matches!(
            release(Instant::now(), cancel.clone(), 0).await,
            ReleaseOutcome::Trimmed(_)
        ));
        assert_eq!(
            release(Instant::now(), cancel.clone(), u64::MAX).await,
            ReleaseOutcome::SkippedBelowThreshold
        );
        cancel.cancel();
        assert_eq!(
            release(Instant::now(), cancel, 0).await,
            ReleaseOutcome::Aborted
        );
    }

    fn quiet(timer: &mut IdleTrim, start: Instant, seconds: u32, overhead_high: bool) -> Vec<u32> {
        (0..=seconds)
            .step_by(2)
            .filter(|&offset| {
                timer.sample(
                    start + Duration::from_secs(u64::from(offset)),
                    false,
                    overhead_high,
                )
            })
            .collect()
    }

    #[test]
    fn idle_trim_only_once_after_each_busy_period() {
        let mut timer = IdleTrim::default();
        let start = Instant::now();
        assert_eq!(quiet(&mut timer, start, 240, false), [0_u32; 0]);
        for offset in [242, 486] {
            let busy = start + Duration::from_secs(offset);
            assert!(!timer.sample(busy, true, false));
            assert_eq!(quiet(&mut timer, busy + SAMPLE_EVERY, 240, false), [120]);
        }
    }

    #[test]
    fn idle_trim_restarts_after_activity_or_missing_samples() {
        let mut timer = IdleTrim::default();
        let start = Instant::now();
        assert!(!timer.sample(start, true, false));
        assert_eq!(
            quiet(&mut timer, start + SAMPLE_EVERY, 118, false),
            [0_u32; 0]
        );
        assert!(!timer.sample(start + Duration::from_secs(122), true, false));
        assert_eq!(
            quiet(&mut timer, start + Duration::from_secs(124), 118, false),
            [0_u32; 0]
        );
        assert_eq!(
            quiet(&mut timer, start + Duration::from_secs(250), 126, false),
            [120]
        );
    }

    #[test]
    fn idle_trim_arms_on_high_overhead_and_respects_cooldown() {
        let mut timer = IdleTrim::default();
        let start = Instant::now();
        // High allocator overhead arms trimming even without playback activity.
        assert_eq!(quiet(&mut timer, start, 120, true), [120]);
        let trimmed_at = start + Duration::from_secs(120);
        timer.mark_trimmed(trimmed_at);
        // Persistent overhead does not re-trigger during the 10-minute cooldown.
        assert_eq!(
            quiet(&mut timer, trimmed_at + SAMPLE_EVERY, 540, true),
            [0_u32; 0]
        );
        // Once cooldown passes, persistent high overhead arms one more quiet window.
        let after_cooldown = trimmed_at + TRIM_COOLDOWN;
        assert_eq!(quiet(&mut timer, after_cooldown, 120, true), [120]);
    }

    #[test]
    fn idle_trim_after_work_waits_for_cooldown() {
        let mut timer = IdleTrim::default();
        let start = Instant::now();
        timer.mark_trimmed(start);
        assert!(!timer.sample(start + SAMPLE_EVERY, true, false));
        // Quiet for 2 minutes, but the trim at `start` is under 10 minutes old.
        let quiet_from = start + SAMPLE_EVERY * 2;
        let due = quiet(&mut timer, quiet_from, 600, false);
        // The quiet window kept its start, so the trim is due as soon as the cooldown ends.
        let cooldown_left = TRIM_COOLDOWN
            .checked_sub(quiet_from - start)
            .expect("the cooldown is longer than two samples");
        assert_eq!(
            due,
            [u32::try_from(cooldown_left.as_secs()).expect("under 10 minutes")]
        );
    }

    #[test]
    fn release_aborts_if_cancelled_while_reading_allocator_stats() {
        let cancel = CancellationToken::new();
        let mut trimmed = false;
        let outcome = release_with(
            Instant::now(),
            &cancel,
            TRIM_OVERHEAD_THRESHOLD,
            || Ok("VmRSS:\t  200000 kB\nRssAnon:\t  180000 kB\nVmSwap:\t       0 kB\n".to_owned()),
            || {
                cancel.cancel();
                Some(10_000_000)
            },
            || {
                trimmed = true;
                true
            },
        );
        assert_eq!(outcome, ReleaseOutcome::Aborted);
        assert!(
            !trimmed,
            "trim must not run after cancellation during stats"
        );
    }
}
