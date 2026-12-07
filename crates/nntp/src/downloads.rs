use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

use tokio::sync::{Notify, oneshot};

/// Request slots shared by every provider pool. A freed slot goes to the oldest stream
/// request that a reader is blocked on, then to the oldest stream read-ahead request,
/// and only then to background (import, health) requests. Requests already admitted run
/// to completion.
#[derive(Debug)]
pub struct Downloads {
    lanes: Mutex<Lanes>,
}

/// Priority lane in [`Downloads`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Lane {
    /// A stream fetch a reader is blocked on right now, or a hedge.
    Blocking,
    /// A speculative stream read-ahead fetch not yet blocking a reader.
    ReadAhead,
    /// Import, health, or strict analysis work.
    Background,
}

/// How a permit request enters [`Downloads`].
#[derive(Clone, Copy, Debug)]
pub(crate) enum Request<'a> {
    /// A stream fetch with a reader already blocked on it, or a hedge.
    Blocking,
    /// A stream fetch that may start as read-ahead and promote to blocking while waiting.
    Stream(&'a Demand),
    /// Import, health, or strict analysis work.
    Background,
}

/// Tracks whether one stream fetch is blocking a reader or is still speculative
/// read-ahead.
///
/// One `Demand` belongs to one sequential fetch (its retries and provider failover run
/// one at a time, never two concurrent `Downloads::acquire` calls on the same `Demand`).
/// Once [`promote`](Self::promote) runs it stays blocking: any permit wait currently
/// queued in the read-ahead lane moves to the blocking lane, waiters in
/// [`wait_blocking`](Self::wait_blocking) wake, and any shared flight this demand joined
/// via [`follow`](Self::follow) is promoted with it.
#[derive(Clone, Debug)]
pub struct Demand(Arc<DemandInner>);

#[derive(Debug)]
struct DemandInner {
    blocking: AtomicBool,
    promoted: Notify,
    state: Mutex<DemandState>,
}

#[derive(Debug, Default)]
struct DemandState {
    /// Queue holding this fetch's read-ahead waiter, if it is currently waiting there.
    queued: Option<(Weak<Downloads>, u64)>,
    /// Leader demand of a shared in-flight fetch that this fetch joined. Stored weak so
    /// two demands can never form a reference cycle.
    following: Option<Weak<DemandInner>>,
}

impl Demand {
    /// A speculative stream read-ahead fetch; promotes when a reader blocks on it.
    #[must_use]
    pub fn read_ahead() -> Self {
        Self(Arc::new(DemandInner {
            blocking: AtomicBool::new(false),
            promoted: Notify::new(),
            state: Mutex::default(),
        }))
    }

    /// A stream fetch that a reader is already blocked on.
    #[must_use]
    pub fn blocking() -> Self {
        Self(Arc::new(DemandInner {
            blocking: AtomicBool::new(true),
            promoted: Notify::new(),
            state: Mutex::default(),
        }))
    }

    /// Whether a reader is blocked on this fetch.
    #[must_use]
    pub fn is_blocking(&self) -> bool {
        self.0.blocking.load(Ordering::Acquire)
    }

    /// Completes once this fetch is blocking (immediately if already blocking).
    pub(crate) async fn wait_blocking(&self) {
        let notified = self.0.promoted.notified();
        tokio::pin!(notified);
        // Register before reading `blocking` so a concurrent `promote` cannot be missed.
        notified.as_mut().enable();
        if self.is_blocking() {
            return;
        }
        notified.await;
    }

    /// Marks this fetch as blocking a reader. Moves any queued read-ahead permit wait to
    /// the blocking lane and promotes any shared flight this fetch joined.
    pub fn promote(&self) {
        if self.is_blocking() {
            return;
        }
        let mut current = Some(self.clone());
        while let Some(demand) = current {
            let (queued, following) = {
                let mut state = demand.lock();
                if demand.0.blocking.swap(true, Ordering::AcqRel) {
                    break;
                }
                (state.queued.take(), state.following.take())
            };
            demand.0.promoted.notify_waiters();
            if let Some((weak, id)) = queued
                && let Some(downloads) = weak.upgrade()
            {
                downloads.promote(id);
            }
            current = following.and_then(|weak| weak.upgrade()).map(Self);
        }
    }

