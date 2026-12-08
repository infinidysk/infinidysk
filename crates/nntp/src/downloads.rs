use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

use tokio::sync::{Notify, oneshot};

/// Priority handle for a stream request. Starts at priority (blocking window head) or
/// urgent (speculative prefetch); an urgent handle can be promoted to priority while
/// waiting in [`Downloads`], and carries a connection-claimed gate so initial prefetch
/// lets the head claim an idle socket first.
#[derive(Debug, Clone)]
pub struct Urgency(Arc<UrgencyInner>);

#[derive(Debug)]
struct UrgencyInner {
    priority: AtomicBool,
    connected: AtomicBool,
    connected_notify: Notify,
    waiter: Mutex<Option<(Weak<Downloads>, u64)>>,
    /// Leaders of flights this request joined; promoting it promotes them.
    leaders: Mutex<Vec<Weak<Self>>>,
    /// Requests that joined this one's flight; claiming a connection releases them too.
    followers: Mutex<Vec<Weak<Self>>>,
}

impl Urgency {
    #[must_use]
    pub fn priority() -> Self {
        Self(Arc::new(UrgencyInner {
            priority: AtomicBool::new(true),
            connected: AtomicBool::new(false),
            connected_notify: Notify::new(),
            waiter: Mutex::new(None),
            leaders: Mutex::new(Vec::new()),
            followers: Mutex::new(Vec::new()),
        }))
    }

    #[must_use]
    pub fn urgent() -> Self {
        Self(Arc::new(UrgencyInner {
            priority: AtomicBool::new(false),
            connected: AtomicBool::new(false),
            connected_notify: Notify::new(),
            waiter: Mutex::new(None),
            leaders: Mutex::new(Vec::new()),
            followers: Mutex::new(Vec::new()),
        }))
    }

    #[must_use]
    pub fn is_priority(&self) -> bool {
        self.0.priority.load(Ordering::Acquire)
    }

    /// Promotes this request from urgent (prefetch) to priority (blocking head). If it is
    /// currently queued in [`Downloads`], moves it to the priority lane immediately.
    /// Also promotes the leaders of flights it joined (see [`Self::follow`]).
    pub fn promote(&self) {
        if self.0.priority.swap(true, Ordering::AcqRel) {
            return;
        }
        let target = {
            let guard = self.0.waiter.lock().unwrap_or_else(PoisonError::into_inner);
            guard.as_ref().and_then(|(w, id)| Some((w.upgrade()?, *id)))
        };
        if let Some((downloads, id)) = target {
            downloads.promote(id);
        }
        let leaders = std::mem::take(&mut *lock(&self.0.leaders));
        for leader in leaders.iter().filter_map(Weak::upgrade) {
            Self(leader).promote();
        }
    }

    /// Signals that this request has claimed a connection (or finished without needing
    /// one), unblocking initial prefetch waiting for the window head to go first.
    /// Also releases requests that joined its flight (see [`Self::follow`]).
    pub fn mark_connected(&self) {
        if !self.0.connected.swap(true, Ordering::AcqRel) {
            self.0.connected_notify.notify_waiters();
            let followers = std::mem::take(&mut *lock(&self.0.followers));
            for follower in followers.iter().filter_map(Weak::upgrade) {
                Self(follower).mark_connected();
            }
        }
    }

    /// Links this request to the `leader` of a flight it joined: the leader's connection
    /// claim, earlier or later, releases this request's gate, and promoting this request,
    /// now or later, promotes the leader whose handle the provider waiter holds.
    pub fn follow(&self, leader: &Self) {
        if Arc::ptr_eq(&self.0, &leader.0) {
            return;
        }
        {
            // Checked under the lock `mark_connected` drains, so a claim racing this join
            // either sees this follower or is seen here.
            let mut followers = lock(&leader.0.followers);
            if leader.0.connected.load(Ordering::Acquire) {
                drop(followers);
                self.mark_connected();
            } else {
                followers.push(Arc::downgrade(&self.0));
            }
        }
        let mut leaders = lock(&self.0.leaders);
        if self.is_priority() {
            drop(leaders);
            leader.promote();
        } else {
            leaders.push(Arc::downgrade(&leader.0));
        }
    }

    /// Waits until [`Self::mark_connected`] has fired.
    pub async fn wait_connected(&self) {
        let notified = self.0.connected_notify.notified();
        if self.0.connected.load(Ordering::Acquire) {
            return;
        }
        notified.await;
    }

    fn set_waiter(&self, downloads: &Arc<Downloads>, id: u64) {
        let mut guard = self.0.waiter.lock().unwrap_or_else(PoisonError::into_inner);
        *guard = Some((Arc::downgrade(downloads), id));
    }

