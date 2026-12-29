//! Holes filled in one file, shared by every reader of it, and when to stop filling.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::num::NonZeroU32;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use infinidysk_core::media::{self, Exceeded};
use tokio::time::Instant;

/// Fills in a row that fail the read in a file without a damage budget.
const MAX_IN_A_ROW: usize = 2;
/// Fills further apart than this are not in a row, so ranges reopened by a player count
/// together while one seeking around does not.
const IN_A_ROW_WINDOW: Duration = Duration::from_secs(30);
/// Holes found by playback are forgotten after this long without a fill or good read.
const EXPIRY: Duration = Duration::from_mins(5);
/// One fill or alignment warning per file this often.
const LOG_EVERY: Duration = Duration::from_secs(60);
/// Segments that fit nowhere before a file's untrusted layout stops being checked: past
/// this the layout is the likelier culprit, and each check costs a provider sweep.
const PAUSE_AFTER: usize = 3;
/// Cover long postings without letting a malformed listing grow this set unbounded.
const MAX_PART_SEARCHES: usize = 65_536;

#[derive(Debug, Default)]
pub struct Gaps {
    epoch: AtomicU64,
    state: Mutex<State>,
}

#[derive(Debug, Default)]
struct State {
    /// Holes recorded in the file's metadata.
    known: BTreeSet<usize>,
    /// Holes playback found that the metadata did not record when opened.
    found: BTreeSet<usize>,
    /// Recorded holes playback filled, counted even when a repair may still fill them.
    filled: BTreeSet<usize>,
    /// Recorded holes served by a repair or provider for this read version.
    served: BTreeSet<usize>,
    /// Segments no provider has a copy of that fits the untrusted layout.
    unresolved: BTreeSet<usize>,
    /// A bounded search can miss a matching part posted at another offset.
    parts: BTreeMap<usize, (bool, NonZeroU32)>,
    part_warning: Option<Instant>,
    /// Damage is capped as health caps a `degraded` file.
    budget: bool,
    in_a_row: Vec<Instant>,
    last_event: Option<Instant>,
    logged: Option<Instant>,
    suppressed: u64,
}

impl Gaps {
    /// Takes the file's recorded holes (flat segment indices) as of this open; `budget`
    /// when the file may play with damage up to health's caps.
    pub fn refresh(&self, mut known: BTreeSet<usize>, budget: bool) {
        let mut state = self.lock();
        state.expire();
        known.retain(|i| !state.served.contains(i));
        let State { found, filled, .. } = &mut *state;
        filled.extend(found.intersection(&known));
        filled.retain(|i| known.contains(i));
        found.retain(|i| !known.contains(i));
        state.known = known;
        state.budget = budget;
    }

    /// A completed pin has recovered the holes discovered by playback.
    pub fn clear_playback_gaps(&self) {
        let mut state = self.lock();
        state.clear_playback_gaps();
        self.epoch.fetch_add(1, Ordering::Release);
        drop(state);
    }

