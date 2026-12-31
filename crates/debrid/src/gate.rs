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

/// Pauses of a closed gate, one step longer after each test that is turned away. A service
/// can stay closed for an hour, and every test costs whoever waits for it.
const CLOSED: [Duration; 4] = [
    Duration::from_secs(30),
    Duration::from_mins(1),
    Duration::from_mins(2),
    Duration::from_mins(5),
];

/// The longest a test of a closed gate takes. Whoever has less time left does not wait for
/// one, or it would end without a result.
const TEST: Duration = Duration::from_secs(15);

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

impl Patience {
    fn ends_before(self, at: Instant) -> bool {
        matches!(self, Self::Until(until) if at > until)
    }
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
    pub(crate) limits: Limits,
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
    /// How many times in a row the service turned us away. 0 while the gate is open. When
    /// it is closed, one request at a time tests it after the pause.
    refused: u32,
    /// That request runs now. The others wait for its result.
    testing: bool,
    /// When a request ended without an answer, if none was answered since.
    silent: Option<Instant>,
    /// Waiters by class, then arrival. Only the first may start.
    queue: BTreeSet<(Class, u64)>,
    arrivals: u64,
}

/// A running request. Dropping it lets the next one start.
#[derive(Debug)]
pub(crate) struct Permit {
    gate: Arc<Gate>,
    started: Instant,
    /// It tests a closed gate for everyone and has no result yet.
    test: bool,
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

    /// Whether it tests a closed gate and has no result yet.
    pub(crate) const fn is_test(&self) -> bool {
        self.test
    }

    /// The service answered this request, whatever it said. Only a test opens the gate: an
    /// older request says nothing about a service that closed since.
    pub(crate) fn answered(&mut self) {
        let opens = std::mem::take(&mut self.test);
        {
            let mut state = self.gate.lock();
            state.silent = None;
            if opens {
                state.testing = false;
                state.refused = 0;
            }
        }
        if opens {
            self.gate.changed.notify_waiters();
        }
    }

    /// The service never answered this request. Returns whether that means it is closed, and
    /// then [`Self::turned_away`] follows. One request can get lost, so an open gate takes two
    /// in a row for that: the second began after the first had ended, and nothing was answered
    /// in between. Requests that ran at the same time count once.
    pub(crate) fn unanswered(&self) -> bool {
        let mut state = self.gate.lock();
        let closed = self.test || state.refused > 0;
        let first = *state.silent.get_or_insert_with(Instant::now);
        drop(state);
        closed || self.started > first
    }