    fn clear_waiter(&self, id: u64) {
        let mut guard = self.0.waiter.lock().unwrap_or_else(PoisonError::into_inner);
        if guard.as_ref().is_some_and(|(_, current)| *current == id) {
            *guard = None;
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Request slots shared by every provider pool. A freed slot goes to the oldest waiting
/// priority request (blocking head or hedge) before urgent (prefetch) before background
/// (import, health), each lane strictly in order; requests already admitted run to
/// completion.
#[derive(Debug)]
pub struct Downloads {
    lanes: Mutex<Lanes>,
}

#[derive(Debug)]
struct Waiter {
    id: u64,
    weight: usize,
    tx: oneshot::Sender<Permit>,
}

#[derive(Debug)]
struct Lanes {
    total: usize,
    free: usize,
    next_id: u64,
    priority: VecDeque<Waiter>,
    urgent: VecDeque<Waiter>,
    background: VecDeque<Waiter>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Lane {
    Priority,
    Urgent,
    Background,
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
                next_id: 0,
                priority: VecDeque::new(),
                urgent: VecDeque::new(),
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

    /// Whether [`Self::acquire_priority`] would admit this request right now. A snapshot,
    /// not a reservation.
    pub(crate) fn can_acquire_priority(&self, weight: usize) -> bool {
        let mut lanes = self.lock();
        while lanes.priority.front().is_some_and(|w| w.tx.is_closed()) {
            lanes.priority.pop_front();
        }
        let weight = weight.clamp(1, lanes.total.max(1));
        lanes.priority.is_empty() && lanes.free >= weight
    }

    /// Waits for `weight` slots (capped at the total); `urgent` waiters are served
    /// before every background one, each lane strictly in order.
    /// Cancel-safe: slots granted to a waiter that left are handed on.
    pub(crate) async fn acquire(self: &Arc<Self>, urgent: bool, weight: usize) -> Option<Permit> {
        let lane = if urgent {
            Lane::Urgent
        } else {
            Lane::Background
        };
        self.acquire_lane(lane, weight, None).await
    }

    /// Like [`acquire`](Self::acquire) for a playback head or hedge: served ahead of the
    /// urgent and background lanes so blocking reads and rescues do not queue behind
    /// prefetch. Priority waiters are still served in arrival order among themselves.
    pub(crate) async fn acquire_priority(self: &Arc<Self>, weight: usize) -> Option<Permit> {
        self.acquire_lane(Lane::Priority, weight, None).await
    }

    /// Like [`acquire`](Self::acquire) for speculative stream prefetch with a promotable
    /// [`Urgency`] handle.
    pub(crate) async fn acquire_urgent(
        self: &Arc<Self>,
        weight: usize,
        urgency: Option<&Urgency>,
    ) -> Option<Permit> {
        let lane = if urgency.is_some_and(Urgency::is_priority) {
            Lane::Priority
        } else {
            Lane::Urgent
        };
        self.acquire_lane(lane, weight, urgency).await
    }

    async fn acquire_lane(
        self: &Arc<Self>,
        kind: Lane,
        weight: usize,
        urgency: Option<&Urgency>,
    ) -> Option<Permit> {
        let (id, rx) = {
            let mut guard = self.lock();
            let Lanes {
                total,
                free,
                next_id,
                priority,
                urgent,
                background,
            } = &mut *guard;
            for lane in [&mut *priority, &mut *urgent, &mut *background] {
                while lane.front().is_some_and(|w| w.tx.is_closed()) {
                    lane.pop_front();
                }
            }
            let weight = weight.clamp(1, (*total).max(1));
            let queued = match kind {
                Lane::Priority => !priority.is_empty(),
                Lane::Urgent => !priority.is_empty() || !urgent.is_empty(),
                Lane::Background => {
                    !priority.is_empty() || !urgent.is_empty() || !background.is_empty()
                }
            };
            if !queued && *free >= weight {
                *free -= weight;
                return Some(Permit(Some(Arc::clone(self)), weight));
            }
            let (tx, rx) = oneshot::channel();
            *next_id += 1;
            let id = *next_id;
            let lane = match kind {
                Lane::Priority => priority,
                Lane::Urgent => urgent,
                Lane::Background => background,
            };
            // Amortised sweep of waiters that gave up.
            if lane.len() >= 64 && lane.len().is_power_of_two() {
                lane.retain(|w| !w.tx.is_closed());
            }
            lane.push_back(Waiter { id, weight, tx });
            drop(guard);
            (id, rx)
        };
        struct ClearWaiter<'a>(Option<(&'a Urgency, u64)>);
        impl Drop for ClearWaiter<'_> {
            fn drop(&mut self) {
                if let Some((urgency, id)) = self.0 {
                    urgency.clear_waiter(id);
                }
            }
        }
        let _clear = if kind == Lane::Urgent
            && let Some(urgency) = urgency
        {
            urgency.set_waiter(self, id);
            if urgency.is_priority() {
                self.promote(id);
            }
            ClearWaiter(Some((urgency, id)))
        } else {
            ClearWaiter(None)
        };
        rx.await.ok()
    }

    fn promote(self: &Arc<Self>, id: u64) {
        let moved = {
            let mut lanes = self.lock();
            if let Some(pos) = lanes.urgent.iter().position(|w| w.id == id) {
                let waiter = lanes.urgent.remove(pos).expect("position was just found");
                if waiter.tx.is_closed() {
                    false
                } else {
                    lanes.priority.push_back(waiter);
                    true
                }
            } else {
                false
            }
        };
        if moved {
            self.grant_loop(0);
        }
    }

    fn release(self: Arc<Self>, weight: usize) {
        self.grant_loop(weight);
    }

    fn grant_loop(self: &Arc<Self>, mut returned: usize) {
        loop {
            let mut guard = self.lock();
            let Lanes {
                free,
                priority,
                urgent,
                background,
                ..
            } = &mut *guard;
            *free += returned;
            for lane in [&mut *priority, &mut *urgent, &mut *background] {
                while lane.front().is_some_and(|w| w.tx.is_closed()) {
                    lane.pop_front();
                }
            }
            let lane = if !priority.is_empty() {
                priority
            } else if !urgent.is_empty() {
                urgent
            } else {
                background
            };
            match lane.front() {
                Some(front) if front.weight <= *free => *free -= front.weight,
                _ => return,
            }
            let waiter = lane.pop_front().expect("front was just checked");
            let next = waiter.weight;
            drop(guard);
            returned = match waiter.tx.send(Permit(Some(Arc::clone(self)), next)) {
                Ok(()) => 0,
                // That waiter left; disarm so its slots are handed on here, not recursively.
                Err(mut permit) => {
                    permit.0 = None;
                    next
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
        let held = downloads.acquire(false, 1).await;
        let background = tokio::spawn({
            let d = Arc::clone(&downloads);
            async move { d.acquire(false, 1).await }
        });
        tokio::task::yield_now().await;
        let abandoned = {
            let d = Arc::clone(&downloads);
            tokio::spawn(async move { d.acquire(true, 1).await })
        };
        tokio::task::yield_now().await;
        abandoned.abort();
        let _ = abandoned.await;
        let stream = tokio::spawn({
            let d = Arc::clone(&downloads);
            async move { d.acquire(true, 1).await }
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
        let held = downloads.acquire(true, 2).await;
        assert!(downloads.can_acquire_priority(1));
        assert!(!downloads.can_acquire_priority(4));
        let heavy = tokio::spawn({
            let d = Arc::clone(&downloads);
            async move { d.acquire(true, 9).await }
        });
        tokio::task::yield_now().await;
        let light = tokio::spawn({
            let d = Arc::clone(&downloads);
            async move { d.acquire(true, 1).await }
        });
        tokio::task::yield_now().await;
        assert!(
            !light.is_finished(),
            "free slots wait for the older heavy request"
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
        assert!(downloads.can_acquire_priority(9));
    }

    #[tokio::test]
    async fn priority_waiters_overtake_urgent_and_background_in_fifo_order() {
        let downloads = Downloads::new(1);
        let held = downloads.acquire(false, 1).await;

        let background = tokio::spawn({
            let d = Arc::clone(&downloads);
            async move { d.acquire(false, 1).await }
        });
        tokio::task::yield_now().await;
        let urgent = tokio::spawn({
            let d = Arc::clone(&downloads);
            async move { d.acquire(true, 1).await }
        });
        tokio::task::yield_now().await;
        let first_priority = tokio::spawn({
            let d = Arc::clone(&downloads);
            async move { d.acquire_priority(1).await }
        });
        tokio::task::yield_now().await;
        let second_priority = tokio::spawn({
            let d = Arc::clone(&downloads);
            async move { d.acquire_priority(1).await }
        });
        tokio::task::yield_now().await;

        assert!(!downloads.can_acquire_priority(1));
        drop(held);

        let p1 = first_priority.await.unwrap();
        assert!(p1.is_some(), "oldest priority waiter runs first");
        assert!(!second_priority.is_finished());
        assert!(!urgent.is_finished());
        assert!(!background.is_finished());

        drop(p1);
        let p2 = second_priority.await.unwrap();
        assert!(p2.is_some(), "priority waiters are served in arrival order");
        assert!(!urgent.is_finished());
        assert!(!background.is_finished());

        drop(p2);
        let u = urgent.await.unwrap();
        assert!(u.is_some(), "urgent runs after priority");
        assert!(!background.is_finished());

        drop(u);
        drop(background.await.unwrap());
        assert_eq!(downloads.available_permits(), 1, "no slot leaked");
    }

    #[tokio::test]
    async fn priority_waiter_bypasses_queued_heavy_urgent_waiter() {
        let downloads = Downloads::new(4);
        let held = downloads.acquire(true, 2).await;

        let heavy = tokio::spawn({
            let d = Arc::clone(&downloads);
            async move { d.acquire(true, 4).await }
        });
        tokio::task::yield_now().await;
        let regular = tokio::spawn({
            let d = Arc::clone(&downloads);
            async move { d.acquire(true, 1).await }
        });
        tokio::task::yield_now().await;
        assert!(!regular.is_finished());
        assert!(
            downloads.can_acquire_priority(1),
            "priority hedges see the free slot ahead of queued urgent waiters"
        );

        let hedge = downloads.acquire_priority(1).await;
        assert!(
            hedge.is_some(),
            "priority hedge takes a free slot ahead of queued urgent waiters"
        );
        assert_eq!(downloads.available_permits(), 1);
        assert!(!heavy.is_finished());

        drop(hedge);
        drop(held);
        let heavy = heavy.await.unwrap();
        assert!(heavy.is_some());
        drop(heavy);
        drop(regular.await.unwrap());
        assert_eq!(downloads.available_permits(), 4, "no slot leaked");
    }

    #[tokio::test]
    async fn promoting_a_queued_urgent_waiter_moves_it_to_priority() {
        let downloads = Downloads::new(4);
        let held = downloads.acquire(true, 3).await;
        let heavy = tokio::spawn({
            let d = Arc::clone(&downloads);
            async move { d.acquire(true, 4).await }
        });
        tokio::task::yield_now().await;

        let urgency = Urgency::urgent();
        let promoted = tokio::spawn({
            let d = Arc::clone(&downloads);
            let u = urgency.clone();
            async move { d.acquire_urgent(1, Some(&u)).await }
        });
        tokio::task::yield_now().await;
        assert!(
            !promoted.is_finished(),
            "waiting behind older heavy urgent waiter"
        );

        urgency.promote();
        let promoted = tokio::time::timeout(std::time::Duration::from_millis(200), promoted)
            .await
            .expect("promoted waiter admitted immediately into free slot")
            .unwrap();
        assert!(promoted.is_some());
        assert!(!heavy.is_finished());

        drop(promoted);
        drop(held);
        drop(heavy.await.unwrap());
        assert_eq!(downloads.available_permits(), 4, "no slot leaked");
    }

    #[tokio::test]
    async fn a_joiner_is_released_by_the_leaders_connection_claim() {
        let early = Urgency::urgent();
        early.mark_connected();
        let joiner = Urgency::priority();
        joiner.follow(&early);
        tokio::time::timeout(
            std::time::Duration::from_millis(200),
            joiner.wait_connected(),
        )
        .await
        .expect("a claim before the join releases the joiner");

        let leader = Urgency::urgent();
        let joiner = Urgency::priority();
        joiner.follow(&leader);
        let waiting = tokio::spawn({
            let joiner = joiner.clone();
            async move { joiner.wait_connected().await }
        });
        tokio::task::yield_now().await;
        assert!(!waiting.is_finished(), "promotion alone does not release");
        leader.mark_connected();
        tokio::time::timeout(std::time::Duration::from_millis(200), waiting)
            .await
            .expect("a claim after the join releases the joiner")
            .unwrap();
    }

    #[tokio::test]
    async fn promoting_a_joiner_promotes_the_flight_leader() {
        let leader = Urgency::urgent();
        Urgency::priority().follow(&leader);
        assert!(leader.is_priority(), "a priority joiner promotes at once");

        let downloads = Downloads::new(4);
        let held = downloads.acquire(true, 3).await;
        let heavy = tokio::spawn({
            let d = Arc::clone(&downloads);
            async move { d.acquire(true, 4).await }
        });
        tokio::task::yield_now().await;
        let leader = Urgency::urgent();
        let queued = tokio::spawn({
            let d = Arc::clone(&downloads);
            let u = leader.clone();
            async move { d.acquire_urgent(1, Some(&u)).await }
        });
        tokio::task::yield_now().await;
        let joiner = Urgency::urgent();
        joiner.follow(&leader);
        assert!(
            !leader.is_priority(),
            "a speculative joiner does not promote"
        );
        assert!(!queued.is_finished());

        joiner.promote();
        let queued = tokio::time::timeout(std::time::Duration::from_millis(200), queued)
            .await
            .expect("the leader's waiter moves to priority when the joiner is promoted")
            .unwrap();
        assert!(queued.is_some());

        drop(queued);
        drop(held);
        drop(heavy.await.unwrap());
        assert_eq!(downloads.available_permits(), 4, "no slot leaked");
    }
}
