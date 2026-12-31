//! Who may send the next request. One gate per account and kind of request bounds how many
//! run at once and how many start per minute, and lets the most urgent waiter go first.

use std::collections::BTreeSet;
use std::pin::pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use tokio::sync::Notify;
use tokio::time::{Instant, sleep_until};
use tokio_util::sync::CancellationToken;

/// Whose request it is, most urgent first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Class {
    /// A player waits for these bytes.
    Player,
    ReadAhead,
    /// Adding torrents and following them.
    Acquisition,
    /// Routine checks.
    Health,
}

/// The class of one piece of work. It becomes [`Class::Player`] once a player waits for it,
/// also while it already queues.
#[derive(Clone, Debug)]
pub(crate) struct Urgency {
    class: Class,
    player: CancellationToken,
}

impl Urgency {
    pub(crate) fn new(class: Class) -> Self {
        let urgency = Self {
            class,
            player: CancellationToken::new(),
        };
        if class == Class::Player {
            urgency.raise();
        }
        urgency
    }

    pub(crate) fn raise(&self) {
        self.player.cancel();
    }

    pub(crate) fn is_raised(&self) -> bool {
        self.player.is_cancelled()
    }

    /// Completes once a player waits for the work.
    pub(crate) async fn raised(&self) {
        self.player.cancelled().await;
    }

    pub(crate) fn class(&self) -> Class {
        if self.is_raised() {
            Class::Player
        } else {
            self.class
        }
    }
}

/// How many requests may run and start.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Limits {
    pub(crate) concurrent: usize,
    /// Time between two starts once `burst` is used up. Zero means no rate limit.
    pub(crate) every: Duration,
    pub(crate) burst: u32,
}

#[derive(Debug)]
pub(crate) struct Gate {
    limits: Limits,
    state: Mutex<State>,
    changed: Notify,
}

#[derive(Debug)]
struct State {
    running: usize,
    /// When the starts so far would have finished at one per [`Limits::every`].
    due: Instant,
    /// The service asked for silence until then.
    paused: Option<Instant>,
    /// Waiters by class, then arrival. Only the first may start.
    queue: BTreeSet<(Class, u64)>,
    arrivals: u64,
}

/// A running request. Dropping it lets the next one start.
#[derive(Debug)]
pub(crate) struct Permit(Arc<Gate>);

impl Drop for Permit {
    fn drop(&mut self) {
        self.0.lock().running -= 1;
        self.0.changed.notify_waiters();
    }
}

/// A place in the queue, given up on drop.
struct Ticket<'a> {
    gate: &'a Gate,
    place: (Class, u64),
}

impl<'a> Ticket<'a> {
    fn new(gate: &'a Gate, class: Class) -> Self {
        let mut state = gate.lock();
        state.arrivals += 1;
        let place = (class, state.arrivals);
        state.queue.insert(place);
        drop(state);
        Self { gate, place }
    }

    fn raise(&mut self) {
        let mut state = self.gate.lock();
        state.queue.remove(&self.place);
        self.place.0 = Class::Player;
        state.queue.insert(self.place);
        drop(state);
        self.gate.changed.notify_waiters();
    }
}

impl Drop for Ticket<'_> {
    fn drop(&mut self) {
        self.gate.lock().queue.remove(&self.place);
        self.gate.changed.notify_waiters();
    }
}

enum Try {
    Start,
    /// Another waiter or a running request is in the way.
    Blocked,
    /// Only time is in the way.
    At(Instant),
}

