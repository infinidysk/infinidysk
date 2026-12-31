//! Who may send the next request. A gate bounds how many requests of one kind run at once
//! and how many start per minute, lets the most urgent waiter go first and holds everyone
//! back while a service asks for silence.

use std::collections::BTreeSet;
use std::pin::pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use tokio::sync::Notify;
use tokio::time::{Instant, sleep_until};
use tokio_util::sync::CancellationToken;

/// Pauses of a closed gate, one step longer after each try that is turned away. A service
/// can stay closed for an hour, and every try costs whoever waits for it.
const CLOSED: [Duration; 4] = [
    Duration::from_secs(30),
    Duration::from_mins(1),
    Duration::from_mins(2),
    Duration::from_mins(5),
];

/// How long the others wait for the first request after a [`Gate::close`].
const TRIAL: Duration = Duration::from_secs(15);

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

/// How long someone waits for a gate.
#[derive(Clone, Copy, Debug)]
enum Patience {
    /// Never for the end of a pause: the caller comes back later by itself.
    Short,
    /// A read has until then.
    Until(Instant),
    /// Until it is cancelled.
    Endless,
}

/// The class of one piece of work. It becomes [`Class::Player`] once a player waits for it,
/// also while it already queues.
#[derive(Clone, Debug)]
pub(crate) struct Urgency {
    class: Class,
    player: CancellationToken,
    patience: Arc<Mutex<Patience>>,
}

impl Urgency {
    fn new(class: Class, patience: Patience) -> Self {
        let urgency = Self {
            class,
            player: CancellationToken::new(),
            patience: Arc::new(Mutex::new(patience)),
        };
        if class == Class::Player {
            urgency.player.cancel();
        }
        urgency
    }

    /// A call that nobody reads from.
    pub(crate) fn call(class: Class) -> Self {
        Self::new(class, Patience::Short)
    }

    /// A read that waits no longer than `until`.
    pub(crate) fn read(class: Class, until: Instant) -> Self {
        Self::new(class, Patience::Until(until))
    }

    pub(crate) fn read_ahead() -> Self {
        Self::new(Class::ReadAhead, Patience::Endless)
    }

    /// The same for work that others can wait for too.
    pub(crate) fn shared(&self) -> Self {
        Self::new(self.class(), self.patience())
    }

