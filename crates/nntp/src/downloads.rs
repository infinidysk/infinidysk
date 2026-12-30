#[cfg(all(infinidysk_loom, test))]
use loom::sync::{
    Mutex, MutexGuard,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use std::collections::VecDeque;
use std::sync::{Arc, PoisonError, Weak};
#[cfg(not(all(infinidysk_loom, test)))]
use std::sync::{
    Mutex, MutexGuard,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use std::task::{Context, Poll, Waker};

use tokio::sync::{Notify, oneshot};

#[cfg(test)]
#[cfg(infinidysk_loom)]
mod loom_models;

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
    /// A stream fetch that may start as read-ahead and promote/demote while waiting.
    Stream(&'a Demand),
    /// Import, health, or strict analysis work.
    Background,
}

/// Tracks whether one stream fetch currently has any reader blocked on it or is
/// speculative read-ahead.
///
/// One `Demand` belongs to one sequential fetch (its retries and provider failover run
/// one at a time, never two concurrent `Downloads::acquire` calls on the same `Demand`).
/// Holding a [`Blocker`] returned by [`block`](Self::block) keeps the fetch in the
/// blocking lane; dropping the last [`Blocker`] demotes any still-queued permit wait
/// back to read-ahead (already-admitted transfers finish normally).
#[derive(Clone, Debug)]
pub struct Demand(Arc<DemandInner>);

#[derive(Debug)]
struct DemandInner {
    blockers: AtomicUsize,
    unramped: AtomicBool,
    promoted: Notify,
    connected: AtomicBool,
    /// This fetch's own task ended without a claim: its gate opens, but nothing is relayed.
    gate_released: AtomicBool,
    connected_notify: Notify,
    state: Mutex<DemandState>,
}

impl Drop for DemandInner {
    fn drop(&mut self) {
        if let Some(leader) = self
            .state
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner)
            .blocked_leader
            .take()
            .and_then(|(_, weak)| weak.upgrade())
            .map(Demand)
        {
            leader.dec_blocker();
        }
    }
}

#[derive(Debug, Default)]
struct DemandState {
    /// Incremented each time `blockers` transitions `0 -> 1` so admission budgets start
    /// a fresh deadline for each blocking interval after an intervening demotion.
    epoch: u64,
    /// When the current `epoch` started, so a wait that notices a newer blocking
    /// interval late still charges its deadline from the promotion.
    since: Option<tokio::time::Instant>,
    /// Monotonic token distinguishing successive [`Demand::follow`] attachments.
    follow_token: u64,
    /// Queue holding this fetch's waiter (in `readahead` or `blocking`), if queued.
    queued: Option<(Weak<Downloads>, u64)>,
    /// Leader demand of a shared in-flight fetch that this fetch joined (weak so two
    /// demands can never form a reference cycle).
    following: Option<(u64, Weak<DemandInner>)>,
    /// Weak reference to the leader currently carrying +1 blocker from this demand.
    blocked_leader: Option<(u64, Weak<DemandInner>)>,
    /// Joiners waiting for this fetch's connection claim (drained when `connected` fires).
    connected_followers: Vec<Weak<DemandInner>>,
    /// The connection worker that holds this fetch unsent.
    worker: Option<Waker>,
}

/// Serializes [`Demand::follow`] cycle checks with linking, so two concurrent joins
/// cannot each pass the check and close a cycle together. Unlinking never creates a
/// cycle, so `unfollow` does not take it.
#[cfg(not(all(infinidysk_loom, test)))]
static FOLLOW_LINKING: Mutex<()> = Mutex::new(());
#[cfg(all(infinidysk_loom, test))]
loom::lazy_static! {
    static ref FOLLOW_LINKING: Mutex<()> = Mutex::new(());
}

/// Active claim keeping a [`Demand`] in the blocking lane until dropped.
#[derive(Debug)]
pub struct Blocker(Option<Demand>);

impl Drop for Blocker {
    fn drop(&mut self) {
        if let Some(demand) = self.0.take() {
            demand.dec_blocker();
        }
    }
}

/// Keeps a [`Demand`] forwarding its blocking state to a shared flight's leader until
/// dropped (either when the joined flight lands or when the joiner is cancelled).
/// Dropping a superseded guard leaves any newer follow intact.
#[derive(Debug)]
pub struct FollowGuard(Option<(Demand, u64)>);

impl Drop for FollowGuard {
    fn drop(&mut self) {
        if let Some((demand, token)) = self.0.take() {
            demand.unfollow_token(token);
        }
    }
}

impl Demand {
    /// A speculative stream read-ahead fetch; promotes while any [`Blocker`] is held.
    #[must_use]
    pub fn read_ahead() -> Self {
        Self(Arc::new(DemandInner {
            blockers: AtomicUsize::new(0),
            unramped: AtomicBool::new(false),
            promoted: Notify::new(),
            connected: AtomicBool::new(false),
            gate_released: AtomicBool::new(false),
            connected_notify: Notify::new(),
            state: Mutex::default(),
        }))
    }

    /// A stream fetch permanently marked as blocking.
    #[must_use]
    pub fn blocking() -> Self {
        Self(Arc::new(DemandInner {
            blockers: AtomicUsize::new(1),
            unramped: AtomicBool::new(true),
            promoted: Notify::new(),
            connected: AtomicBool::new(false),
            gate_released: AtomicBool::new(false),
            connected_notify: Notify::new(),
            state: Mutex::new(DemandState {
                epoch: 1,
                since: Some(tokio::time::Instant::now()),
                ..DemandState::default()
            }),
        }))
    }

    /// Whether this fetch's initial read-ahead pipeline-depth cap has been lifted.
    #[must_use]
    pub fn is_unramped(&self) -> bool {
        self.0.unramped.load(Ordering::Acquire)
    }

    /// Lifts any initial read-ahead pipeline-depth cap on this fetch, switching a
    /// queued read-ahead waiter down to its steady-state weight immediately.
    pub fn unramp(&self) {
        if self.0.unramped.swap(true, Ordering::AcqRel) {
            return;
        }
        let queued = {
            let state = self.lock();
            state
                .queued
                .as_ref()
                .and_then(|(w, id)| w.upgrade().map(|d| (d, *id)))
        };
        if let Some((downloads, id)) = queued {
            downloads.sync_lane(id, self);
        }
    }

    /// Signals that this fetch has claimed a connection (or ended without needing one),
    /// unblocking initial read-ahead waiting for the window head to go first, and relays
    /// the claim to any joiners following this fetch.
    pub fn mark_connected(&self) {
        let followers = {
            let mut state = self.lock();
            if self.0.connected.swap(true, Ordering::AcqRel) {
                return;
            }
            std::mem::take(&mut state.connected_followers)
        };
        self.0.connected_notify.notify_waiters();
        for follower in followers.into_iter().filter_map(|weak| weak.upgrade()) {
            Self(follower).mark_connected();
        }
    }

    /// Opens this fetch's own gate when its task ends, without claiming a connection.
    /// A shared flight this fetch leads may outlive the task and still wait for a
    /// permit, so joiners are not told and keep waiting for the flight's real claim.
    pub fn release_gate(&self) {
        self.0.gate_released.store(true, Ordering::Release);
        self.0.connected_notify.notify_waiters();
    }

    /// Waits until [`mark_connected`](Self::mark_connected) or
    /// [`release_gate`](Self::release_gate) has been called.
    pub async fn wait_connected(&self) {
        let notified = self.0.connected_notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if self.0.connected.load(Ordering::Acquire) || self.0.gate_released.load(Ordering::Acquire)
        {
            return;
        }
        notified.await;
    }

    /// Whether at least one reader is currently blocked on this fetch.
    #[must_use]
    pub fn is_blocking(&self) -> bool {
        self.0.blockers.load(Ordering::Acquire) > 0
    }

    /// The current blocking interval's identity if blocking, or `None` if read-ahead.
    /// Changes only when a new blocking interval starts after a demotion (`0 -> 1`).
    #[cfg(test)]
    pub(crate) fn blocking_epoch(&self) -> Option<u64> {
        self.blocking_since().map(|(epoch, _)| epoch)
    }

    /// The current blocking interval's identity and start, or `None` if read-ahead.
    pub(crate) fn blocking_since(&self) -> Option<(u64, tokio::time::Instant)> {
        let state = self.lock();
        let now = tokio::time::Instant::now();
        let since = self
            .is_blocking()
            .then(|| (state.epoch, state.since.map_or(now, |since| since.min(now))));
        drop(state);
        since
    }

    /// Completes once this fetch is blocking (immediately if already blocking).
    pub(crate) async fn wait_blocking(&self) {
        let notified = self.0.promoted.notified();
        tokio::pin!(notified);
        // Register before reading `blockers` so a concurrent `block` cannot be missed.
        notified.as_mut().enable();
        if self.is_blocking() {
            return;
        }
        notified.await;
    }

    /// [`wait_blocking`](Self::wait_blocking) for the worker that holds this fetch unsent.
    /// Only the last caller is woken.
    pub(crate) fn poll_blocking(&self, cx: &Context<'_>) -> Poll<()> {
        let mut state = self.lock();
        // Read under the lock: a `block` that follows takes the waker stored here.
        if self.is_blocking() {
            return Poll::Ready(());
        }
        match &mut state.worker {
            Some(worker) => worker.clone_from(cx.waker()),
            None => state.worker = Some(cx.waker().clone()),
        }
        Poll::Pending
    }

    /// Wakes whoever waits for this fetch to become blocking, after `blockers` rose.
    fn notify_promoted(&self) {
        self.0.promoted.notify_waiters();
        let worker = self.lock().worker.take();
        if let Some(worker) = worker {
            worker.wake();
        }
    }

    /// Marks this fetch as blocking while the returned [`Blocker`] is alive. Moves any
    /// queued read-ahead permit wait to the blocking lane and blocks any shared flight
    /// this fetch is following.
    #[must_use]
    pub fn block(&self) -> Blocker {
        let (promoted, queued, leader) = {
            let mut state = self.lock();
            let prev = self.0.blockers.fetch_add(1, Ordering::AcqRel);
            if prev == 0 {
                state.epoch += 1;
                state.since = Some(tokio::time::Instant::now());
                let leader = state
                    .blocked_leader
                    .is_none()
                    .then(|| {
                        state
                            .following
                            .as_ref()
                            .and_then(|(token, weak)| Some((*token, Self(weak.upgrade()?))))
                    })
                    .flatten();
                (true, state.queued.clone(), leader)
            } else {
                (false, None, None)
            }
        };
        if promoted {
            self.notify_promoted();
            if let Some((weak, id)) = queued
                && let Some(downloads) = weak.upgrade()
            {
                downloads.sync_lane(id, self);
            }
            if let Some((token, leader)) = leader {
                self.attach_leader_blocker(&leader, token);
            }
        }
        Blocker(Some(self.clone()))
    }

    /// Links this fetch to `leader`, a shared flight it joined. While the returned
    /// [`FollowGuard`] is alive, blocking this fetch also blocks `leader`; dropping the
    /// guard (or cancelling this fetch's [`Blocker`]) releases the claim on `leader`.
    ///
    /// A link that would close a follow cycle (`leader` already follows this fetch,
    /// directly or through other flights) is refused, so a claim can never feed back
    /// into itself and outlive the reader that made it.
    #[must_use]
    pub fn follow(&self, leader: &Self) -> FollowGuard {
        if Arc::ptr_eq(&self.0, &leader.0) {
            return FollowGuard(None);
        }
        let linking = FOLLOW_LINKING
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if leader.follows(self) {
            return FollowGuard(None);
        }
        let (token, needs_block, old_leader) = {
            let mut state = self.lock();
            state.follow_token += 1;
            let token = state.follow_token;
            let old = state
                .blocked_leader
                .take()
                .and_then(|(_, weak)| weak.upgrade())
                .map(Self);
            state.following = Some((token, Arc::downgrade(&leader.0)));
            let blocking = self.is_blocking();
            drop(state);
            (token, blocking, old)
        };
        drop(linking);
        // Checked under the lock `mark_connected` drains, so a claim racing this join
        // either sees this follower or is seen here.
        let leader_connected = {
            let mut leader_state = leader.lock();
            if leader.0.connected.load(Ordering::Acquire) {
                true
            } else {
                leader_state
                    .connected_followers
                    .push(Arc::downgrade(&self.0));
                false
            }
        };
        if leader_connected {
            self.mark_connected();
        }
        if let Some(old) = old_leader {
            old.dec_blocker();
        }
        if needs_block {
            self.attach_leader_blocker(leader, token);
        }
        FollowGuard(Some((self.clone(), token)))
    }

    /// Whether this fetch reaches `target` through its chain of followed leaders.
    /// Callers hold the follow linking lock, under which the chain stays acyclic.
    fn follows(&self, target: &Self) -> bool {
        let mut next = self
            .lock()
            .following
            .as_ref()
            .and_then(|(_, weak)| weak.upgrade());
        while let Some(inner) = next {
            if Arc::ptr_eq(&inner, &target.0) {
                return true;
            }
            next = Self(inner)
                .lock()
                .following
                .as_ref()
                .and_then(|(_, weak)| weak.upgrade());
        }
        false
    }

    /// Stops forwarding blocking state to any followed leader and releases any active
    /// claim on that leader.
    pub fn unfollow(&self) {
        let old_leader = {
            let mut state = self.lock();
            state.following = None;
            state
                .blocked_leader
                .take()
                .and_then(|(_, weak)| weak.upgrade())
                .map(Self)
        };
        if let Some(old) = old_leader {
            old.dec_blocker();
        }
    }

    fn unfollow_token(&self, token: u64) {
        let old_leader = {
            let mut state = self.lock();
            if state.following.as_ref().is_some_and(|(t, _)| *t == token) {
                state.following = None;
            }
            if state
                .blocked_leader
                .as_ref()
                .is_some_and(|(t, _)| *t == token)
            {
                state
                    .blocked_leader
                    .take()
                    .and_then(|(_, weak)| weak.upgrade())
                    .map(Self)
            } else {
                None
            }
        };
        if let Some(old) = old_leader {
            old.dec_blocker();
        }
    }

    /// Locks two distinct demands in address order so pair operations cannot deadlock.
    fn lock_pair<'a>(
        first: &'a Self,
        second: &'a Self,
    ) -> (MutexGuard<'a, DemandState>, MutexGuard<'a, DemandState>) {
        if std::ptr::addr_of!(*first.0) < std::ptr::addr_of!(*second.0) {
            let a = first.lock();
            let b = second.lock();
            (a, b)
        } else {
            let b = second.lock();
            let a = first.lock();
            (a, b)
        }
    }

    /// Validates the follower and increments the leader atomically under both state locks
    /// (ordered by address) so a concurrent demotion or unfollow can never transiently
    /// promote the leader, while dropping both locks before touching `Downloads`.
    fn attach_leader_blocker(&self, leader: &Self, token: u64) {
        let mut current = Some((self.clone(), leader.clone(), token));
        while let Some((follower, leader, token)) = current.take() {
            if Arc::ptr_eq(&follower.0, &leader.0) {
                break;
            }
            let leader_weak = Arc::downgrade(&leader.0);
            let (promoted, queued, next_leader) = {
                let (mut follower_state, mut leader_state) = Self::lock_pair(&follower, &leader);
                let valid = follower.is_blocking()
                    && follower_state.blocked_leader.is_none()
                    && follower_state
                        .following
                        .as_ref()
                        .is_some_and(|(t, weak)| *t == token && weak.ptr_eq(&leader_weak));
                if !valid {
                    return;
                }
                follower_state.blocked_leader = Some((token, leader_weak));
                let prev = leader.0.blockers.fetch_add(1, Ordering::AcqRel);
                if prev == 0 {
                    leader_state.epoch += 1;
                    leader_state.since = Some(tokio::time::Instant::now());
                    let next = leader_state
                        .blocked_leader
                        .is_none()
                        .then(|| {
                            leader_state
                                .following
                                .as_ref()
                                .and_then(|(t, weak)| Some((*t, Self(weak.upgrade()?))))
                        })
                        .flatten();
                    (true, leader_state.queued.clone(), next)
                } else {
                    (false, None, None)
                }
            };
            if promoted {
                leader.notify_promoted();
                if let Some((weak, id)) = queued
                    && let Some(downloads) = weak.upgrade()
                {
                    downloads.sync_lane(id, &leader);
                }
                if let Some((next_token, next)) = next_leader {
                    current = Some((leader, next, next_token));
                }
            }
        }
    }

    fn dec_blocker(&self) {
        let (demoted, queued, old_leader) = {
            let mut state = self.lock();
            let prev = self.0.blockers.fetch_sub(1, Ordering::AcqRel);
            if prev == 1 {
                let leader = state
                    .blocked_leader
                    .take()
                    .and_then(|(_, weak)| weak.upgrade())
                    .map(Self);
                (true, state.queued.clone(), leader)
            } else {
                (false, None, None)
            }
        };
        if demoted {
            if let Some((weak, id)) = queued
                && let Some(downloads) = weak.upgrade()
            {
                downloads.sync_lane(id, self);
            }
            if let Some(leader) = old_leader {
                leader.dec_blocker();
            }
        }
    }

    fn lock(&self) -> MutexGuard<'_, DemandState> {
        self.0.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[derive(Debug)]
struct Waiter {
    /// Non-zero for stream waiters tracked by a [`Demand`] so [`Downloads::sync_lane`]
    /// can move them between `readahead` and `blocking`.
    id: u64,
    weight: usize,
    blocking_weight: usize,
    readahead_weight: usize,
    tx: oneshot::Sender<Permit>,
}

#[derive(Debug)]
struct Lanes {
    capacity: usize,
    reserve: usize,
    held: usize,
    next_id: u64,
    blocking: VecDeque<Waiter>,
    readahead: VecDeque<Waiter>,
    background: VecDeque<Waiter>,
}

impl Lanes {
    const fn free(&self) -> usize {
        self.capacity.saturating_sub(self.held)
    }

    const fn background_cap(&self) -> usize {
        self.capacity.saturating_sub(self.reserve)
    }

    const fn background_free(&self) -> usize {
        self.background_cap().saturating_sub(self.held)
    }

    fn clamp_weight(&self, lane: Lane, weight: usize) -> usize {
        let cap = match lane {
            Lane::Blocking | Lane::ReadAhead => self.capacity.max(1),
            Lane::Background => self.background_cap().max(1),
        };
        weight.clamp(1, cap)
    }

    fn prune_fronts(&mut self) {
        for lane in [
            &mut self.blocking,
            &mut self.readahead,
            &mut self.background,
        ] {
            while lane.front().is_some_and(|w| w.tx.is_closed()) {
                lane.pop_front();
            }
        }
    }

    /// Read-only check used by `can_acquire` so snapshots never mutate queues or strand
    /// lighter waiters behind a cancelled front entry.
    fn has_live_ahead(&self, lane: Lane) -> bool {
        let live = |q: &VecDeque<Waiter>| q.iter().any(|w| !w.tx.is_closed());
        match lane {
            Lane::Blocking => live(&self.blocking),
            Lane::ReadAhead => live(&self.blocking) || live(&self.readahead),
            Lane::Background => {
                live(&self.blocking) || live(&self.readahead) || live(&self.background)
            }
        }
    }

    fn can_admit(&self, lane: Lane, weight: usize) -> bool {
        match lane {
            Lane::Blocking => self.blocking.is_empty() && self.free() >= weight,
            Lane::ReadAhead => {
                self.blocking.is_empty() && self.readahead.is_empty() && self.free() >= weight
            }
            Lane::Background => {
                self.background_cap() > 0
                    && self.blocking.is_empty()
                    && self.readahead.is_empty()
                    && self.background.is_empty()
                    && self.background_free() >= weight
            }
        }
    }

    /// [`free`](Self::free) for a fetch its reader already waits for, which may go a
    /// quarter over the capacity. After a seek, replies nobody wants any more hold their
    /// slots until they are drained. Connection limits still hold.
    const fn reader_free(&self) -> usize {
        self.capacity
            .saturating_add(self.capacity / 4)
            .saturating_sub(self.held)
    }

    fn can_exceed(&self, lane: Lane, weight: usize) -> bool {
        lane == Lane::Blocking && self.blocking.is_empty() && self.reader_free() >= weight
    }

    /// The slots the oldest blocking waiter takes, if it fits. Hedges and fetches without
    /// a demand have no id and stay within the capacity. Its reader may have left a moment
    /// ago, before `sync_lane` ran. That is the same as leaving right after the grant.
    fn blocking_fit(&self, front: &Waiter) -> Option<usize> {
        let free = if front.id == 0 {
            self.free()
        } else {
            self.reader_free()
        };
        let need = front.weight.clamp(1, self.capacity.max(1));
        (need <= free).then_some(need)
    }

    fn can_dispatch_front(&self) -> bool {
        if let Some(front) = self.blocking.front() {
            return self.blocking_fit(front).is_some();
        }
        if let Some(front) = self.readahead.front() {
            return front.weight.clamp(1, self.capacity.max(1)) <= self.free();
        }
        if let Some(front) = self.background.front() {
            let bg_cap = self.background_cap();
            return bg_cap > 0 && front.weight.clamp(1, bg_cap) <= self.background_free();
        }
        false
    }

    fn pop_next(&mut self) -> Option<(usize, oneshot::Sender<Permit>)> {
        self.prune_fronts();
        if let Some(front) = self.blocking.front() {
            let need = self.blocking_fit(front)?;
            let waiter = self.blocking.pop_front().expect("front was just checked");
            self.held += need;
            return Some((need, waiter.tx));
        }
        if let Some(front) = self.readahead.front() {
            let need = front.weight.clamp(1, self.capacity.max(1));
            if need <= self.free() {
                let waiter = self.readahead.pop_front().expect("front was just checked");
                self.held += need;
                return Some((need, waiter.tx));
            }
            return None;
        }
        if let Some(front) = self.background.front() {
            let bg_cap = self.background_cap();
            if bg_cap == 0 {
                return None;
            }
            let need = front.weight.clamp(1, bg_cap);
            if need <= self.background_free() {
                let waiter = self.background.pop_front().expect("front was just checked");
                self.held += need;
                return Some((need, waiter.tx));
            }
        }
        None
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

/// Drops a cancelled waiter's receiver before checking whether free slots should be
/// handed to eligible waiters behind it (e.g. a cancelled heavy waiter).
struct AcquireCancel<'a> {
    downloads: &'a Arc<Downloads>,
    rx: Option<oneshot::Receiver<Permit>>,
    queued: Option<(&'a Demand, u64)>,
}

impl Drop for AcquireCancel<'_> {
    fn drop(&mut self) {
        if let Some((demand, id)) = self.queued.take() {
            let mut state = demand.lock();
            if state
                .queued
                .as_ref()
                .is_some_and(|(w, qid)| *qid == id && w.as_ptr() == Arc::as_ptr(self.downloads))
            {
                state.queued = None;
            }
        }
        if let Some(rx) = self.rx.take() {
            drop(rx);
            // Always under the `lanes` lock, never behind a lock-free "is a slot free"
            // check: a `release` that runs at the same time and misses this waiter's
            // closed receiver must be followed by this pass, or the waiter behind waits
            // with a free slot.
            Arc::clone(self.downloads).release(0);
        }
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

    /// The budget this permit belongs to and the weight it holds.
    pub(crate) fn budget_and_slots(&self) -> Option<(&Arc<Downloads>, usize)> {
        self.0.as_ref().map(|owner| (owner, self.1))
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
        Self::with_reserve(permits, 0)
    }

    #[must_use]
    pub(crate) fn with_reserve(permits: usize, reserve: usize) -> Arc<Self> {
        Arc::new(Self {
            lanes: Mutex::new(Lanes {
                capacity: permits,
                reserve,
                held: 0,
                next_id: 1,
                blocking: VecDeque::new(),
                readahead: VecDeque::new(),
                background: VecDeque::new(),
            }),
        })
    }

    /// Updates effective capacity and playback headroom reserve (for example when a pool
    /// throttles or regrows) without waking waiters. Returns `true` if room increased;
    /// callers must call [`wake_waiters`](Self::wake_waiters) after releasing any outer lock.
    pub(crate) fn update_limits(&self, capacity: usize, reserve: usize) -> bool {
        let mut lanes = self.lock();
        if lanes.capacity == capacity && lanes.reserve == reserve {
            return false;
        }
        let grew = capacity > lanes.capacity || reserve < lanes.reserve;
        lanes.capacity = capacity;
        lanes.reserve = reserve;
        grew
    }

    /// Wakes waiters that may now fit after [`update_limits`](Self::update_limits) grew room.
    pub(crate) fn wake_waiters(self: &Arc<Self>) {
        Arc::clone(self).release(0);
    }

    /// Slots nobody holds.
    #[must_use]
    pub fn available_permits(&self) -> usize {
        self.lock().free()
    }

    /// Every slot, held or not.
    #[must_use]
    pub fn total_permits(&self) -> usize {
        self.lock().capacity
    }

    /// Slots available to background requests (excludes reserved playback headroom).
    #[must_use]
    pub fn background_available_permits(&self) -> usize {
        self.lock().background_free()
    }

    /// Total slots usable by background requests (excludes reserved playback headroom).
    #[must_use]
    pub fn background_total_permits(&self) -> usize {
        self.lock().background_cap()
    }

    /// Whether any permit from this budget is currently held.
    pub(crate) fn has_held(&self) -> bool {
        self.lock().held > 0
    }

    /// `(background_free, can_admit_background_1, background_total)` read under one lock.
    pub(crate) fn background_snapshot(&self) -> (usize, bool, usize) {
        let lanes = self.lock();
        let cap = lanes.background_cap();
        let free = lanes.background_free();
        let admits = cap > 0 && !lanes.has_live_ahead(Lane::Background) && free >= 1;
        drop(lanes);
        (free, admits, cap)
    }

    /// Whether [`Self::acquire`] would admit a request in `lane` right now. A read-only
    /// snapshot, not a reservation.
    pub(crate) fn can_acquire(&self, lane: Lane, weight: usize) -> bool {
        self.can_acquire_with_held(lane, weight, 0)
    }

    /// Like [`Self::can_acquire`], treating `released` weight already held by the caller
    /// on this budget as available once dropped before re-acquiring.
    pub(crate) fn can_acquire_with_held(&self, lane: Lane, weight: usize, released: usize) -> bool {
        let lanes = self.lock();
        let weight = lanes.clamp_weight(lane, weight);
        let held_after = lanes.held.saturating_sub(released);
        match lane {
            Lane::Blocking | Lane::ReadAhead => {
                !lanes.has_live_ahead(lane) && lanes.capacity.saturating_sub(held_after) >= weight
            }
            Lane::Background => {
                lanes.background_cap() > 0
                    && !lanes.has_live_ahead(lane)
                    && lanes.background_cap().saturating_sub(held_after) >= weight
            }
        }
    }

    /// An early duplicate never queues, overtakes a stream waiter, or takes the
    /// slots that would admit one more maximum-weight blocking read.
    pub(crate) fn try_spare(self: &Arc<Self>, weight: usize, headroom: usize) -> Option<Permit> {
        let mut lanes = self.lock();
        if lanes.has_live_ahead(Lane::ReadAhead) || lanes.free().saturating_sub(headroom) < weight {
            return None;
        }
        lanes.held += weight;
        drop(lanes);
        Some(Permit(Some(Arc::clone(self)), weight))
    }

    /// A diagnostic request's slots: background slots only, never queued behind or
    /// overtaking any waiter, and leaving `headroom` slots free for playback.
    pub(crate) fn try_reserve(self: &Arc<Self>, weight: usize, headroom: usize) -> Option<Permit> {
        let mut lanes = self.lock();
        let weight = lanes.clamp_weight(Lane::Background, weight);
        if lanes.has_live_ahead(Lane::Background)
            || lanes.background_cap() == 0
            || lanes.background_free() < weight
            || lanes.free().saturating_sub(weight) < headroom
        {
            return None;
        }
        lanes.held += weight;
        drop(lanes);
        Some(Permit(Some(Arc::clone(self)), weight))
    }

    /// Waits for `weight` slots (capped at the total); blocking stream waiters are served
    /// before read-ahead waiters, and all stream waiters before background ones, each
    /// lane strictly in order.
    /// Cancel-safe: slots granted to a waiter that left are handed on, and cancelling a
    /// waiter while slots are free immediately dispatches eligible waiters behind it.
    pub(crate) async fn acquire(
        self: &Arc<Self>,
        request: Request<'_>,
        weight: usize,
    ) -> Option<Permit> {
        self.acquire_weighted(request, weight, weight).await
    }

    /// Like [`Self::acquire`], using `readahead_weight` while a stream request sits in
    /// the read-ahead lane and switching to `blocking_weight` if it promotes to blocking.
    pub(crate) async fn acquire_weighted(
        self: &Arc<Self>,
        request: Request<'_>,
        blocking_weight: usize,
        readahead_weight: usize,
    ) -> Option<Permit> {
        let (rx, wake, queued) = {
            let mut lanes = self.lock();
            lanes.prune_fronts();
            let mut lane = match request {
                Request::Blocking => Lane::Blocking,
                Request::Stream(demand) if demand.is_blocking() => Lane::Blocking,
                Request::Stream(_) => Lane::ReadAhead,
                Request::Background => Lane::Background,
            };
            let unramped = matches!(request, Request::Stream(demand) if demand.is_unramped());
            let raw_weight = |lane: Lane, unramped: bool| match lane {
                Lane::ReadAhead if !unramped => readahead_weight,
                Lane::Blocking | Lane::ReadAhead | Lane::Background => blocking_weight,
            };
            // Hedges and fetches without a demand stay within the capacity.
            let admits = |lanes: &Lanes, lane: Lane, weight: usize| {
                lanes.can_admit(lane, weight)
                    || (matches!(request, Request::Stream(_)) && lanes.can_exceed(lane, weight))
            };
            let mut weight = lanes.clamp_weight(lane, raw_weight(lane, unramped));
            if admits(&lanes, lane, weight) {
                lanes.held += weight;
                drop(lanes);
                return Some(Permit(Some(Arc::clone(self)), weight));
            }
            let mut id = 0;
            let mut queued = None;
            let mut active_raw = raw_weight(lane, unramped);
            if let Request::Stream(demand) = request {
                // Lock order is strictly `lanes` -> `demand.state`. `Demand::block`,
                // `dec_blocker` and `unramp` drop `demand.state` before `sync_lane`.
                let mut state = demand.lock();
                lane = if demand.is_blocking() {
                    Lane::Blocking
                } else {
                    Lane::ReadAhead
                };
                active_raw = raw_weight(lane, demand.is_unramped());
                weight = lanes.clamp_weight(lane, active_raw);
                if admits(&lanes, lane, weight) {
                    lanes.held += weight;
                    drop(state);
                    drop(lanes);
                    return Some(Permit(Some(Arc::clone(self)), weight));
                }
                id = lanes.next_id;
                lanes.next_id += 1;
                state.queued = Some((Arc::downgrade(self), id));
                queued = Some((demand, id));
                drop(state);
            }
            let (tx, rx) = oneshot::channel();
            let queue = lanes.queue_mut(lane);
            sweep(queue);
            queue.push_back(Waiter {
                id,
                weight: active_raw,
                blocking_weight,
                readahead_weight,
                tx,
            });
            let wake = lanes.can_dispatch_front();
            drop(lanes);
            (rx, wake, queued)
        };
        if wake {
            Arc::clone(self).release(0);
        }
        let mut cancel = AcquireCancel {
            downloads: self,
            rx: Some(rx),
            queued,
        };
        let permit = cancel.rx.as_mut().expect("just set").await.ok();
        cancel.rx = None;
        permit
    }

    /// Moves a queued stream waiter between `readahead` and `blocking` (or updates its
    /// read-ahead weight after [`Demand::unramp`]) to match `demand`'s current state, and
    /// hands out any free slots now usable.
    fn sync_lane(self: Arc<Self>, id: u64, demand: &Demand) {
        let mut lanes = self.lock();
        // Lock order is strictly `lanes` -> `demand.state`. Reading `is_blocking()` and
        // `is_unramped()` under `demand.lock()` serializes against concurrent state changes.
        let (blocking, unramped) = {
            let _state = demand.lock();
            (demand.is_blocking(), demand.is_unramped())
        };
        let ra_weight = |w: &Waiter| {
            if unramped {
                w.blocking_weight
            } else {
                w.readahead_weight
            }
        };
        let changed = if blocking {
            if let Some(idx) = lanes.readahead.iter().position(|w| w.id == id) {
                let mut waiter = lanes.readahead.remove(idx).expect("index was just found");
                if !waiter.tx.is_closed() {
                    waiter.weight = waiter.blocking_weight;
                    sweep(&mut lanes.blocking);
                    lanes.blocking.push_back(waiter);
                }
                true
            } else {
                false
            }
        } else if let Some(idx) = lanes.blocking.iter().position(|w| w.id == id) {
            let mut waiter = lanes.blocking.remove(idx).expect("index was just found");
            if !waiter.tx.is_closed() {
                waiter.weight = ra_weight(&waiter);
                sweep(&mut lanes.readahead);
                lanes.readahead.push_back(waiter);
            }
            true
        } else if let Some(waiter) = lanes.readahead.iter_mut().find(|w| w.id == id) {
            let target = ra_weight(waiter);
            if waiter.weight == target {
                false
            } else {
                waiter.weight = target;
                true
            }
        } else {
            false
        };
        drop(lanes);
        if changed {
            self.release(0);
        }
    }

    fn release(self: Arc<Self>, weight: usize) {
        let mut returned = weight;
        loop {
            let next = {
                let mut guard = self.lock();
                guard.held = guard.held.saturating_sub(returned);
                guard.pop_next()
            };
            let Some((slots, tx)) = next else {
                return;
            };
            returned = match tx.send(Permit(Some(Arc::clone(&self)), slots)) {
                Ok(()) => 0,
                // That waiter left; disarm so its slots are handed on here, not recursively.
                Err(mut permit) => {
                    permit.0 = None;
                    slots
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
    async fn spare_admission_leaves_headroom_and_respects_both_stream_queues() {
        let downloads = Downloads::new(6);
        assert!(downloads.try_spare(3, 4).is_none());
        let spare = downloads.try_spare(2, 4).unwrap();
        assert_eq!(downloads.available_permits(), 4);
        let head = downloads.acquire(Request::Blocking, 4).await.unwrap();
        assert_eq!(downloads.available_permits(), 0);
        drop((spare, head));

        let demand = Demand::read_ahead();
        for lane in [Request::Blocking, Request::Stream(&demand)] {
            let held = downloads.acquire(Request::Blocking, 2).await.unwrap();
            let mut waiter = Box::pin(downloads.acquire(lane, 5));
            assert!(
                std::future::poll_fn(|cx| std::task::Poll::Ready(waiter.as_mut().poll(cx)))
                    .await
                    .is_pending()
            );
            assert!(downloads.try_spare(1, 1).is_none());
            drop(waiter);
            let spare = downloads.try_spare(1, 1).unwrap();
            drop((held, spare));
            assert_eq!(downloads.available_permits(), 6);
        }
    }

    #[tokio::test]
    async fn only_a_fetch_its_reader_waits_for_goes_over_the_capacity() {
        let downloads = Downloads::new(8);
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        let mut now = |request, weight| {
            let mut acquire = std::pin::pin!(downloads.acquire(request, weight));
            match acquire.as_mut().poll(&mut cx) {
                std::task::Poll::Ready(permit) => permit,
                std::task::Poll::Pending => None,
            }
        };
        let abandoned = now(Request::Blocking, 8).unwrap();
        let (ahead, second, third) = (Demand::read_ahead(), Demand::blocking(), Demand::blocking());
        assert!(now(Request::Stream(&ahead), 1).is_none(), "read-ahead");
        assert!(now(Request::Blocking, 1).is_none(), "a hedge");
        assert!(now(Request::Background, 1).is_none(), "an import");
        let _reader = ahead.block();
        let first = now(Request::Stream(&ahead), 1).expect("a seek goes over");
        let second = now(Request::Stream(&second), 1).unwrap();
        assert!(
            now(Request::Stream(&third), 1).is_none(),
            "two slots are a quarter of the capacity"
        );
        assert_eq!(downloads.available_permits(), 0);
        // What it borrowed is paid back before anything else is admitted.
        drop(first);
        assert!(now(Request::Blocking, 1).is_none());
        drop(abandoned);
        assert_eq!(downloads.available_permits(), 7);
        drop(second);
        assert_eq!(downloads.available_permits(), 8);
    }

    /// The same rule for a fetch that was queued before its reader got there.
    #[tokio::test]
    async fn a_queued_fetch_goes_over_the_capacity_once_its_reader_waits() {
        let downloads = Downloads::new(8);
        let held = downloads.acquire(Request::Blocking, 8).await.unwrap();
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        let demands = [(); 3].map(|()| Demand::read_ahead());
        let mut waiting: Vec<_> = demands
            .iter()
            .map(|demand| Box::pin(downloads.acquire(Request::Stream(demand), 1)))
            .collect();
        for waiter in &mut waiting {
            assert!(waiter.as_mut().poll(&mut cx).is_pending(), "read-ahead");
        }
        let _readers = demands.each_ref().map(Demand::block);
        let mut admitted: Vec<_> = waiting
            .iter_mut()
            .map(|waiter| waiter.as_mut().poll(&mut cx))
            .collect();
        assert!(admitted[0].is_ready() && admitted[1].is_ready());
        assert!(admitted[2].is_pending(), "a quarter is two slots");
        // A hedge behind them stays within the capacity.
        admitted.clear();
        let mut hedge = Box::pin(downloads.acquire(Request::Blocking, 1));
        assert!(waiting[2].as_mut().poll(&mut cx).is_ready());
        assert!(hedge.as_mut().poll(&mut cx).is_pending());
        drop(held);
        assert!(hedge.await.is_some());
    }

    #[tokio::test]
    async fn a_reader_does_not_go_over_the_capacity_past_an_older_one() {
        let downloads = Downloads::new(8);
        let held = downloads.acquire(Request::Blocking, 8).await.unwrap();
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        let (older, newer) = (Demand::blocking(), Demand::blocking());
        let mut older = Box::pin(downloads.acquire(Request::Stream(&older), 3));
        assert!(older.as_mut().poll(&mut cx).is_pending(), "3 do not fit");
        let mut newer = Box::pin(downloads.acquire(Request::Stream(&newer), 1));
        assert!(newer.as_mut().poll(&mut cx).is_pending(), "it queues");
        drop(held);
        let (older, newer) = (older.await.unwrap(), newer.await.unwrap());
        drop((older, newer));
        assert_eq!(downloads.available_permits(), 8);
    }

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

    fn assert_pending<F: std::future::Future>(mut fut: std::pin::Pin<&mut F>) {
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(
            fut.as_mut().poll(&mut cx).is_pending(),
            "future must remain pending"
        );
    }

    #[tokio::test]
    async fn blocking_waiters_overtake_read_ahead_while_preserving_lane_fifo() {
        let timeout = std::time::Duration::from_secs(1);
        let downloads = Downloads::new(1);
        let held = downloads.acquire(Request::Background, 1).await;

        // Poll each acquire to `Pending` in order so enqueue order is deterministic.
        let ra1_demand = Demand::read_ahead();
        let mut ra1 = std::pin::pin!(downloads.acquire(Request::Stream(&ra1_demand), 1));
        assert_pending(ra1.as_mut());

        let ra2_demand = Demand::read_ahead();
        let mut ra2 = std::pin::pin!(downloads.acquire(Request::Stream(&ra2_demand), 1));
        assert_pending(ra2.as_mut());

        let mut background = std::pin::pin!(downloads.acquire(Request::Background, 1));
        assert_pending(background.as_mut());

        let mut b1 = std::pin::pin!(downloads.acquire(Request::Blocking, 1));
        assert_pending(b1.as_mut());

        let b2_demand = Demand::blocking();
        let mut b2 = std::pin::pin!(downloads.acquire(Request::Stream(&b2_demand), 1));
        assert_pending(b2.as_mut());

        drop(held);
        let b1 = tokio::time::timeout(timeout, b1.as_mut())
            .await
            .expect("first blocking waiter goes before read-ahead");
        assert!(b1.is_some());
        assert_pending(b2.as_mut());
        assert_pending(ra1.as_mut());
        assert_pending(ra2.as_mut());
        assert_pending(background.as_mut());

        drop(b1);
        let b2 = tokio::time::timeout(timeout, b2.as_mut())
            .await
            .expect("blocking waiters stay FIFO");
        assert!(b2.is_some());
        assert_pending(ra1.as_mut());
        assert_pending(ra2.as_mut());
        assert_pending(background.as_mut());

        drop(b2);
        let ra1 = tokio::time::timeout(timeout, ra1.as_mut())
            .await
            .expect("read-ahead goes after blocking and FIFO");
        assert!(ra1.is_some());
        assert_pending(ra2.as_mut());
        assert_pending(background.as_mut());

        drop(ra1);
        let ra2 = tokio::time::timeout(timeout, ra2.as_mut())
            .await
            .expect("second read-ahead goes next");
        assert!(ra2.is_some());
        assert_pending(background.as_mut());

        drop(ra2);
        let background = tokio::time::timeout(timeout, background.as_mut())
            .await
            .expect("background goes last");
        assert!(background.is_some());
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
        let _blocker = second_demand.block();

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
    async fn dropping_last_blocker_demotes_queued_waiter_below_live_blocking_work() {
        let downloads = Downloads::new(1);
        let held = downloads.acquire(Request::Background, 1).await;

        let shared_demand = Demand::read_ahead();
        let shared = tokio::spawn({
            let d = Arc::clone(&downloads);
            let demand = shared_demand.clone();
            async move { d.acquire(Request::Stream(&demand), 1).await }
        });
        tokio::task::yield_now().await;

        let b1 = shared_demand.block();
        let b2 = shared_demand.block();
        drop(b1);
        assert!(
            shared_demand.is_blocking(),
            "second blocker keeps the demand blocking"
        );
        drop(b2);
        assert!(
            !shared_demand.is_blocking(),
            "dropping the last blocker demotes back to read-ahead"
        );

        let live = tokio::spawn({
            let d = Arc::clone(&downloads);
            async move { d.acquire(Request::Blocking, 1).await }
        });
        tokio::task::yield_now().await;

        drop(held);
        let live = live.await.unwrap();
        assert!(
            live.is_some(),
            "live blocking waiter goes before demoted read-ahead"
        );
        assert!(!shared.is_finished());

        drop(live);
        drop(shared.await.unwrap());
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
        let _blocker = promoted_demand.block();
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

        let _blocker = heavy_demand.block();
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

        let _blocker = light_demand.block();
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
    async fn cancelling_a_heavy_waiter_serves_lighter_waiters_even_after_can_acquire() {
        let downloads = Downloads::new(4);
        let held = downloads.acquire(Request::Background, 2).await;

        let heavy = tokio::spawn({
            let d = Arc::clone(&downloads);
            async move { d.acquire(Request::Blocking, 4).await }
        });
        tokio::task::yield_now().await;

        let light = tokio::spawn({
            let d = Arc::clone(&downloads);
            async move { d.acquire(Request::Blocking, 1).await }
        });
        tokio::task::yield_now().await;
        assert!(!light.is_finished());

        heavy.abort();
        let _ = heavy.await;

        // Even with a capacity check and another acquire, `light` already received a free slot.
        let _ = downloads.can_acquire(Lane::Blocking, 1);
        let light = tokio::time::timeout(std::time::Duration::from_secs(1), light)
            .await
            .expect("cancelling the heavy waiter unblocks the lighter waiter immediately")
            .unwrap();
        assert!(light.is_some());
        let another = downloads.acquire(Request::Blocking, 1).await;
        assert!(another.is_some());
        assert_eq!(downloads.available_permits(), 0);

        drop((light, another, held));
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

        let _blocker = cancelled_demand.block();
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
    async fn following_demand_promotes_and_demotes_its_leader_without_leaking_cycles() {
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

        // Dropping the FollowGuard before blocking prevents promotion.
        let unfollowed = Demand::read_ahead();
        let guard = unfollowed.follow(&leader_demand);
        drop(guard);
        let _unfollowed_blocker = unfollowed.block();
        assert!(!leader_demand.is_blocking());

        // Blocking a follower promotes the leader; dropping its blocker demotes it back.
        let transient = Demand::read_ahead();
        let _transient_follow = transient.follow(&leader_demand);
        let transient_blocker = transient.block();
        assert!(leader_demand.is_blocking());
        drop(transient_blocker);
        assert!(!leader_demand.is_blocking());

        let follower = Demand::read_ahead();
        let _follower_guard = follower.follow(&leader_demand);
        let _follower_blocker = follower.block();

        drop(held);
        let leader = leader.await.unwrap();
        assert!(leader.is_some(), "follower promotion promotes the leader");
        assert!(!older.is_finished());

        drop(leader);
        drop(older.await.unwrap());
        assert_eq!(downloads.available_permits(), 1, "no slot leaked");

        // A link closing a follow cycle is refused, so a claim cannot feed back into
        // itself; weak links mean dropping everything leaks nothing.
        let a = Demand::read_ahead();
        let b = Demand::read_ahead();
        let c = Demand::read_ahead();
        let weak_a = Arc::downgrade(&a.0);
        let weak_b = Arc::downgrade(&b.0);
        let ga = a.follow(&b);
        let gb = b.follow(&a);
        let gc = b.follow(&c);
        let gca = c.follow(&a);
        let blocker = a.block();
        assert!(
            b.is_blocking() && c.is_blocking(),
            "claim reaches every leader"
        );
        drop(blocker);
        assert!(
            !a.is_blocking() && !b.is_blocking() && !c.is_blocking(),
            "no claim outlives the reader"
        );
        drop((ga, gb, gc, gca, a, b, c));
        assert!(weak_a.upgrade().is_none(), "no Arc cycle on a");
        assert!(weak_b.upgrade().is_none(), "no Arc cycle on b");
    }

    #[test]
    fn superseded_follow_guard_does_not_release_newer_leader_and_epochs_advance_on_demotion() {
        let follower = Demand::read_ahead();
        let first_leader = Demand::read_ahead();
        let second_leader = Demand::read_ahead();

        let _blocker = follower.block();
        let first_guard = follower.follow(&first_leader);
        assert!(first_leader.is_blocking());

        let second_guard = follower.follow(&second_leader);
        assert!(!first_leader.is_blocking());
        assert!(second_leader.is_blocking());

        // Dropping the superseded guard must not release the newer follow's claim.
        drop(first_guard);
        assert!(second_leader.is_blocking());

        // Dropping the newest guard releases the newer leader.
        drop(second_guard);
        assert!(!second_leader.is_blocking());

        // Epoch stays unchanged across overlapping blockers and advances after demotion.
        let demand = Demand::read_ahead();
        assert_eq!(demand.blocking_epoch(), None);
        let b1 = demand.block();
        let e1 = demand.blocking_epoch().unwrap();
        let b2 = demand.block();
        assert_eq!(demand.blocking_epoch(), Some(e1));
        drop(b1);
        assert_eq!(demand.blocking_epoch(), Some(e1));
        drop(b2);
        assert_eq!(demand.blocking_epoch(), None);
        let b3 = demand.block();
        assert!(demand.blocking_epoch().unwrap() > e1);
        drop(b3);
    }

    #[tokio::test]
    async fn follow_relays_connection_claim_before_and_after_join() {
        let already = Demand::read_ahead();
        already.mark_connected();
        let late_joiner = Demand::read_ahead();
        let _g1 = late_joiner.follow(&already);
        tokio::time::timeout(
            std::time::Duration::from_millis(50),
            late_joiner.wait_connected(),
        )
        .await
        .expect("joiner sees a leader's prior connection claim at once");

        let pending = Demand::read_ahead();
        let early_joiner = Demand::read_ahead();
        let _g2 = early_joiner.follow(&pending);
        let waiter = tokio::spawn({
            let j = early_joiner.clone();
            async move { j.wait_connected().await }
        });
        tokio::task::yield_now().await;
        assert!(
            !waiter.is_finished(),
            "gate stays closed until leader claims"
        );

        pending.mark_connected();
        tokio::time::timeout(std::time::Duration::from_millis(50), waiter)
            .await
            .expect("leader's claim unblocks joiners")
            .unwrap();
    }

    #[tokio::test]
    async fn released_gate_opens_own_waiters_but_is_not_relayed_to_joiners() {
        let leader = Demand::read_ahead();
        let joiner = Demand::read_ahead();
        let _guard = joiner.follow(&leader);
        let joiner_waiter = tokio::spawn({
            let joiner = joiner.clone();
            async move { joiner.wait_connected().await }
        });

        // The leader's task ends while its shared flight still waits for a permit.
        leader.release_gate();
        tokio::time::timeout(
            std::time::Duration::from_millis(50),
            leader.wait_connected(),
        )
        .await
        .expect("the ended task's own gate opens");
        tokio::task::yield_now().await;
        assert!(
            !joiner_waiter.is_finished(),
            "a released gate is not a connection claim for joiners"
        );
        let late_joiner = Demand::read_ahead();
        let _late_guard = late_joiner.follow(&leader);
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_millis(20),
                late_joiner.wait_connected()
            )
            .await
            .is_err(),
            "a later joiner does not take a released gate as a claim"
        );

        // The surviving flight then claims a connection.
        leader.mark_connected();
        tokio::time::timeout(std::time::Duration::from_millis(50), joiner_waiter)
            .await
            .expect("the flight's claim unblocks joiners")
            .unwrap();
    }

    #[tokio::test]
    async fn headroom_reserve_keeps_permits_for_playback() {
        let downloads = Downloads::with_reserve(8, 2);
        let mut bg = Vec::new();
        for _ in 0..6 {
            bg.push(downloads.acquire(Request::Background, 1).await.unwrap());
        }
        assert_eq!(downloads.available_permits(), 2);
        assert_eq!(downloads.background_available_permits(), 0);
        assert!(downloads.can_acquire(Lane::Blocking, 2));

        let extra_bg = tokio::spawn({
            let d = Arc::clone(&downloads);
            async move { d.acquire(Request::Background, 1).await }
        });
        tokio::task::yield_now().await;
        assert!(
            !extra_bg.is_finished(),
            "background cannot consume reserved headroom permits"
        );

        let stream = downloads.acquire(Request::Blocking, 2).await;
        assert!(stream.is_some(), "playback uses reserved permits");
        assert_eq!(downloads.available_permits(), 0);

        drop(stream);
        assert_eq!(downloads.available_permits(), 2, "headroom stays reserved");
        assert!(!extra_bg.is_finished(), "headroom stays reserved");
        bg.pop();
        let extra = tokio::time::timeout(std::time::Duration::from_millis(200), extra_bg)
            .await
            .expect("background waiter wakes once a background permit returns")
            .unwrap();
        assert!(extra.is_some());
        drop(extra);
        drop(bg);
        assert_eq!(downloads.available_permits(), 8, "no slot leaked");
        assert_eq!(downloads.background_available_permits(), 6);
    }

    #[tokio::test]
    async fn background_snapshot_reports_blocked_behind_heavy_playback_waiter() {
        let downloads = Downloads::with_reserve(8, 0);
        let held = downloads.acquire(Request::Blocking, 6).await.unwrap();
        assert_eq!(downloads.background_snapshot(), (2, true, 8));

        let heavy_stream = tokio::spawn({
            let d = Arc::clone(&downloads);
            async move { d.acquire(Request::Blocking, 4).await }
        });
        tokio::task::yield_now().await;
        assert!(
            !heavy_stream.is_finished(),
            "weight-4 playback waits while only 2 slots are free"
        );
        // Two slots are free, but background cannot overtake the queued blocking waiter.
        assert_eq!(downloads.background_snapshot(), (2, false, 8));

        drop(held);
        let stream = tokio::time::timeout(std::time::Duration::from_millis(200), heavy_stream)
            .await
            .expect("heavy playback waiter acquires once held slots return")
            .unwrap()
            .unwrap();
        assert_eq!(downloads.background_snapshot(), (4, true, 8));
        drop(stream);
    }

    #[tokio::test]
    async fn queued_demand_is_cleared_after_permit_grant_and_cancel() {
        let downloads = Downloads::new(1);
        let held = downloads.acquire(Request::Blocking, 1).await.unwrap();

        // Grant path: once a queued stream waiter gets its permit, `queued` is cleared.
        let demand = Demand::read_ahead();
        let waiter = tokio::spawn({
            let downloads = Arc::clone(&downloads);
            let demand = demand.clone();
            async move { downloads.acquire(Request::Stream(&demand), 1).await }
        });
        tokio::time::timeout(std::time::Duration::from_millis(200), async {
            while demand.lock().queued.is_none() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("waiter queues while the sole permit is held");

        drop(held);
        let permit = tokio::time::timeout(std::time::Duration::from_millis(200), waiter)
            .await
            .expect("queued waiter receives the released permit")
            .unwrap()
            .expect("downloads stays open");
        assert!(
            demand.lock().queued.is_none(),
            "DemandState::queued must be cleared once the permit is granted"
        );

        // Cancel path: dropping a queued acquire future also clears `queued`.
        let cancelled_demand = Demand::read_ahead();
        let mut cancel_fut = Box::pin(downloads.acquire(Request::Stream(&cancelled_demand), 1));
        tokio::select! {
            biased;
            _ = &mut cancel_fut => panic!("permit is still held"),
            () = tokio::task::yield_now() => {}
        }
        assert!(cancelled_demand.lock().queued.is_some());
        drop(cancel_fut);
        assert!(
            cancelled_demand.lock().queued.is_none(),
            "DemandState::queued must be cleared when a queued acquire is cancelled"
        );
        drop(permit);
    }

    #[tokio::test]
    async fn weighted_waiter_switches_weight_on_promotion_and_demotion() {
        let downloads = Downloads::new(4);
        let held = downloads.acquire(Request::Blocking, 3).await.unwrap();
        assert_eq!(downloads.available_permits(), 1);

        // Read-ahead weight 4 queues while only 1 slot is free; promotion to blocking
        // drops the weight to 1 and dispatches immediately.
        let demand = Demand::read_ahead();
        let waiter = tokio::spawn({
            let downloads = Arc::clone(&downloads);
            let demand = demand.clone();
            async move {
                downloads
                    .acquire_weighted(Request::Stream(&demand), 1, 4)
                    .await
            }
        });
        tokio::time::timeout(std::time::Duration::from_millis(200), async {
            while demand.lock().queued.is_none() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("read-ahead waiter queues when fewer than readahead_weight slots are free");
        assert!(!waiter.is_finished());

        let blocker = demand.block();
        let permit = tokio::time::timeout(std::time::Duration::from_millis(200), waiter)
            .await
            .expect("promoting to blocking switches weight to 1 and acquires immediately")
            .unwrap()
            .unwrap();
        assert_eq!(permit.slots(), 1);
        assert_eq!(downloads.available_permits(), 0);
        drop((blocker, permit, held));
        assert_eq!(downloads.available_permits(), 4);

        // Demotion restores readahead_weight (4): releasing 1 slot must not admit it,
        // while releasing all 4 admits it holding 4 slots.
        let held_a = downloads.acquire(Request::Blocking, 1).await.unwrap();
        let held_b = downloads.acquire(Request::Blocking, 3).await.unwrap();
        // Another reader has the one slot over the capacity.
        let over = downloads
            .acquire(Request::Stream(&Demand::blocking()), 1)
            .await;
        let demand = Demand::read_ahead();
        let blocker = demand.block();
        let mut waiter = Box::pin(downloads.acquire_weighted(Request::Stream(&demand), 1, 4));
        tokio::select! {
            biased;
            _ = &mut waiter => panic!("no permits are free"),
            () = tokio::task::yield_now() => {}
        }
        assert!(demand.lock().queued.is_some());
        drop((blocker, held_a, over));
        tokio::select! {
            biased;
            _ = &mut waiter => panic!("demoted waiter must require readahead_weight (4), not 1"),
            () = tokio::task::yield_now() => {}
        }
        assert_eq!(downloads.available_permits(), 1);
        drop(held_b);
        let permit = tokio::time::timeout(std::time::Duration::from_millis(200), waiter)
            .await
            .expect("demoted waiter acquires once all 4 slots are free")
            .unwrap();
        assert_eq!(permit.slots(), 4);
        drop(permit);
        assert_eq!(downloads.available_permits(), 4);

        // Unramping a queued read-ahead waiter switches its weight to 1 in place and
        // dispatches immediately while staying in Lane::ReadAhead.
        let held = downloads.acquire(Request::Blocking, 3).await.unwrap();
        let demand = Demand::read_ahead();
        let waiter = tokio::spawn({
            let downloads = Arc::clone(&downloads);
            let demand = demand.clone();
            async move {
                downloads
                    .acquire_weighted(Request::Stream(&demand), 1, 4)
                    .await
            }
        });
        tokio::time::timeout(std::time::Duration::from_millis(200), async {
            while demand.lock().queued.is_none() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("ramping read-ahead waiter queues with 1 free slot");
        demand.unramp();
        let permit = tokio::time::timeout(std::time::Duration::from_millis(200), waiter)
            .await
            .expect("unramp drops weight to 1 and dispatches immediately")
            .unwrap()
            .unwrap();
        assert_eq!(permit.slots(), 1);
        drop((permit, held));
        assert_eq!(downloads.available_permits(), 4);
    }
}
