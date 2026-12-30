//! One optional race ahead of the reader. No scan runs while the reader is idle.
use std::io;
use std::pin::Pin;
use std::sync::{Arc, PoisonError};
use std::task::{Context, Poll};
use std::time::Duration;

use futures_util::FutureExt;
use infinidysk_core::trace::{Event, Rescue};
use infinidysk_core::wait::{Stage, Wait, WaitView};
use infinidysk_nntp::{Body, Demand, Expect, RepairKey};
use tokio::task::JoinHandle;
use tokio::time::Instant;

use super::disk::Replacement;
use super::{Fetched, HEDGE_RECHECK, Held, SegmentReader, segment_id};

const SILENCE: Duration = Duration::from_millis(1500);

/// Comparison modes for the paced loopback benchmark.
#[cfg(feature = "bench")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ReadAheadHedge {
    Off,
    Observe,
    #[default]
    On,
}

#[derive(Default)]
pub(super) struct Early {
    #[cfg(feature = "bench")]
    mode: ReadAheadHedge,
    pub(super) last: Option<usize>,
    checked_at: Option<Instant>,
    active: Option<Race>,
}

#[derive(Default)]
pub(super) struct Search {
    pub(super) expect: Option<Expect>,
    pub(super) fallback: Option<Box<Backup>>,
    // Settlement and cancellation take the last backup under this same lock.
    pub(super) closed: bool,
}

pub(super) struct Backup {
    pub(super) copy: (Body, Option<Held>),
    // The primary may have relaxed its bounds since the hedge started.
    pub(super) expect: Option<Expect>,
    // A demand reply can enter the cache before the reader polls it.
    pub(super) published: bool,
}

struct Race {
    target: usize,
    // Each fetch owns a distinct Wait, even after seeking back to the same index.
    generation: Arc<Wait>,
    expect: Option<Expect>,
    task: JoinHandle<Result<(), Rescue>>,
}

impl Drop for Race {
    fn drop(&mut self) {
        self.task.abort();
    }
}

pub(super) struct Completed {
    pub(super) fetched: Fetched,
    /// Whether bytes came from a provider transfer (including early rescue), not a cache hit.
    pub(super) from_provider: bool,
    /// Only a successful direct primary can set the delay or justify another hedge.
    pub(super) provider: Option<(Instant, Duration)>,
}

impl Completed {
    pub(super) fn primary(fetched: Fetched, started: Instant, from_provider: bool) -> Self {
        let provider = (from_provider && !fetched.2).then(|| {
            let at = Instant::now();
            (at, at.duration_since(started))
        });
        Self {
            fetched,
            from_provider,
            provider,
        }
    }
}

type ResultOfFetch = io::Result<Completed>;

/// Looking ahead can collect a finished task before demand. Preserve the result,
/// including its budget and any error, for exactly one consumer.
pub(super) enum FetchTask {
    Running(JoinHandle<ResultOfFetch>),
    Ready(Box<ResultOfFetch>),
    Taken,
}

impl FetchTask {
    pub(super) fn is_finished(&self) -> bool {
        match self {
            Self::Running(task) => task.is_finished(),
            _ => true,
        }
    }

    pub(super) fn abort(&self) {
        if let Self::Running(task) = self {
            task.abort();
        }
    }

    pub(super) fn poll(&mut self, cx: &mut Context<'_>) -> Poll<ResultOfFetch> {
        if let Self::Running(task) = self {
            let result = std::task::ready!(Pin::new(task).poll(cx));
            *self = Self::Taken;
            return Poll::Ready(result.unwrap_or_else(|e| Err(io::Error::other(e))));
        }
        let Self::Ready(result) = std::mem::replace(self, Self::Taken) else {
            unreachable!("a settled fetch is removed or its failure is retained");
        };
        Poll::Ready(*result)
    }

    pub(super) fn take_ready(&mut self) -> Option<ResultOfFetch> {
        if matches!(self, Self::Taken) {
            return None;
        }
        let mut cx = Context::from_waker(std::task::Waker::noop());
        match self.poll(&mut cx) {
            Poll::Ready(result) => Some(result),
            Poll::Pending => None,
        }
    }