    fn patience(&self) -> Patience {
        *self.patience.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A player waits for the work now, until `until`.
    pub(crate) fn raise(&self, until: Instant) {
        {
            let mut patience = self.patience.lock().unwrap_or_else(PoisonError::into_inner);
            *patience = Patience::Until(match *patience {
                Patience::Until(before) if self.is_raised() => before.max(until),
                _ => until,
            });
        }
        self.player.cancel();
    }

    /// Gives the work the place of `other`, for as long as `other` waits.
    pub(crate) fn raise_like(&self, other: &Self) {
        if let Patience::Until(until) = other.patience() {
            self.raise(until);
        }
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
    /// Time between two starts once `burst` is used up. Zero means no rate limit. So no
    /// minute sees more than `burst` and one minute's worth of these.
    pub(crate) every: Duration,
    pub(crate) burst: u32,
}

impl Limits {
    pub(crate) const fn rate(every: Duration, burst: u32) -> Self {
        Self {
            concurrent: usize::MAX,
            every,
            burst,
        }
    }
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
    /// Running requests that end to make room.
    leaving: usize,
    /// When the starts so far would have finished at one per [`Limits::every`].
    due: Instant,
    /// The service asked for silence until then.
    paused: Option<Instant>,
    /// Nobody got through since the pause began. After it one request tries, and the others
    /// wait until then to see how that goes.
    trial: Option<Instant>,
    /// How many tries in a row were turned away. 0 while the gate is open.
    refused: u32,
    /// Waiters by class, then arrival. Only the first may start.
    queue: BTreeSet<(Class, u64)>,
    arrivals: u64,
}

/// A running request. Dropping it lets the next one start.
#[derive(Debug)]
pub(crate) struct Permit {
    gate: Arc<Gate>,
    leaving: bool,
}

impl Permit {
    /// Completes when another request waits for the place of this one, which then has to
    /// end. Each waiter asks one request.
    pub(crate) async fn wanted(&mut self) {
        while !self.leaving {
            let mut changed = pin!(self.gate.changed.notified());
            changed.as_mut().enable();
            {
                let mut state = self.gate.lock();
                let full = state
                    .queue
                    .first()
                    .is_some_and(|(class, _)| state.running >= self.gate.room(*class));
                self.leaving = full && state.leaving < state.queue.len();
                state.leaving += usize::from(self.leaving);
                drop(state);
                if self.leaving {
                    return;
                }
            }
            changed.await;
        }
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        {
            let mut state = self.gate.lock();
            state.running -= 1;
            state.leaving -= usize::from(self.leaving);
        }
        self.gate.changed.notify_waiters();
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
    /// Another request tries for everyone until then at the latest.
    Trial(Instant),
}

impl Gate {
    pub(crate) fn new(limits: Limits) -> Arc<Self> {
        Arc::new(Self {
            limits,
            state: Mutex::new(State {
                running: 0,
                leaving: 0,
                due: Instant::now(),
                paused: None,
                trial: None,
                refused: 0,
                queue: BTreeSet::new(),
                arrivals: 0,
            }),
            changed: Notify::new(),
        })
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Requests of `class` that may run at once. The last place is kept for a player, so
    /// background work can never fill the gate.
    fn room(&self, class: Class) -> usize {
        match class {
            Class::Player => self.limits.concurrent,
            _ => (self.limits.concurrent - 1).max(1),
        }
    }

    /// Keeps new requests back for `after`, because the service asked for it.
    pub(crate) fn pause(&self, after: Duration) {
        let until = Instant::now() + after;
        {
            let mut state = self.lock();
            state.paused = Some(state.paused.map_or(until, |at| at.max(until)));
        }
        self.changed.notify_waiters();
    }

    /// Keeps requests back after one was turned away, and then until one of them gets
    /// through: for as long as the service `asked`, or longer after each try. Returns how
    /// long that is from now, and whether the gate was open before.
    pub(crate) fn close(&self, asked: Option<Duration>) -> (Duration, bool) {
        let now = Instant::now();
        let mut state = self.lock();
        let first = state.refused == 0;
        let paused = state.paused.filter(|at| *at > now);
        if paused.is_none() {
            state.refused += 1;
        }
        // Requests that ran at the same time fail together. That is one refusal.
        let step = (state.refused.max(1) as usize - 1).min(CLOSED.len() - 1);
        let until = match (asked, paused) {
            (None, Some(paused)) => paused,
            (asked, paused) => {
                let until = now + asked.unwrap_or(CLOSED[step]);
                paused.map_or(until, |at| at.max(until))
            }
        };
        state.paused = Some(until);
        state.trial = None;
        drop(state);
        self.changed.notify_waiters();
        (until.duration_since(now), first)
    }

    /// Somebody got through.
    pub(crate) fn open(&self) {
        {
            let mut state = self.lock();
            if std::mem::take(&mut state.refused) == 0 {
                return;
            }
            state.paused = None;
            state.trial = None;
        }
        self.changed.notify_waiters();
    }

    /// Waits for the end of a pause without a place in the queue. The error is the time left
    /// when that is longer than `urgency` allows.
    pub(crate) async fn pass(&self, urgency: &Urgency) -> Result<(), Duration> {
        loop {
            let mut changed = pin!(self.changed.notified());
            changed.as_mut().enable();
            let now = Instant::now();
            let Some(paused) = self.paused(now) else {
                let Some(trial) = self.lock().trial.filter(|at| *at > now) else {
                    return Ok(());
                };
                tokio::select! {
                    () = changed => {}
                    () = sleep_until(trial) => {}
                }
                continue;
            };
            match urgency.patience() {
                Patience::Until(until) if paused <= until => sleep_until(paused).await,
                Patience::Endless => tokio::select! {
                    () = sleep_until(paused) => {}
                    () = urgency.raised() => {}
                },
                Patience::Until(_) | Patience::Short => return Err(paused.duration_since(now)),
            }
        }
    }

    fn paused(&self, now: Instant) -> Option<Instant> {
        self.lock().paused.filter(|at| *at > now)
    }

    /// Waits for a turn. The error is the time left when that is longer than `urgency`
    /// allows.
    pub(crate) async fn enter(self: &Arc<Self>, urgency: &Urgency) -> Result<Permit, Duration> {
        let mut ticket = Ticket::new(self, urgency.class());
        self.changed.notify_waiters();
        loop {
            let mut changed = pin!(self.changed.notified());
            changed.as_mut().enable();
            let turn = self.attempt(ticket.place);
            let at = match turn {
                Try::Start => {
                    return Ok(Permit {
                        gate: Arc::clone(self),
                        leaving: false,
                    });
                }
                Try::Blocked => None,
                Try::At(at) | Try::Trial(at) => Some(at),
            };
            let now = Instant::now();
            let paused = self.paused(now);
            let too_late = match (urgency.patience(), &turn) {
                (Patience::Short, _) => paused,
                // A trial can be over any moment.
                (Patience::Until(until), Try::At(at)) => Some(*at).filter(|at| *at > until),
                (Patience::Until(until), Try::Blocked) => paused.filter(|at| *at > until),
                (Patience::Until(_) | Patience::Endless, _) => None,
            };
            if let Some(at) = too_late {
                return Err(at.duration_since(now));
            }
            tokio::select! {
                () = changed => {}
                () = sleep_until(at.unwrap_or(now)), if at.is_some() => {}
                () = urgency.raised(), if ticket.place.0 != Class::Player => ticket.raise(),
            }
        }
    }

    fn attempt(&self, place: (Class, u64)) -> Try {
        let now = Instant::now();
        let mut state = self.lock();
        if state.queue.first() != Some(&place) || state.running >= self.room(place.0) {
            return Try::Blocked;
        }
        if let Some(paused) = state.paused {
            if paused > now {
                return Try::At(paused);
            }
            state.paused = None;
        }
        if let Some(trial) = state.trial.filter(|at| *at > now) {
            return Try::Trial(trial);
        }
        let due = state.due.max(now) + self.limits.every;
        let ahead = self.limits.every * self.limits.burst;
        if due > now + ahead {
            return Try::At(due - ahead);
        }
        state.due = due;
        state.running += 1;
        if state.refused > 0 {
            state.trial = Some(now + TRIAL);
        }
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

    fn player(seconds: u64) -> Urgency {
        let until = Instant::now() + Duration::from_secs(seconds);
        Urgency::read(Class::Player, until)
    }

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
        let held = [
            gate.enter(&player(60)).await.unwrap(),
            gate.enter(&player(60)).await.unwrap(),
        ];
        let order = Arc::new(Mutex::new(Vec::new()));
        let ahead = Urgency::read_ahead();
        for (name, urgency) in [
            ("health", Urgency::call(Class::Health)),
            ("add", Urgency::call(Class::Acquisition)),
            ("other-ahead", Urgency::read_ahead()),
        ] {
            queue(&gate, &order, name, &urgency);
            settle().await;
        }
        queue(&gate, &order, "ahead", &ahead);
        settle().await;
        // The player catches up with read-ahead that already queues.
        ahead.raise(Instant::now() + Duration::from_secs(60));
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
        let health = Urgency::call(Class::Health);
        let _held = gate.enter(&health).await.unwrap();
        let second = tokio::time::timeout(Duration::from_secs(9), gate.enter(&health)).await;
        assert!(second.is_err(), "one place stays free");
        // The one that gave up must not block the queue.
        gate.enter(&player(60)).await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn starts_stay_below_the_rate_after_a_burst() {
        let gate = Gate::new(Limits::rate(Duration::from_millis(300), 40));
        let urgency = Urgency::call(Class::Acquisition);
        let begun = Instant::now();
        let mut in_first_minute = 0;
        while begun.elapsed() < Duration::from_mins(2) {
            drop(gate.enter(&urgency).await.unwrap());
            if begun.elapsed() < Duration::from_mins(1) {
                in_first_minute += 1;
            }
        }
        assert!((230..=240).contains(&in_first_minute), "{in_first_minute}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_pause_is_waited_out_only_by_those_with_the_time() {
        let gate = Gate::new(OPEN);
        gate.pause(Duration::from_secs(20));
        let left = gate.enter(&Urgency::call(Class::Health)).await.unwrap_err();
        assert_eq!(left, Duration::from_secs(20));
        // A player without the time hears of it at once, also when it waits already.
        let begun = Instant::now();
        assert_eq!(gate.enter(&player(19)).await.unwrap_err(), left);
        assert_eq!(gate.pass(&player(19)).await, Err(left));
        let ahead = Urgency::read_ahead();
        let waiting = tokio::spawn({
            let (gate, ahead) = (Arc::clone(&gate), ahead.clone());
            async move { gate.enter(&ahead).await.map(drop) }
        });
        settle().await;
        ahead.raise(begun + Duration::from_secs(5));
        assert_eq!(waiting.await.unwrap(), Err(left));
        assert_eq!(begun.elapsed(), Duration::ZERO);

        gate.pass(&player(30)).await.unwrap();
        assert_eq!(begun.elapsed(), Duration::from_secs(20));
        gate.enter(&player(30)).await.unwrap();
        gate.enter(&Urgency::call(Class::Health)).await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn after_a_lockout_one_request_tries_for_all() {
        let gate = Gate::new(Limits::rate(Duration::ZERO, 0));
        gate.close(None);
        let begun = Instant::now();
        let order = Arc::new(Mutex::new(Vec::new()));
        queue(&gate, &order, "ahead", &Urgency::read_ahead());
        settle().await;
        queue(&gate, &order, "player", &player(32));
        // The trial may last longer than this one has. It waits all the same.
        queue(&gate, &order, "late", &player(32));
        tokio::time::sleep(Duration::from_secs(31)).await;
        assert_eq!(*order.lock().unwrap(), ["player"]);
        gate.open();
        settle().await;
        assert_eq!(*order.lock().unwrap(), ["player", "late", "ahead"]);
        assert_eq!(begun.elapsed().as_secs(), 31);
    }

    #[tokio::test(start_paused = true)]
    async fn a_closed_gate_is_tried_less_and_less_often() {
        let gate = Gate::new(Limits::rate(Duration::ZERO, 0));
        for round in 0..2 {
            for (n, seconds) in [30, 60, 120, 300, 300].into_iter().enumerate() {
                let pause = Duration::from_secs(seconds);
                assert_eq!(gate.close(None), (pause, n == 0), "round {round}");
                // What ran at the same time fails a little later, and says nothing new.
                tokio::time::advance(Duration::from_secs(10)).await;
                let left = pause.checked_sub(Duration::from_secs(10)).unwrap();
                assert_eq!(gate.close(None), (left, false));
                // Nobody waits for longer than a read may take.
                let read = player(60);
                let read = tokio::time::timeout(Duration::ZERO, gate.enter(&read)).await;
                assert_eq!(matches!(read, Ok(Err(_))), seconds > 60, "{seconds}");
                let begun = Instant::now();
                gate.enter(&Urgency::read_ahead()).await.unwrap();
                assert_eq!(begun.elapsed(), left, "one try, right after the pause");
            }
            // One good answer and it starts over.
            gate.open();
            gate.enter(&player(60)).await.unwrap();
        }
        // The service's own word counts, up or down.
        let asked = Duration::from_mins(10);
        assert_eq!(gate.close(Some(asked)), (asked, true));
    }

    #[tokio::test(start_paused = true)]
    async fn one_running_request_leaves_for_each_that_waits() {
        let gate = Gate::new(OPEN);
        let mut first = gate.enter(&player(60)).await.unwrap();
        let mut second = gate.enter(&player(60)).await.unwrap();
        let soon = Duration::from_millis(1);
        assert!(tokio::time::timeout(soon, first.wanted()).await.is_err());
        let waiting = tokio::spawn({
            let gate = Arc::clone(&gate);
            async move { gate.enter(&player(60)).await }
        });
        first.wanted().await;
        let other = tokio::time::timeout(soon, second.wanted()).await;
        assert!(other.is_err(), "one is enough");
        drop(first);
        waiting.await.unwrap().unwrap();
    }
}