    /// Links this fetch to `leader`, a shared flight it joined. If this fetch is already
    /// blocking, `leader` is promoted at once; otherwise promoting this fetch later also
    /// promotes `leader`. Call [`unfollow`](Self::unfollow) once the joined flight lands.
    pub fn follow(&self, leader: &Self) {
        if Arc::ptr_eq(&self.0, &leader.0) {
            return;
        }
        let promote_now = {
            let mut state = self.lock();
            if self.is_blocking() {
                true
            } else {
                state.following = Some(Arc::downgrade(&leader.0));
                false
            }
        };
        if promote_now {
            leader.promote();
        }
    }

    /// Stops forwarding promotions to a shared flight this fetch is no longer waiting on.
    pub fn unfollow(&self) {
        if !self.is_blocking() {
            self.lock().following = None;
        }
    }

    fn lock(&self) -> MutexGuard<'_, DemandState> {
        self.0.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[derive(Debug)]
struct Waiter {
    /// Non-zero for read-ahead waiters so [`Downloads::promote`] can find and move them.
    id: u64,
    weight: usize,
    tx: oneshot::Sender<Permit>,
}

#[derive(Debug)]
struct Lanes {
    total: usize,
    free: usize,
    next_id: u64,
    blocking: VecDeque<Waiter>,
    readahead: VecDeque<Waiter>,
    background: VecDeque<Waiter>,
}

impl Lanes {
    /// Drops cancelled waiters at the front of each lane; returns whether any were removed.
    fn prune_fronts(&mut self) -> bool {
        let mut pruned = false;
        for lane in [
            &mut self.blocking,
            &mut self.readahead,
            &mut self.background,
        ] {
            while lane.front().is_some_and(|w| w.tx.is_closed()) {
                lane.pop_front();
                pruned = true;
            }
        }
        pruned
    }

    fn can_admit(&self, lane: Lane, weight: usize) -> bool {
        let ahead = match lane {
            Lane::Blocking => !self.blocking.is_empty(),
            Lane::ReadAhead => !self.blocking.is_empty() || !self.readahead.is_empty(),
            Lane::Background => {
                !self.blocking.is_empty()
                    || !self.readahead.is_empty()
                    || !self.background.is_empty()
            }
        };
        !ahead && self.free >= weight
    }

    const fn queue_mut(&mut self, lane: Lane) -> &mut VecDeque<Waiter> {
        match lane {
            Lane::Blocking => &mut self.blocking,
            Lane::ReadAhead => &mut self.readahead,
            Lane::Background => &mut self.background,
        }
    }
}

fn sweep(lane: &mut VecDeque<Waiter>) {
    // Amortised sweep of waiters that gave up.
    if lane.len() >= 64 && lane.len().is_power_of_two() {
        lane.retain(|w| !w.tx.is_closed());
    }
}

/// One admitted request holding `.1` slots; dropping it hands them to the next waiters.
#[derive(Debug)]
pub(crate) struct Permit(Option<Arc<Downloads>>, usize);

impl Permit {
    /// Slots this permit holds.
    pub(crate) const fn slots(&self) -> usize {
        self.1
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        if let Some(owner) = self.0.take() {
            owner.release(self.1);
        }
    }
}

impl Downloads {
    #[must_use]
    pub fn new(permits: usize) -> Arc<Self> {
        Arc::new(Self {
            lanes: Mutex::new(Lanes {
                total: permits,
                free: permits,
                next_id: 1,
                blocking: VecDeque::new(),
                readahead: VecDeque::new(),
                background: VecDeque::new(),
            }),
        })
    }

    /// Slots nobody holds.
    #[must_use]
    pub fn available_permits(&self) -> usize {
        self.lock().free
    }

    /// Every slot, held or not.
    #[must_use]
    pub fn total_permits(&self) -> usize {
        self.lock().total
    }

    /// Whether [`Self::acquire`] would admit a request in `lane` right now. A snapshot,
    /// not a reservation.
    pub(crate) fn can_acquire(&self, lane: Lane, weight: usize) -> bool {
        let mut lanes = self.lock();
        lanes.prune_fronts();
        let weight = weight.clamp(1, lanes.total.max(1));
        lanes.can_admit(lane, weight)
    }