    fn completed(&mut self) -> Option<&ResultOfFetch> {
        if let Self::Running(task) = self
            && task.is_finished()
        {
            let result = self.take_ready()?;
            *self = Self::Ready(Box::new(result));
        }
        match self {
            Self::Ready(result) => Some(result),
            _ => None,
        }
    }
}

struct Candidate {
    slot: usize,
    provider: u16,
    connection: u32,
    later: usize,
    later_connection: u32,
    view: WaitView,
    threshold: Duration,
}

fn ms(d: Duration) -> u32 {
    u32::try_from(d.as_millis()).unwrap_or(u32::MAX)
}

fn silent(view: WaitView, threshold: Duration) -> bool {
    matches!(view.stage, Stage::Reply | Stage::Transfer)
        && !view.pacing
        && !view.joined
        && view.quiet >= threshold
}

impl SegmentReader {
    /// Selects a control for the paced benchmark.
    #[cfg(feature = "bench")]
    #[must_use]
    pub const fn with_read_ahead_hedge(mut self, mode: ReadAheadHedge) -> Self {
        self.early.mode = mode;
        self
    }

    pub(super) fn has_ready_lead(&mut self, index: usize, held: usize) -> bool {
        // Keep two successors scheduled and 2 MB of complete successors.
        // One large article can cover that while the next is still fetching.
        // Require half the charged bytes ready from the current position too.
        // A fast reader with most of its window in flight needs the full tail.
        let first = self.head.max(index + 1);
        let last = self
            .layout
            .start(first)
            .saturating_add(2_000_000 - 1)
            .max(self.pos.saturating_add((held as u64).saturating_sub(1) / 2));
        if self.next < first + 2
            || last >= self.layout.start(self.next)
            || self
                .current
                .as_ref()
                .is_some_and(|(current, _)| current.filler_epoch.is_some())
        {
            return false;
        }
        // Avoid collecting a long prefix when its last fetch is still running.
        let through = self.layout.locate(last) - self.head;
        if self
            .pending
            .get(through)
            .is_none_or(|f| !f.task.is_finished())
        {
            return false;
        }
        self.pending.iter_mut().take(through + 1).all(|f| {
            f.failed.is_none()
                && !f.waited
                && f.task
                    .completed()
                    .is_some_and(|r| r.as_ref().is_ok_and(|c| !c.fetched.2))
        })
    }

    fn candidate(&mut self, index: usize, now: Instant) -> Option<Candidate> {
        // The head advances on whole-body handoff, but stays put during partial reads.
        let first = (index + 1).checked_sub(self.head)?;
        let slot = first + usize::from(self.pending.get(first)?.task.is_finished());
        let target = self.head + slot;
        let fetch = self.pending.get(slot)?;
        if target >= self.end
            || fetch.checked
            || fetch.waited
            || fetch.task.is_finished()
            || fetch.demand.as_ref()?.is_blocking()
            || self.gaps.as_ref().is_some_and(|g| g.is_hole(target))
        {
            return None;
        }
        let view = fetch.wait.as_ref()?.view();
        let threshold = self.hedge_delay().max(SILENCE);
        if !silent(view, threshold) || now.saturating_duration_since(fetch.started) < threshold {
            return None;
        }
        let (provider, connection) = (view.provider?, view.connection?);
        // Avoid collecting and boxing a ready predecessor on the healthy path.
        if slot != first
            && !self.pending[first]
                .task
                .completed()?
                .as_ref()
                .is_ok_and(|c| !c.fetched.2)
        {
            return None;
        }
        for later in slot + 1..=slot + 2 {
            let other = self.pending.get_mut(later)?;
            if let Some(Ok(completed)) = other.task.completed()
                && let Some((at, _)) = completed.provider
                && now.saturating_duration_since(at) <= view.quiet
                && let Some(wait) = &other.wait
                && let seen = wait.view()
                && !seen.joined
                && seen.provider == Some(provider)
                && let Some(later_connection) = seen.connection
                && later_connection != connection
            {
                return Some(Candidate {
                    slot,
                    provider,
                    connection,
                    later,
                    later_connection,
                    view,
                    threshold,
                });
            }
        }
        None
    }