impl Gate {
    pub(crate) fn new(limits: Limits) -> Arc<Self> {
        Arc::new(Self {
            limits,
            state: Mutex::new(State {
                running: 0,
                due: Instant::now(),
                paused: None,
                queue: BTreeSet::new(),
                arrivals: 0,
            }),
            changed: Notify::new(),
        })
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Keeps new requests back for `after`, because the service asked for it.
    pub(crate) fn pause(&self, after: Duration) {
        let until = Instant::now() + after;
        let mut state = self.lock();
        state.paused = Some(state.paused.map_or(until, |at| at.max(until)));
    }

    /// Waits for a turn. During a pause a player and its read-ahead wait it out, while
    /// background work gets the time left back as the error, to come back later.
    pub(crate) async fn enter(self: &Arc<Self>, urgency: &Urgency) -> Result<Permit, Duration> {
        let mut ticket = Ticket::new(self, urgency.class());
        loop {
            let mut changed = pin!(self.changed.notified());
            changed.as_mut().enable();
            let at = match self.attempt(ticket.place) {
                Try::Start => return Ok(Permit(Arc::clone(self))),
                Try::Blocked => None,
                Try::At(at) => Some(at),
            };
            if ticket.place.0 > Class::ReadAhead
                && let Some(left) = self.pause_left()
            {
                return Err(left);
            }
            tokio::select! {
                () = changed => {}
                () = sleep_until(at.unwrap_or_else(Instant::now)), if at.is_some() => {}
                () = urgency.raised(), if ticket.place.0 != Class::Player => ticket.raise(),
            }
        }
    }

    fn pause_left(&self) -> Option<Duration> {
        let left = self
            .lock()
            .paused?
            .saturating_duration_since(Instant::now());
        (!left.is_zero()).then_some(left)
    }

    fn attempt(&self, place: (Class, u64)) -> Try {
        let now = Instant::now();
        let mut state = self.lock();
        if state.queue.first() != Some(&place) {
            return Try::Blocked;
        }
        // The last place is kept for a player, so background work can never fill the gate.
        let room = match place.0 {
            Class::Player => self.limits.concurrent,
            _ => (self.limits.concurrent - 1).max(1),
        };
        if state.running >= room {
            return Try::Blocked;
        }
        if let Some(paused) = state.paused {
            if paused > now {
                return Try::At(paused);
            }
            state.paused = None;
        }
        let due = state.due.max(now) + self.limits.every;
        let ahead = self.limits.every * self.limits.burst;
        if due > now + ahead {
            return Try::At(due - ahead);
        }
        state.due = due;
        state.running += 1;
        Try::Start
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OPEN: Limits = Limits {
        concurrent: 2,
        every: Duration::ZERO,
        burst: 0,
    };

    async fn settle() {
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
    }

    fn queue(
        gate: &Arc<Gate>,
        order: &Arc<Mutex<Vec<&'static str>>>,
        name: &'static str,
        urgency: &Urgency,
    ) {
        let (gate, order, urgency) = (Arc::clone(gate), Arc::clone(order), urgency.clone());
        tokio::spawn(async move {
            let permit = gate.enter(&urgency).await.unwrap();
            order.lock().unwrap().push(name);
            tokio::task::yield_now().await;
            drop(permit);
        });
    }

    #[tokio::test(start_paused = true)]
    async fn a_waiting_player_goes_before_everyone_who_came_earlier() {
        let gate = Gate::new(OPEN);
        let player = Urgency::new(Class::Player);
        let held = [
            gate.enter(&player).await.unwrap(),
            gate.enter(&player).await.unwrap(),
        ];
        let order = Arc::new(Mutex::new(Vec::new()));
        let ahead = Urgency::new(Class::ReadAhead);
        for (name, class) in [
            ("health", Class::Health),
            ("add", Class::Acquisition),
            ("other-ahead", Class::ReadAhead),
        ] {
            queue(&gate, &order, name, &Urgency::new(class));
            settle().await;
        }
        queue(&gate, &order, "ahead", &ahead);
        settle().await;
        // The player catches up with read-ahead that already queues.
        ahead.raise();
        settle().await;
        assert!(order.lock().unwrap().is_empty());
        drop(held);
        settle().await;
        assert_eq!(
            *order.lock().unwrap(),
            ["ahead", "other-ahead", "add", "health"]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn background_work_leaves_one_place_for_a_player() {
        let gate = Gate::new(OPEN);
        let health = Urgency::new(Class::Health);
        let _held = gate.enter(&health).await.unwrap();
        let second = tokio::time::timeout(Duration::from_secs(9), gate.enter(&health)).await;
        assert!(second.is_err(), "one place stays free");
        // The one that gave up must not block the queue.
        gate.enter(&Urgency::new(Class::Player)).await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn starts_stay_below_the_rate_after_a_burst() {
        let gate = Gate::new(Limits {
            concurrent: 4,
            every: Duration::from_millis(250),
            burst: 40,
        });
        let urgency = Urgency::new(Class::Acquisition);
        let begun = Instant::now();
        let mut in_first_minute = 0;
        while begun.elapsed() < Duration::from_mins(2) {
            drop(gate.enter(&urgency).await.unwrap());
            if begun.elapsed() < Duration::from_mins(1) {
                in_first_minute += 1;
            }
        }
        assert!((270..=280).contains(&in_first_minute), "{in_first_minute}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_pause_holds_players_and_turns_background_work_away() {
        let gate = Gate::new(OPEN);
        gate.pause(Duration::from_secs(20));
        let left = gate.enter(&Urgency::new(Class::Health)).await.unwrap_err();
        assert_eq!(left, Duration::from_secs(20));
        let begun = Instant::now();
        gate.enter(&Urgency::new(Class::Player)).await.unwrap();
        assert_eq!(begun.elapsed(), Duration::from_secs(20));
        gate.enter(&Urgency::new(Class::Health)).await.unwrap();
    }
}