    pub(crate) fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::Acquire)
    }

    /// Nothing happened for so long that the state may be dropped.
    pub fn stale(&self) -> bool {
        let state = self.lock();
        state.served.is_empty() && state.last_event.is_none_or(|at| at.elapsed() >= EXPIRY)
    }

    /// A hole providers need not be asked about again.
    pub(crate) fn is_hole(&self, index: usize) -> bool {
        let state = self.lock();
        state.known.contains(&index) || state.found.contains(&index)
    }

    pub(crate) fn found(&self, index: usize, epoch: u64) -> bool {
        let mut state = self.lock();
        if self.epoch() != epoch {
            return false;
        }
        state.expire();
        state.found.insert(index);
        state.last_event = Some(Instant::now());
        true
    }

    pub(crate) fn repaired(&self, index: usize) {
        self.served(index);
    }

    /// A provider served this hole, so later reads ask providers again.
    pub(crate) fn served(&self, index: usize) {
        let mut state = self.lock();
        if state.known.contains(&index) || state.found.contains(&index) {
            state.served.insert(index);
        }
        state.known.remove(&index);
        state.found.remove(&index);
        state.filled.remove(&index);
    }

    pub(crate) fn searched_part(&self, index: usize, bounded: bool) -> Option<NonZeroU32> {
        let mut state = self.lock();
        state.expire();
        state
            .parts
            .get(&index)
            .and_then(|&(checked, part)| (checked == bounded).then_some(part))
    }

    /// Record a completed search and throttle its warning separately from damage.
    pub(crate) fn remember_part(
        &self,
        index: usize,
        bounded: bool,
        part: NonZeroU32,
        epoch: u64,
    ) -> bool {
        let mut state = self.lock();
        state.expire();
        if self.epoch() != epoch {
            return false;
        }
        let now = Instant::now();
        if state.parts.len() < MAX_PART_SEARCHES || state.parts.contains_key(&index) {
            state.parts.insert(index, (bounded, part));
            state.last_event = Some(now);
        }
        if state
            .part_warning
            .is_some_and(|at| now.duration_since(at) < LOG_EVERY)
        {
            return false;
        }
        state.part_warning = Some(now);
        true
    }

    /// Whether a read of segment `index` still checks where its copy is posted against
    /// the file's untrusted layout.
    pub(crate) fn validates(&self, index: usize) -> bool {
        let mut state = self.lock();
        state.expire();
        state.unresolved.len() < PAUSE_AFTER && !state.unresolved.contains(&index)
    }

    /// No provider has a copy of segment `index` that fits the untrusted layout; `true`
    /// when this stops the file's checks.
    pub(crate) fn unresolved(&self, index: usize) -> bool {
        let mut state = self.lock();
        state.expire();
        let before = state.unresolved.len();
        state.unresolved.insert(index);
        state.last_event = Some(Instant::now());
        before < PAUSE_AFTER && state.unresolved.len() == PAUSE_AFTER
    }

    /// The reader moved onto a good segment.
    pub(crate) fn good(&self) {
        let mut state = self.lock();
        state.in_a_row.clear();
        state.last_event = Some(Instant::now());
    }

    /// The reader moved onto the filled segment `index` of a file with segment `sizes`;
    /// fails once the file has more damage than playback should paper over. Recorded
    /// holes that `may_repair` are not counted until playback fills them.
    /// Returns false if a pin recovered the segment while this fill was queued.
    pub(crate) fn filled(
        &self,
        epoch: u64,
        index: usize,
        sizes: impl FnOnce() -> Vec<u64>,
        may_repair: impl Fn(usize) -> bool,
    ) -> io::Result<bool> {
        let mut state = self.lock();
        if self.epoch() != epoch {
            return Ok(false);
        }
        state.expire();
        let now = Instant::now();
        state.found.insert(index);
        state.last_event = Some(now);
        state
            .in_a_row
            .retain(|&at| now.duration_since(at) < IN_A_ROW_WINDOW);
        state.in_a_row.push(now);
        let limit = if state.budget {
            media::MAX_RUN
        } else {
            MAX_IN_A_ROW
        };
        let fills = state.in_a_row.len();
        if fills > limit {
            return Err(io::Error::other(format!(
                "{fills} unavailable segments in a row"
            )));
        }
        if state.budget {
            let (found, filled) = (&state.found, &state.filled);
            let damaged: Vec<usize> = state
                .known
                .iter()
                .filter(|&&i| found.contains(&i) || filled.contains(&i) || !may_repair(i))
                .chain(found)
                .copied()
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            drop(state);
            if let Err(exceeded) = media::within_caps(&damaged, &sizes()) {
                let reason = match exceeded {
                    Exceeded::First => "the first segment is unavailable".to_owned(),
                    Exceeded::Run(run) => format!("{run} unavailable segments in a row"),
                    Exceeded::Count => format!("{} segments unavailable", damaged.len()),
                    Exceeded::Bytes => "more than 2 % of the file is unavailable".to_owned(),
                };
                return Err(io::Error::other(reason));
            }
        }
        Ok(true)
    }

    /// Whether to warn about this file now, and how many warnings were held back before it.
    pub(crate) fn log(&self) -> Option<u64> {
        let mut state = self.lock();
        let now = Instant::now();
        if state
            .logged
            .is_some_and(|at| now.duration_since(at) < LOG_EVERY)
        {
            state.suppressed += 1;
            return None;
        }
        state.logged = Some(now);
        Some(std::mem::take(&mut state.suppressed))
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl State {
    fn expire(&mut self) {
        if self.last_event.is_some_and(|at| at.elapsed() >= EXPIRY) {
            self.clear_playback_gaps();
        }
    }

    fn clear_playback_gaps(&mut self) {
        self.found.clear();
        self.filled.clear();
        self.unresolved.clear();
        self.parts.clear();
        self.in_a_row.clear();
        self.last_event = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIZES: fn() -> Vec<u64> = || vec![10; 10_000];

    #[test]
    fn reopening_does_not_restore_a_provider_served_hole() {
        let gaps = Gaps::default();
        gaps.refresh([5].into(), false);
        gaps.served(5);
        assert!(!gaps.stale());
        gaps.refresh([5].into(), false);
        assert!(!gaps.is_hole(5));
    }

    #[tokio::test(start_paused = true)]
    async fn fails_fills_in_a_row_until_a_good_read_or_expiry() {
        let gaps = Gaps::default();
        gaps.refresh(BTreeSet::new(), false);
        assert!(gaps.filled(0, 5, SIZES, |_| false).is_ok());
        assert!(gaps.filled(0, 9, SIZES, |_| false).is_ok());
        gaps.good();
        assert!(gaps.filled(0, 20, SIZES, |_| false).is_ok());
        assert!(gaps.filled(0, 21, SIZES, |_| false).is_ok());
        assert!(
            gaps.filled(0, 22, SIZES, |_| false).is_err(),
            "third in a row"
        );
        assert!(gaps.is_hole(22));

        tokio::time::advance(IN_A_ROW_WINDOW).await;
        assert!(
            gaps.filled(0, 23, SIZES, |_| false).is_ok(),
            "older fills left the run"
        );
        tokio::time::advance(EXPIRY).await;
        assert!(gaps.stale());
        gaps.refresh(BTreeSet::new(), false);
        assert!(!gaps.is_hole(22), "found holes expire");
    }

    #[tokio::test(start_paused = true)]
    async fn stops_checking_a_layout_that_fits_nowhere_until_expiry() {
        let gaps = Gaps::default();
        assert!(gaps.validates(4));
        assert!(!gaps.unresolved(4));
        assert!(
            !gaps.validates(4),
            "a segment that fit nowhere is asked once"
        );
        assert!(gaps.validates(5));
        assert!(!gaps.unresolved(5));
        assert!(gaps.unresolved(9), "the third pauses the file");
        assert!(!gaps.validates(20));
        assert!(!gaps.unresolved(21), "pausing is reported once");

        tokio::time::advance(EXPIRY).await;
        assert!(gaps.validates(4), "checks resume once the file is idle");
    }

    #[tokio::test(start_paused = true)]
    async fn caps_damage_like_health_when_budgeted() {
        let gaps = Gaps::default();
        gaps.refresh((1..=63).map(|i| i * 10).collect(), true);
        assert!(
            gaps.filled(0, 700, SIZES, |_| false).is_ok(),
            "64 holes are within the cap"
        );
        gaps.good();
        assert!(gaps.filled(0, 710, SIZES, |_| false).is_err(), "65 are not");

        gaps.refresh(BTreeSet::new(), true);
        assert!(
            gaps.filled(0, 0, SIZES, |_| false).is_err(),
            "the first segment"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn repairable_holes_count_only_once_playback_fills_them() {
        // 100 equal segments: three holes are 3 %, over the 2 % byte cap.
        let sizes = || vec![10; 100];
        let gaps = Gaps::default();
        gaps.refresh([5, 50, 70].into(), true);
        let repairable = |i| i == 50 || i == 70;
        assert!(gaps.filled(0, 5, sizes, repairable).is_ok());
        gaps.good();
        assert!(gaps.filled(0, 50, sizes, repairable).is_ok());
        gaps.good();
        assert!(
            gaps.filled(0, 70, sizes, repairable).is_err(),
            "repairs that are not there count once filled"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_found_hole_metadata_records_and_then_clears_is_asked_about_again() {
        let gaps = Gaps::default();
        gaps.refresh(BTreeSet::new(), false);
        assert!(gaps.filled(0, 5, SIZES, |_| false).is_ok());
        gaps.refresh([5].into(), false);
        assert!(gaps.is_hole(5));
        gaps.refresh(BTreeSet::new(), false);
        assert!(
            !gaps.is_hole(5),
            "providers are asked once health clears it"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_filled_repairable_hole_stays_counted_once_metadata_records_it() {
        let sizes = || vec![10; 100];
        let gaps = Gaps::default();
        gaps.refresh(BTreeSet::new(), true);
        assert!(gaps.filled(0, 50, sizes, |_| true).is_ok());
        gaps.good();
        gaps.refresh([50, 70].into(), true);
        assert!(gaps.filled(0, 5, sizes, |_| true).is_ok());
        gaps.good();
        assert!(
            gaps.filled(0, 70, sizes, |_| true).is_err(),
            "the hole filled before the refresh still counts"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_same_version_refresh_keeps_repaired_holes_out() {
        let sizes = || vec![10; 100];
        let gaps = Gaps::default();
        gaps.refresh([0, 50].into(), true);
        gaps.repaired(0);
        // A second open of the same revision still reads both holes from metadata.
        gaps.refresh([0, 50].into(), true);
        assert!(!gaps.is_hole(0));
        assert!(gaps.filled(0, 50, sizes, |_| false).is_ok());
    }
}