    pub(super) fn after_read(&mut self, index: usize) {
        #[cfg(feature = "bench")]
        if self.early.mode == ReadAheadHedge::Off {
            return;
        }
        if self.strict {
            return;
        }
        let last = self.early.last.replace(index);
        if self.early.active.is_some() {
            self.reap_early(None);
            if self.early.active.is_some() {
                return;
            }
        }
        if last.is_none()
            || self.hedge.is_some()
            || self.latencies.is_empty()
            || self.pos >= self.layout.len()
        {
            return;
        }
        let now = Instant::now();
        if last == Some(index)
            && self
                .early
                .checked_at
                .is_some_and(|at| now.duration_since(at) < HEDGE_RECHECK)
        {
            return;
        }
        self.early.checked_at = Some(now);
        let Some(candidate) = self.candidate(index, now) else {
            return;
        };
        let target = self.head + candidate.slot;
        self.pending[candidate.slot].checked = true;
        self.note(Event::Candidate {
            segment: segment_id(target),
            ahead_bytes: self.layout.start(target).saturating_sub(self.pos),
            stage: candidate.view.stage,
            quiet_ms: ms(candidate.view.quiet),
            delay_ms: ms(self.hedge_delay()),
            threshold_ms: ms(candidate.threshold),
            provider: candidate.provider,
            connection: candidate.connection,
            later_segment: segment_id(self.head + candidate.later),
            later_connection: candidate.later_connection,
        });
        #[cfg(feature = "bench")]
        if self.early.mode == ReadAheadHedge::Observe {
            self.record_rescue(target, Rescue::Observed);
            return;
        }
        let outcome = self.start_early(&candidate);
        self.record_rescue(target, outcome);
    }

    pub(super) fn record_rescue(&self, target: usize, outcome: Rescue) {
        let budget_bytes = if outcome == Rescue::Sent {
            u32::try_from(self.layout.segments[target].size).unwrap_or(u32::MAX)
        } else {
            0
        };
        self.note(Event::Rescue {
            segment: segment_id(target),
            outcome,
            budget_bytes,
        });
    }

    fn start_early(&mut self, candidate: &Candidate) -> Rescue {
        let target = self.head + candidate.slot;
        let segment = &self.layout.segments[target];
        let id = &segment.message_id;
        // A live publication gate must admit this read immediately. If a repair
        // is available, leave validation and selection to the normal fetch.
        if self
            .access
            .as_ref()
            .is_some_and(|access| !matches!(access(id).now_or_never(), Some(Ok(()))))
            || self.layout.omitted.contains_key(&target)
            || self.client.may_repair(RepairKey::Article(id))
        {
            return Rescue::Ineligible;
        }
        let (Some(budget), Ok(bytes)) = (&self.budget, u32::try_from(segment.size)) else {
            return Rescue::NoBudget;
        };
        if bytes == 0 || budget.waiters() > 0 || bytes > budget.max_lease() {
            return Rescue::NoBudget;
        }
        let Ok(permit) = Arc::clone(&budget.semaphore).try_acquire_many_owned(bytes) else {
            return Rescue::NoBudget;
        };
        let held = budget.hold(permit, self.watch.clone());
        let primary = &self.pending[candidate.slot];
        let Some(wait) = &primary.wait else {
            return Rescue::Ineligible;
        };
        let search = Arc::clone(&primary.search);
        let expect = search.lock().unwrap_or_else(PoisonError::into_inner).expect;
        let current = wait.view();
        if primary.task.is_finished()
            || primary.demand.as_ref().is_none_or(Demand::is_blocking)
            || current.connection != Some(candidate.connection)
            || current.provider != Some(candidate.provider)
            || current.stage != candidate.view.stage
            || !silent(current, candidate.threshold)
        {
            return Rescue::Ineligible;
        }
        let Some(reply) = self.client.try_read_ahead_hedge(
            id,
            self.probe(target, None, true),
            expect,
            candidate.provider,
            candidate.connection,
            candidate.threshold,
        ) else {
            return Rescue::NoCapacity;
        };
        let deadline = Instant::now() + candidate.threshold;
        self.early.active = Some(Race {
            target,
            generation: Arc::clone(wait),
            expect,
            task: infinidysk_nntp::spawn_named("read-ahead-hedge", async move {
                let body = tokio::time::timeout_at(deadline, reply)
                    .await
                    .map_err(|_| Rescue::Expired)?
                    .map_err(|_| Rescue::Failed)?;
                // This path never streams, retries placement, fills, pads or truncates.
                if body.data.len() != bytes as usize
                    || expect.is_some_and(|e| !e.admits_body(&body))
                {
                    return Err(Rescue::Failed);
                }
                // A seek can cancel the race before the reader polls this
                // task. Keep the validated copy with its original bounds.
                let mut active = search.lock().unwrap_or_else(PoisonError::into_inner);
                if active.closed || active.fallback.is_some() {
                    return Err(Rescue::Cancelled);
                }
                active.fallback = Some(Box::new(Backup {
                    copy: (body, Some(held)),
                    expect,
                    published: false,
                }));
                drop(active);
                Ok(())
            }),
        });
        Rescue::Sent
    }