    /// Waits for `weight` slots (capped at the total); blocking stream waiters are served
    /// before read-ahead waiters, and all stream waiters before background ones, each
    /// lane strictly in order.
    /// Cancel-safe: slots granted to a waiter that left are handed on.
    pub(crate) async fn acquire(
        self: &Arc<Self>,
        request: Request<'_>,
        weight: usize,
    ) -> Option<Permit> {
        let (rx, pruned) = {
            let mut lanes = self.lock();
            let pruned = lanes.prune_fronts();
            let weight = weight.clamp(1, lanes.total.max(1));
            let mut lane = match request {
                Request::Blocking => Lane::Blocking,
                Request::Stream(demand) if demand.is_blocking() => Lane::Blocking,
                Request::Stream(_) => Lane::ReadAhead,
                Request::Background => Lane::Background,
            };
            if lanes.can_admit(lane, weight) {
                lanes.free -= weight;
                drop(lanes);
                return Some(Permit(Some(Arc::clone(self)), weight));
            }
            let mut id = 0;
            if lane == Lane::ReadAhead
                && let Request::Stream(demand) = request
            {
                // Lock order is strictly `lanes` -> `demand.state`. `Demand::promote`
                // drops `demand.state` before calling `Downloads::promote`.
                let mut state = demand.lock();
                if demand.is_blocking() {
                    lane = Lane::Blocking;
                } else {
                    id = lanes.next_id;
                    lanes.next_id += 1;
                    state.queued = Some((Arc::downgrade(self), id));
                }
                drop(state);
                if lane == Lane::Blocking && lanes.can_admit(Lane::Blocking, weight) {
                    lanes.free -= weight;
                    drop(lanes);
                    return Some(Permit(Some(Arc::clone(self)), weight));
                }
            }
            let (tx, rx) = oneshot::channel();
            let queue = lanes.queue_mut(lane);
            sweep(queue);
            queue.push_back(Waiter { id, weight, tx });
            drop(lanes);
            (rx, pruned)
        };
        if pruned {
            // Removing a cancelled heavy front waiter may unblock a lighter waiter behind it.
            Arc::clone(self).release(0);
        }
        rx.await.ok()
    }

    /// Moves a queued read-ahead waiter into the blocking lane and hands it any free
    /// slots that it is now eligible for.
    fn promote(self: Arc<Self>, id: u64) {
        let mut lanes = self.lock();
        let Some(idx) = lanes.readahead.iter().position(|w| w.id == id) else {
            return;
        };
        let waiter = lanes.readahead.remove(idx).expect("index was just found");
        if !waiter.tx.is_closed() {
            sweep(&mut lanes.blocking);
            lanes.blocking.push_back(waiter);
        }
        drop(lanes);
        self.release(0);
    }

    fn release(self: Arc<Self>, weight: usize) {
        let mut returned = weight;
        loop {
            let mut guard = self.lock();
            guard.free += returned;
            guard.prune_fronts();
            let Lanes {
                free,
                blocking,
                readahead,
                background,
                ..
            } = &mut *guard;
            let lane = if !blocking.is_empty() {
                blocking
            } else if !readahead.is_empty() {
                readahead
            } else {
                background
            };
            match lane.front() {
                Some(front) if front.weight <= *free => *free -= front.weight,
                _ => return,
            }
            let waiter = lane.pop_front().expect("front was just checked");
            drop(guard);
            returned = match waiter
                .tx
                .send(Permit(Some(Arc::clone(&self)), waiter.weight))
            {
                Ok(()) => 0,
                // That waiter left; disarm so its slots are handed on here, not recursively.
                Err(mut permit) => {
                    permit.0 = None;
                    waiter.weight
                }
            };
        }
    }

    fn lock(&self) -> MutexGuard<'_, Lanes> {
        self.lanes.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn streams_overtake_waiting_background_requests() {
        let downloads = Downloads::new(1);
        let held = downloads.acquire(Request::Background, 1).await;
        let background = tokio::spawn({
            let d = Arc::clone(&downloads);
            async move { d.acquire(Request::Background, 1).await }
        });
        tokio::task::yield_now().await;
        let abandoned = {
            let d = Arc::clone(&downloads);
            tokio::spawn(async move { d.acquire(Request::Blocking, 1).await })
        };
        tokio::task::yield_now().await;
        abandoned.abort();
        let _ = abandoned.await;
        let stream = tokio::spawn({
            let d = Arc::clone(&downloads);
            async move { d.acquire(Request::Blocking, 1).await }
        });
        tokio::task::yield_now().await;

        drop(held);
        let stream = stream.await.unwrap();
        assert!(stream.is_some(), "the stream is served first");
        assert!(!background.is_finished());
        drop(stream);
        drop(background.await.unwrap());
        assert_eq!(downloads.available_permits(), 1, "no slot leaked");
    }