    /// The service turned this request away without an answer. Returns how long everyone
    /// waits now, and whether the gate was open before.
    pub(crate) fn turned_away(&mut self) -> (Duration, bool) {
        let now = Instant::now();
        let mut state = self.gate.lock();
        let first = state.refused == 0;
        // Requests that ran at the same time fail together. That is one refusal.
        if first || self.test {
            let step = CLOSED.len().min(state.refused as usize + 1) - 1;
            state.refused += 1;
            state.pause(now + CLOSED[step]);
        }
        if std::mem::take(&mut self.test) {
            state.testing = false;
        }
        let left = state.paused.filter(|at| *at > now);
        drop(state);
        self.gate.changed.notify_waiters();
        // Without a pause somebody tests right now.
        (left.map_or(TEST, |at| at.duration_since(now)), first)
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        {
            let mut state = self.gate.lock();
            state.running -= 1;
            state.leaving -= usize::from(self.leaving);
            // Without a result the next one tests.
            state.testing &= !self.test;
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
    Start {
        test: bool,
    },
    /// Something is in the way, at least until then if it is only time.
    Wait(Option<Instant>),
    /// Waiting is no use to someone with this little time.
    Late(Duration),
}

impl State {
    /// Keeps everyone back until `until`, or longer if that was so before.
    fn pause(&mut self, until: Instant) {
        self.paused = Some(self.paused.map_or(until, |at| at.max(until)));
    }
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
                refused: 0,
                testing: false,
                silent: None,
                queue: BTreeSet::new(),
                arrivals: 0,
            }),
            changed: Notify::new(),
        })
    }

    /// A new gate with other `limits`. What just went through this one counts for its burst.
    pub(crate) fn relimited(&self, limits: Limits) -> Arc<Self> {
        let ahead = self.lock().due.saturating_duration_since(Instant::now());
        let used = ahead.div_duration_f64(self.limits.every);
        let gate = Self::new(limits);
        gate.lock().due += limits.every.mul_f64(used);
        gate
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

    /// Keeps new requests back for `after`, because the service asked for it. Returns
    /// whether they were free to go before.
    pub(crate) fn pause(&self, after: Duration) -> bool {
        let now = Instant::now();
        let until = now + after;
        let paused = {
            let mut state = self.lock();
            let before = state.paused.filter(|at| *at > now);
            state.pause(until);
            before
        };
        self.changed.notify_waiters();
        paused.is_none()
    }

    /// Whether a pause holds everyone back now.
    pub(crate) fn is_paused(&self) -> bool {
        let now = Instant::now();
        self.lock().paused.is_some_and(|at| at > now)
    }

    /// Waits for a turn. The error is how long it would take when `urgency` does not allow
    /// that.
    pub(crate) async fn enter(self: &Arc<Self>, urgency: &Urgency) -> Result<Permit, Duration> {
        let mut ticket = Ticket::new(self, urgency.class());
        self.changed.notify_waiters();
        loop {
            let mut changed = pin!(self.changed.notified());
            changed.as_mut().enable();
            let at = match self.attempt(ticket.place, urgency.patience()) {
                Try::Start { test } => {
                    return Ok(Permit {
                        gate: Arc::clone(self),
                        started: Instant::now(),
                        test,
                        leaving: false,
                    });
                }
                Try::Late(after) => return Err(after),
                Try::Wait(at) => at,
            };
            tokio::select! {
                () = changed => {}
                () = sleep_until(at.unwrap_or_else(Instant::now)), if at.is_some() => {}
                () = urgency.raised(), if ticket.place.0 != Class::Player => ticket.raise(),
            }
        }
    }

    fn attempt(&self, place: (Class, u64), patience: Patience) -> Try {
        let now = Instant::now();
        let mut state = self.lock();
        let paused = state.paused.filter(|at| *at > now);
        let closed = state.refused > 0;
        // Whoever waits for a closed gate may have to test it.
        let test = if closed { TEST } else { Duration::ZERO };
        if let Some(at) = paused
            && (matches!(patience, Patience::Short) || patience.ends_before(at + test))
        {
            return Try::Late(at.duration_since(now));
        }
        if closed && paused.is_none() && !state.testing && patience.ends_before(now + test) {
            return Try::Late(test);
        }
        if state.queue.first() != Some(&place) || state.running >= self.room(place.0) {
            return Try::Wait(None);
        }
        if paused.is_some() || state.testing {
            return Try::Wait(paused);
        }
        let due = state.due.max(now) + self.limits.every;
        // The last quarter of a burst is kept for players, or they wait behind an import.
        let burst = match place.0 {
            Class::Player => self.limits.burst,
            _ => self.limits.burst - self.limits.burst / 4,
        };
        let ahead = self.limits.every * burst;
        if due > now + ahead {
            let at = due - ahead;
            return if patience.ends_before(at) {
                Try::Late(at.duration_since(now))
            } else {
                Try::Wait(Some(at))
            };
        }
        state.due = due;
        state.running += 1;
        state.testing = closed;
        drop(state);
        Try::Start { test: closed }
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
    async fn a_change_of_limits_gives_no_second_burst() {
        for (before, in_first_minute) in [(1, 28 + 60), (40, 28 + 60)] {
            let gate = Gate::new(Limits::rate(Duration::from_secs(5), 40));
            for _ in 0..before {
                gate.enter(&player(600)).await.unwrap();
            }
            let gate = gate.relimited(Limits::rate(Duration::from_secs(1), 28));
            let begun = Instant::now();
            let mut sent = before;
            while begun.elapsed() < Duration::from_mins(1) {
                gate.enter(&player(600)).await.unwrap();
                sent += 1;
            }
            assert!(sent <= in_first_minute + 1, "{before}: {sent}");
            assert!(sent >= in_first_minute - 1, "{before}: {sent}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn background_work_leaves_a_part_of_the_burst_for_players() {
        let gate = Gate::new(Limits::rate(Duration::from_secs(5), 40));
        let import = Urgency::call(Class::Acquisition);
        let begun = Instant::now();
        let mut at_once = 0;
        while begun.elapsed() < Duration::from_secs(1) {
            at_once += 1;
            gate.enter(&import).await.unwrap();
        }
        assert_eq!(at_once, 31, "the last one had to wait");
        let begun = Instant::now();
        for _ in 0..10 {
            gate.enter(&player(60)).await.unwrap();
        }
        assert_eq!(begun.elapsed(), Duration::ZERO);
    }

    #[tokio::test(start_paused = true)]
    async fn starts_stay_below_the_rate_after_a_burst() {
        let gate = Gate::new(Limits::rate(Duration::from_millis(300), 40));
        let urgency = player(600);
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
        assert!(gate.pause(Duration::from_secs(20)));
        assert!(
            !gate.pause(Duration::from_secs(10)),
            "it was paused already"
        );
        let left = gate.enter(&Urgency::call(Class::Health)).await.unwrap_err();
        assert_eq!(left, Duration::from_secs(20));
        // A player without the time hears of it at once, also when it waits already.
        let begun = Instant::now();
        assert_eq!(gate.enter(&player(19)).await.unwrap_err(), left);
        let ahead = Urgency::read_ahead();
        let waiting = tokio::spawn({
            let (gate, ahead) = (Arc::clone(&gate), ahead.clone());
            async move { gate.enter(&ahead).await.map(drop) }
        });
        settle().await;
        ahead.raise(begun + Duration::from_secs(5));
        assert_eq!(waiting.await.unwrap(), Err(left));
        assert_eq!(begun.elapsed(), Duration::ZERO);

        gate.enter(&player(20)).await.unwrap();
        assert_eq!(begun.elapsed(), Duration::from_secs(20));
        gate.enter(&Urgency::call(Class::Health)).await.unwrap();
    }

    fn host() -> Arc<Gate> {
        Gate::new(Limits::rate(Duration::ZERO, 0))
    }

    #[tokio::test(start_paused = true)]
    async fn one_request_tests_a_closed_gate_for_all() {
        let gate = host();
        let mut old = gate.enter(&player(60)).await.unwrap();
        let mut other = gate.enter(&player(60)).await.unwrap();
        assert_eq!(old.turned_away(), (Duration::from_secs(30), true));
        let order = Arc::new(Mutex::new(Vec::new()));
        queue(&gate, &order, "ahead", &Urgency::read_ahead());
        settle().await;
        // An answer to an older request opens nothing.
        other.answered();
        tokio::time::sleep(Duration::from_secs(10)).await;
        assert!(order.lock().unwrap().is_empty());

        let begun = Instant::now();
        let test = gate.enter(&player(60)).await.unwrap();
        assert_eq!(begun.elapsed().as_secs(), 20);
        let next = tokio::spawn({
            let gate = Arc::clone(&gate);
            async move { gate.enter(&player(60)).await }
        });
        // This one has no time left for a test of its own.
        let short = tokio::spawn({
            let gate = Arc::clone(&gate);
            async move { gate.enter(&player(16)).await }
        });
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert!(
            !next.is_finished() && !short.is_finished(),
            "they wait for the result"
        );
        // It ends without one, and the next in line tests at once.
        drop(test);
        let mut test = next.await.unwrap().unwrap();
        assert_eq!(short.await.unwrap().unwrap_err(), TEST);
        assert_eq!(begun.elapsed().as_secs(), 25);
        settle().await;
        assert!(order.lock().unwrap().is_empty());
        test.answered();
        settle().await;
        assert_eq!(*order.lock().unwrap(), ["ahead"]);
    }

    #[tokio::test(start_paused = true)]
    async fn silence_closes_a_gate_when_it_comes_twice_in_a_row() {
        let gate = host();
        let enter = async || gate.enter(&player(60)).await.unwrap();
        let second = Duration::from_secs(1);
        // Whatever runs at the same time is lost together.
        let (first, same) = (enter().await, enter().await);
        tokio::time::advance(second).await;
        assert!(!first.unanswered());
        let mut answered = enter().await;
        tokio::time::advance(second).await;
        assert!(!same.unanswered(), "it began before the first had ended");
        answered.answered();

        // The answer in between made the next silence a first one again.
        let lost = enter().await;
        tokio::time::advance(second).await;
        assert!(!lost.unanswered());
        tokio::time::advance(second).await;
        let mut again = enter().await;
        let late = enter().await;
        tokio::time::advance(second).await;
        assert!(again.unanswered());
        assert_eq!(again.turned_away(), (Duration::from_secs(30), true));
        // Now it is closed, and every silence is one of a closed gate.
        tokio::time::advance(second).await;
        assert!(late.unanswered());
        let mut test = enter().await;
        assert!(test.is_test() && test.unanswered());
        test.answered();
        assert!(!enter().await.unanswered(), "it starts over");
    }

    #[tokio::test(start_paused = true)]
    async fn a_closed_gate_is_tested_less_and_less_often() {
        let gate = host();
        for round in 0..2 {
            let mut test = gate.enter(&player(60)).await.unwrap();
            let mut same = gate.enter(&player(60)).await.unwrap();
            for (n, seconds) in [30, 60, 120, 300, 300].into_iter().enumerate() {
                let pause = Duration::from_secs(seconds);
                assert_eq!(test.turned_away(), (pause, n == 0), "round {round}");
                // What ran at the same time fails a little later, and says nothing new.
                tokio::time::advance(Duration::from_secs(10)).await;
                let left = pause.checked_sub(Duration::from_secs(10)).unwrap();
                assert_eq!(same.turned_away(), (left, false));
                // A read waits only if there is time for a test after the pause.
                let short = player(left.as_secs() + 14);
                assert_eq!(gate.enter(&short).await.unwrap_err(), left);
                let begun = Instant::now();
                test = gate.enter(&player(left.as_secs() + 15)).await.unwrap();
                assert_eq!(begun.elapsed(), left, "right after the pause");
            }
            // One good answer and it starts over.
            test.answered();
        }
        // A longer pause that the service asked for stays.
        let mut late = gate.enter(&player(60)).await.unwrap();
        gate.pause(Duration::from_mins(9));
        assert_eq!(late.turned_away(), (Duration::from_mins(9), true));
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