    pub(super) fn early_target(&self) -> Option<usize> {
        self.early.active.as_ref().map(|r| r.target)
    }

    /// A seek may abandon a failed primary without ever polling the head.
    pub(super) fn take_fallback(
        &self,
        fetch: &super::Fetch,
        index: usize,
    ) -> Option<(bytes::Bytes, Option<Held>)> {
        if !fetch.checked && !fetch.waited {
            return None;
        }
        let backup = {
            let mut search = fetch.search.lock().unwrap_or_else(PoisonError::into_inner);
            search.closed = true;
            search.fallback.take()?
        };
        let (body, held) = backup.copy;
        if !backup.published
            && let Some(cache) = &self.cache
        {
            cache.keep_hedge(
                &self.layout.segments[index].message_id,
                &body,
                backup.expect,
                Replacement::Backup,
            );
        }
        Some((body.data, held))
    }

    pub(super) fn cancel_early(&mut self) {
        if let Some(race) = self.early.active.take() {
            self.record_rescue(race.target, Rescue::Cancelled);
        }
    }

    /// Once the target is demanded, poll with the reader's waker. Before then
    /// inspect completed tasks only, without asking an idle reader to poll.
    pub(super) fn reap_early(&mut self, cx: Option<&mut Context<'_>>) {
        let Some(race) = self.early.active.as_mut() else {
            return;
        };
        let target = race.target;
        let Some(primary) = target
            .checked_sub(self.head)
            .and_then(|i| self.pending.get_mut(i))
        else {
            self.cancel_early();
            return;
        };
        // A completed numbered reply may beat a ready primary on part
        // number or original placement. Never wait for it after success.
        let numbered = race.expect.is_some_and(|e| e.number.is_some());
        if primary
            .wait
            .as_ref()
            .is_none_or(|w| !Arc::ptr_eq(w, &race.generation))
            || ((!numbered || !race.task.is_finished())
                && primary.task.completed().is_some_and(Result::is_ok))
        {
            self.cancel_early();
            return;
        }
        let result = if let Some(cx) = cx {
            let Poll::Ready(result) = Pin::new(&mut race.task).poll(cx) else {
                return;
            };
            result
        } else {
            if !race.task.is_finished() {
                return;
            }
            let Some(result) = (&mut race.task).now_or_never() else {
                return;
            };
            result
        };
        let expect = race.expect;
        self.early.active = None;
        match result.unwrap_or(Err(Rescue::Failed)) {
            Ok(()) => {
                // A retry that served bytes gets to finish. Its failure can
                // still use this copy after comparing the delivered bytes.
                if !primary.accepts_hedge(expect) {
                    return;
                }
                let (body, held) = {
                    let mut search = primary
                        .search
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    // Original placement wins over a relaxed retry. Otherwise
                    // keep a conflicting number in reserve during failover.
                    let relaxed = search.expect != expect;
                    let Some(backup) = search.fallback.take_if(|b| {
                        relaxed || !expect.is_some_and(|e| e.conflicts(b.copy.0.part))
                    }) else {
                        return;
                    };
                    drop(search);
                    backup.copy
                };
                if let Some(cache) = &self.cache {
                    cache.keep_hedge(
                        &self.layout.segments[target].message_id,
                        &body,
                        expect,
                        Replacement::Upgrade,
                    );
                }
                primary.task.abort();
                primary.failed = None;
                // Only a prefix already read is needed for the divergence check.
                if primary
                    .partial
                    .as_ref()
                    .is_some_and(|p| p.served.is_empty())
                {
                    primary.partial = None;
                }
                primary.task = FetchTask::Ready(Box::new(Ok(Completed {
                    fetched: (body.data, held, false),
                    from_provider: true,
                    provider: None,
                })));
                self.note(Event::HedgeWon {
                    segment: segment_id(target),
                });
                self.record_rescue(target, Rescue::Won);
            }
            Err(outcome) => self.record_rescue(target, outcome),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Layout, Segment};
    use infinidysk_core::trace::{Step, Trace};
    use infinidysk_nntp::{Client, Error};

    #[test]
    fn only_unpaced_silence_on_our_own_active_reply_or_transfer_qualifies() {
        let mut view = Wait::default().view();
        view.elapsed = SILENCE * 3;
        view.wire_elapsed = view.elapsed;
        view.quiet = SILENCE;
        for stage in [
            Stage::Budget,
            Stage::Permit,
            Stage::Connection,
            Stage::Pipeline,
            Stage::Disk,
            Stage::Shared,
            Stage::Done,
        ] {
            assert!(!silent(WaitView { stage, ..view }, SILENCE));
        }
        for stage in [Stage::Reply, Stage::Transfer] {
            view.stage = stage;
            assert!(silent(view, SILENCE));
            assert!(!silent(view, SILENCE * 2));
            assert!(!silent(
                WaitView {
                    joined: true,
                    ..view
                },
                SILENCE
            ));
            assert!(!silent(
                WaitView {
                    pacing: true,
                    ..view
                },
                SILENCE
            ));
            // A recent status fragment or body chunk resets silence even on an old socket.
            assert!(!silent(
                WaitView {
                    quiet: Duration::from_millis(10),
                    ..view
                },
                SILENCE
            ));
        }
    }

    #[tokio::test]
    async fn deferred_transient_error_gets_just_the_original_first_demand_retry() {
        for already_waited in [false, true] {
            let layout = Layout::new(vec![Segment {
                message_id: "retry@loopback".into(),
                size: 1,
                expect: None,
                trusted: true,
            }]);
            let trace = Arc::new(Trace::new(128));
            let mut reader = SegmentReader::new(Arc::new(Client::new([])), Arc::new(layout), 1)
                .with_trace(Arc::clone(&trace));
            reader.align(0);
            reader.schedule(0);
            let primary = &mut reader.pending[0];
            primary.task.abort();
            primary.task =
                FetchTask::Ready(Box::new(Err(io::Error::other(Arc::new(Error::Timeout)))));
            primary.waited = already_waited;
            let (release, held) = tokio::sync::oneshot::channel();
            reader.early.active = Some(Race {
                target: 0,
                generation: primary.wait.clone().unwrap(),
                expect: None,
                task: tokio::spawn(async move {
                    held.await.unwrap();
                    Err(Rescue::Failed)
                }),
            });
            assert!(
                std::future::poll_fn(|cx| Poll::Ready(reader.poll_segment(cx, 0)))
                    .await
                    .is_pending()
            );
            assert!(reader.pending[0].failed.is_some());
            release.send(()).unwrap();
            // No providers are installed, so even a retry must terminate.
            let result = tokio::time::timeout(
                Duration::from_secs(5),
                std::future::poll_fn(|cx| reader.poll_segment(cx, 0)),
            )
            .await
            .unwrap();
            assert!(matches!(result, Err(ref error) if crate::is_transient(error)));
            assert!(reader.pending.is_empty());
            let queued = trace
                .records()
                .0
                .iter()
                .filter(|r| {
                    matches!(
                        r.event,
                        Event::Segment {
                            step: Step::Queued,
                            ..
                        }
                    )
                })
                .count();
            assert_eq!(queued, if already_waited { 1 } else { 2 });
        }
    }
}