    #[tokio::test]
    async fn a_heavy_waiter_is_not_overtaken_by_lighter_ones() {
        let downloads = Downloads::new(4);
        let held = downloads.acquire(Request::Blocking, 2).await;
        assert!(downloads.can_acquire(Lane::Blocking, 1));
        assert!(!downloads.can_acquire(Lane::Blocking, 4));
        let heavy = tokio::spawn({
            let d = Arc::clone(&downloads);
            async move { d.acquire(Request::Blocking, 9).await }
        });
        tokio::task::yield_now().await;
        let light = tokio::spawn({
            let d = Arc::clone(&downloads);
            async move { d.acquire(Request::Blocking, 1).await }
        });
        tokio::task::yield_now().await;
        assert!(
            !light.is_finished(),
            "free slots wait for the older heavy request"
        );
        assert!(
            !downloads.can_acquire(Lane::Blocking, 1),
            "an older heavy waiter goes first"
        );

        drop(held);
        let heavy = heavy.await.unwrap();
        assert_eq!(
            downloads.available_permits(),
            0,
            "weight is capped at the total"
        );
        drop(heavy);
        drop(light.await.unwrap());
        assert_eq!(downloads.available_permits(), 4, "no slot leaked");
        assert!(downloads.can_acquire(Lane::Blocking, 9));
    }

    #[tokio::test]
    async fn blocking_waiters_overtake_read_ahead_while_preserving_lane_fifo() {
        let downloads = Downloads::new(1);
        let held = downloads.acquire(Request::Background, 1).await;

        let ra1_demand = Demand::read_ahead();
        let ra1 = tokio::spawn({
            let d = Arc::clone(&downloads);
            let demand = ra1_demand.clone();
            async move { d.acquire(Request::Stream(&demand), 1).await }
        });
        tokio::task::yield_now().await;

        let ra2_demand = Demand::read_ahead();
        let ra2 = tokio::spawn({
            let d = Arc::clone(&downloads);
            let demand = ra2_demand.clone();
            async move { d.acquire(Request::Stream(&demand), 1).await }
        });
        tokio::task::yield_now().await;

        let background = tokio::spawn({
            let d = Arc::clone(&downloads);
            async move { d.acquire(Request::Background, 1).await }
        });
        tokio::task::yield_now().await;

        let b1 = tokio::spawn({
            let d = Arc::clone(&downloads);
            async move { d.acquire(Request::Blocking, 1).await }
        });
        tokio::task::yield_now().await;

        let b2_demand = Demand::blocking();
        let b2 = tokio::spawn({
            let d = Arc::clone(&downloads);
            let demand = b2_demand.clone();
            async move { d.acquire(Request::Stream(&demand), 1).await }
        });
        tokio::task::yield_now().await;

        drop(held);
        let b1 = b1.await.unwrap();
        assert!(b1.is_some(), "first blocking waiter goes before read-ahead");
        assert!(!b2.is_finished());
        assert!(!ra1.is_finished());
        assert!(!ra2.is_finished());
        assert!(!background.is_finished());

        drop(b1);
        let b2 = b2.await.unwrap();
        assert!(b2.is_some(), "blocking waiters stay FIFO");
        assert!(!ra1.is_finished());
        assert!(!ra2.is_finished());
        assert!(!background.is_finished());

        drop(b2);
        let ra1 = ra1.await.unwrap();
        assert!(ra1.is_some(), "read-ahead goes after blocking and FIFO");
        assert!(!ra2.is_finished());
        assert!(!background.is_finished());

        drop(ra1);
        let ra2 = ra2.await.unwrap();
        assert!(ra2.is_some(), "second read-ahead goes next");
        assert!(!background.is_finished());

        drop(ra2);
        let background = background.await.unwrap();
        assert!(background.is_some(), "background goes last");
        drop(background);
        assert_eq!(downloads.available_permits(), 1, "no slot leaked");
    }

    #[tokio::test]
    async fn promoting_a_queued_read_ahead_serves_it_before_older_read_ahead() {
        let downloads = Downloads::new(1);
        let held = downloads.acquire(Request::Background, 1).await;

        let first_demand = Demand::read_ahead();
        let first = tokio::spawn({
            let d = Arc::clone(&downloads);
            let demand = first_demand.clone();
            async move { d.acquire(Request::Stream(&demand), 1).await }
        });
        tokio::task::yield_now().await;

        let second_demand = Demand::read_ahead();
        let second = tokio::spawn({
            let d = Arc::clone(&downloads);
            let demand = second_demand.clone();
            async move { d.acquire(Request::Stream(&demand), 1).await }
        });
        tokio::task::yield_now().await;

        // The second read-ahead becomes blocking while queued behind the first.
        second_demand.promote();

        drop(held);
        let second = second.await.unwrap();
        assert!(
            second.is_some(),
            "promoted read-ahead is served before older read-ahead"
        );
        assert!(!first.is_finished());

        drop(second);
        let first = first.await.unwrap();
        assert!(first.is_some());
        drop(first);
        assert_eq!(downloads.available_permits(), 1, "no slot leaked");
    }

    #[tokio::test]
    async fn demand_promoted_before_acquire_enters_blocking_lane() {
        let downloads = Downloads::new(1);
        let held = downloads.acquire(Request::Background, 1).await;

        let ra_demand = Demand::read_ahead();
        let ra = tokio::spawn({
            let d = Arc::clone(&downloads);
            let demand = ra_demand.clone();
            async move { d.acquire(Request::Stream(&demand), 1).await }
        });
        tokio::task::yield_now().await;

        let promoted_demand = Demand::read_ahead();
        promoted_demand.promote();
        let promoted = tokio::spawn({
            let d = Arc::clone(&downloads);
            let demand = promoted_demand.clone();
            async move { d.acquire(Request::Stream(&demand), 1).await }
        });
        tokio::task::yield_now().await;

        drop(held);
        let promoted = promoted.await.unwrap();
        assert!(
            promoted.is_some(),
            "a read-ahead promoted before acquiring enters the blocking lane"
        );
        assert!(!ra.is_finished());

        drop(promoted);
        drop(ra.await.unwrap());
        assert_eq!(downloads.available_permits(), 1, "no slot leaked");
    }

    #[tokio::test]
    async fn promoted_heavy_waiter_is_not_overtaken_by_lighter_blocking_waiters() {
        let downloads = Downloads::new(4);
        let held = downloads.acquire(Request::Background, 2).await;

        let heavy_demand = Demand::read_ahead();
        let heavy = tokio::spawn({
            let d = Arc::clone(&downloads);
            let demand = heavy_demand.clone();
            async move { d.acquire(Request::Stream(&demand), 4).await }
        });
        tokio::task::yield_now().await;

        heavy_demand.promote();
        assert!(
            !downloads.can_acquire(Lane::Blocking, 1),
            "promoted heavy waiter blocks lighter blocking requests"
        );

        let light = tokio::spawn({
            let d = Arc::clone(&downloads);
            async move { d.acquire(Request::Blocking, 1).await }
        });
        tokio::task::yield_now().await;
        assert!(
            !light.is_finished(),
            "lighter blocking waiter waits behind promoted heavy waiter"
        );

        drop(held);
        let heavy = heavy.await.unwrap();
        assert!(heavy.is_some());
        assert!(!light.is_finished());

        drop(heavy);
        drop(light.await.unwrap());
        assert_eq!(downloads.available_permits(), 4, "no slot leaked");
    }

    #[tokio::test]
    async fn promoting_a_light_read_ahead_claims_free_slots_behind_a_heavy_read_ahead() {
        let downloads = Downloads::new(4);
        let held = downloads.acquire(Request::Background, 2).await;

        let heavy_demand = Demand::read_ahead();
        let heavy = tokio::spawn({
            let d = Arc::clone(&downloads);
            let demand = heavy_demand.clone();
            async move { d.acquire(Request::Stream(&demand), 4).await }
        });
        tokio::task::yield_now().await;

        let light_demand = Demand::read_ahead();
        let light = tokio::spawn({
            let d = Arc::clone(&downloads);
            let demand = light_demand.clone();
            async move { d.acquire(Request::Stream(&demand), 1).await }
        });
        tokio::task::yield_now().await;

        assert!(
            !light.is_finished(),
            "read-ahead respects heavy read-ahead ahead of it"
        );
        assert!(!downloads.can_acquire(Lane::ReadAhead, 1));
        assert!(
            downloads.can_acquire(Lane::Blocking, 1),
            "blocking work can use free slots held back for read-ahead"
        );

        light_demand.promote();
        let light = light.await.unwrap();
        assert!(
            light.is_some(),
            "promoted waiter immediately takes one of the free slots"
        );
        assert_eq!(downloads.available_permits(), 1);
        assert!(!heavy.is_finished());

        drop(light);
        drop(held);
        let heavy = heavy.await.unwrap();
        assert!(heavy.is_some());
        drop(heavy);
        assert_eq!(downloads.available_permits(), 4, "no slot leaked");
    }

    #[tokio::test]
    async fn can_acquire_ignores_cancelled_front_waiters() {
        let downloads = Downloads::new(4);
        let held = downloads.acquire(Request::Background, 2).await;

        let cancelled = tokio::spawn({
            let d = Arc::clone(&downloads);
            async move { d.acquire(Request::Blocking, 4).await }
        });
        tokio::task::yield_now().await;
        assert!(!downloads.can_acquire(Lane::Blocking, 1));

        cancelled.abort();
        let _ = cancelled.await;
        assert!(
            downloads.can_acquire(Lane::Blocking, 1),
            "a cancelled front waiter does not block admission"
        );

        drop(held);
        assert_eq!(downloads.available_permits(), 4, "no slot leaked");
    }

    #[tokio::test]
    async fn cancelled_promoted_waiter_does_not_leak_slots() {
        let downloads = Downloads::new(1);
        let held = downloads.acquire(Request::Background, 1).await;

        let ra_demand = Demand::read_ahead();
        let ra = tokio::spawn({
            let d = Arc::clone(&downloads);
            let demand = ra_demand.clone();
            async move { d.acquire(Request::Stream(&demand), 1).await }
        });
        tokio::task::yield_now().await;

        let cancelled_demand = Demand::read_ahead();
        let cancelled = tokio::spawn({
            let d = Arc::clone(&downloads);
            let demand = cancelled_demand.clone();
            async move { d.acquire(Request::Stream(&demand), 1).await }
        });
        tokio::task::yield_now().await;

        cancelled_demand.promote();
        cancelled.abort();
        let _ = cancelled.await;

        drop(held);
        let ra = ra.await.unwrap();
        assert!(
            ra.is_some(),
            "slot passes to read-ahead after promoted waiter left"
        );
        drop(ra);
        assert_eq!(downloads.available_permits(), 1, "no slot leaked");
    }

    #[tokio::test]
    async fn following_demand_promotes_its_leader_until_unfollowed_without_leaking_cycles() {
        let downloads = Downloads::new(1);
        let held = downloads.acquire(Request::Background, 1).await;

        let older_demand = Demand::read_ahead();
        let older = tokio::spawn({
            let d = Arc::clone(&downloads);
            let demand = older_demand.clone();
            async move { d.acquire(Request::Stream(&demand), 1).await }
        });
        tokio::task::yield_now().await;

        let leader_demand = Demand::read_ahead();
        let leader = tokio::spawn({
            let d = Arc::clone(&downloads);
            let demand = leader_demand.clone();
            async move { d.acquire(Request::Stream(&demand), 1).await }
        });
        tokio::task::yield_now().await;

        // An unfollowed demand no longer promotes the leader.
        let unfollowed = Demand::read_ahead();
        unfollowed.follow(&leader_demand);
        unfollowed.unfollow();
        unfollowed.promote();
        assert!(!leader_demand.is_blocking());

        let follower = Demand::read_ahead();
        follower.follow(&leader_demand);
        follower.promote();

        drop(held);
        let leader = leader.await.unwrap();
        assert!(leader.is_some(), "follower promotion promotes the leader");
        assert!(!older.is_finished());

        drop(leader);
        drop(older.await.unwrap());
        assert_eq!(downloads.available_permits(), 1, "no slot leaked");

        // Mutual follow uses weak links so dropping both leaks nothing.
        let a = Demand::read_ahead();
        let b = Demand::read_ahead();
        let weak_a = Arc::downgrade(&a.0);
        let weak_b = Arc::downgrade(&b.0);
        a.follow(&b);
        b.follow(&a);
        drop((a, b));
        assert!(weak_a.upgrade().is_none(), "no Arc cycle on a");
        assert!(weak_b.upgrade().is_none(), "no Arc cycle on b");
    }
}
