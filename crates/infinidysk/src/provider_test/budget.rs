//! The byte budget of one provider test. Each command reserves its largest expected
//! reply before it is sent, so the test stays inside its budget and the provider's
//! quota even when every reply in flight arrives in full.
//!
//! Received bytes come from the job's meter, a [`Usage`] within the provider's quota,
//! so setup and other unreserved traffic count too. Bytes owed are the reserved bytes
//! that have not arrived yet. A byte that arrives moves from owed to received, so it is
//! never charged twice. A new command needs both:
//!
//! - received + owed + reservation ≤ budget
//! - owed + reservation ≤ quota cap − quota used, when the provider has a quota. The
//!   quota's count already holds the bytes received.
//!
//! This bounds the work the test asks for. Declared sizes and the provider's billing
//! can differ, so it cannot guarantee the provider's final count.
// ponytail: one provider entry only. Entries that likely share an account need the job's
// spend checked against each sibling's quota too; add that with account coordination.
#![cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "the speed engine admits commands through it once the worker API lands"
    )
)]

use std::num::NonZeroU64;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use infinidysk_nntp::Usage;

use super::workload::Article;

/// Greeting, CAPABILITIES and AUTHINFO replies of one new connection.
const SETUP_BYTES: u64 = 4_096;
/// A status line: code, article number, the message-id's angle brackets and some text.
/// The message-id's own length is added to it.
const STATUS_LINE_BYTES: u64 = 64;
/// The `.\r\n` that ends a multi-line reply.
const TERMINATOR_BYTES: u64 = 3;

/// Why the budget did not admit a command. Only `Pending` permits another try.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum Refused {
    /// No reservation was made. Retry after a reply reports progress or ends.
    #[error("waiting for bytes already received to be reconciled")]
    Pending,
    #[error("the test used its byte budget")]
    Budget,
    #[error("the provider's download quota is used up")]
    Quota,
    /// A reply was larger than its reservation: the NZB declared a wrong size.
    #[error("a test reply was larger than reserved")]
    Overrun,
}

/// A command to reserve bytes for.
#[derive(Debug, Clone, Copy)]
pub enum Command<'a> {
    /// Opening and logging in one connection.
    Setup,
    Stat(&'a Article),
    Body(&'a Article),
}

impl Command<'_> {
    /// The most bytes the reply can take, framing included.
    #[must_use]
    pub fn reservation(self) -> u64 {
        // A message-id is at most a few hundred bytes, and a declared size at most
        // u32::MAX, so none of these sums can overflow a u64.
        let status = |article: &Article| STATUS_LINE_BYTES + article.id.len() as u64;
        match self {
            Self::Setup => SETUP_BYTES,
            Self::Stat(article) => status(article),
            Self::Body(article) => {
                let declared = u64::from(article.bytes);
                // A 1/32 margin for dot-stuffing and line ends a declared size may leave out.
                status(article) + declared + declared / 32 + TERMINATOR_BYTES
            }
        }
    }
}

/// How the reply to an admitted command ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// The whole reply arrived: `bytes` of it, status line included.
    Complete { bytes: u64 },
    /// A short reply such as 430: the article is missing.
    Missing,
    /// The command was never written; no reply will come.
    Unsent,
    /// The connection closed or failed before the reply ended, also after a partial
    /// write. Nothing more arrives for it.
    Closed,
}

/// Bytes the test spent and still owes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Spend {
    pub budget: u64,
    /// Bytes the job's connections read, setup included.
    pub received: u64,
    /// Reserved bytes not yet arrived.
    pub owed: u64,
    /// Admitted commands whose reply has not ended.
    pub open: u64,
    pub refused: Option<Refused>,
    pub reconciled: Reconciled,
}

/// How admitted commands ended; each is counted exactly once.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Reconciled {
    pub complete: u64,
    pub missing: u64,
    pub unsent: u64,
    pub closed: u64,
    /// Replies larger than reserved.
    pub overruns: u64,
    /// Tickets dropped before their reply ended. Their owed bytes stay charged, as the
    /// reply may still arrive; a result with any is unverified.
    pub abandoned: u64,
}

/// Admits a provider test's commands within its byte budget and the provider's quota.
#[derive(Debug)]
pub struct Ledger {
    /// Counts the test's own connections, and adds every byte to `quota` too.
    meter: Arc<Usage>,
    quota: Arc<Usage>,
    budget: u64,
    /// The one admission lock.
    state: Mutex<State>,
}

#[derive(Debug, Default)]
struct State {
    owed: u64,
    /// Metered bytes already reported by tickets.
    reported: u64,
    open: u64,
    refused: Option<Refused>,
    reconciled: Reconciled,
}

impl Ledger {
    /// A ledger for a test of the provider whose usage is `quota`, capped at what is left
    /// of the quota now. The budget never grows after this. Refused when the quota is
    /// used up.
    pub fn new(quota: Arc<Usage>, budget: NonZeroU64) -> Result<Arc<Self>, Refused> {
        let budget = match quota.cap() {
            Some(cap) => match cap.saturating_sub(quota.used()) {
                0 => return Err(Refused::Quota),
                left => budget.get().min(left),
            },
            None => budget.get(),
        };
        Ok(Arc::new(Self {
            meter: Arc::new(Usage::within(Arc::clone(&quota))),
            quota,
            budget,
            state: Mutex::default(),
        }))
    }

    /// The meter for the test's connections; see [`Endpoint::with_usage`](infinidysk_nntp::Endpoint::with_usage).
    #[must_use]
    pub const fn meter(&self) -> &Arc<Usage> {
        &self.meter
    }

    #[must_use]
    pub const fn budget(&self) -> u64 {
        self.budget
    }

    /// Reserves `command`'s reply before it is sent. Reads both counters again for every
    /// command. Report the reply on the returned ticket.
    pub fn admit(self: &Arc<Self>, command: Command<'_>) -> Result<Ticket, Refused> {
        let reserved = command.reservation();
        let mut state = self.lock();
        if let Some(reason) = state.refused {
            return Err(reason);
        }
        let quota = self
            .quota
            .cap()
            .map(|cap| cap.saturating_sub(self.quota.used()));
        let received = self.meter.used();
        let owed_after = |owed: u64| {
            let owed = owed.checked_add(reserved).ok_or(Refused::Budget)?;
            if quota.is_some_and(|left| owed > left) {
                return Err(Refused::Quota);
            }
            if owed > self.budget.saturating_sub(received) {
                return Err(Refused::Budget);
            }
            Ok(owed)
        };
        let pending = received.saturating_sub(state.reported);
        let owed = owed_after(state.owed);
        match owed {
            Ok(owed) => {
                state.owed = owed;
                state.open += 1;
            }
            // A socket can advance the meter before its ticket reduces `owed`.
            // Keep the full charge, but do not latch a refusal during that gap.
            Err(_) if state.open > 0 && owed_after(state.owed.saturating_sub(pending)).is_ok() => {
                return Err(Refused::Pending);
            }
            Err(refused) => state.refused = Some(refused),
        }
        drop(state);
        owed.map(|_| Ticket {
            ledger: Arc::clone(self),
            reserved,
            arrived: 0,
            ended: false,
        })
    }

    #[must_use]
    pub fn spend(&self) -> Spend {
        let state = self.lock();
        Spend {
            budget: self.budget,
            received: self.meter.used(),
            owed: state.owed,
            open: state.open,
            refused: state.refused,
            reconciled: state.reconciled,
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// One admitted command's reservation. End it with [`finish`](Self::finish); dropping
/// it unended keeps its owed bytes charged.
#[derive(Debug)]
#[must_use = "a dropped ticket keeps its bytes charged"]
pub struct Ticket {
    ledger: Arc<Ledger>,
    reserved: u64,
    /// Bytes of the reply arrived so far.
    arrived: u64,
    ended: bool,
}

impl Ticket {
    #[must_use]
    pub const fn reserved(&self) -> u64 {
        self.reserved
    }

    /// `total` bytes of the reply have arrived so far. Call it only after the meter
    /// counted them, so a byte is briefly counted twice, never zero times. A smaller
    /// total than before changes nothing. Refused when the reply outgrows its
    /// reservation; stop sending then.
    pub fn arrived(&mut self, total: u64) -> Result<(), Refused> {
        let mut state = self.ledger.lock();
        arrive(self.reserved, &mut self.arrived, &mut state, total)
    }

    /// Ends the reservation; what did not arrive is no longer owed.
    pub fn finish(mut self, outcome: Outcome) -> Result<(), Refused> {
        let mut state = self.ledger.lock();
        let arrived = match outcome {
            Outcome::Complete { bytes } => {
                arrive(self.reserved, &mut self.arrived, &mut state, bytes)
            }
            Outcome::Missing | Outcome::Unsent | Outcome::Closed => Ok(()),
        };
        // `owed` holds this ticket's unarrived part, added at admission.
        state.owed = state
            .owed
            .saturating_sub(self.reserved.saturating_sub(self.arrived));
        state.open = state.open.saturating_sub(1);
        let count = &mut state.reconciled;
        match outcome {
            Outcome::Complete { .. } => count.complete += 1,
            Outcome::Missing => count.missing += 1,
            Outcome::Unsent => count.unsent += 1,
            Outcome::Closed => count.closed += 1,
        }
        drop(state);
        self.ended = true;
        arrived
    }
}

/// Moves the newly arrived part of a reply's `total` from owed to received.
fn arrive(reserved: u64, arrived: &mut u64, state: &mut State, total: u64) -> Result<(), Refused> {
    if total > *arrived {
        state.reported = state.reported.saturating_add(total - *arrived);
        if *arrived <= reserved && total > reserved {
            state.reconciled.overruns += 1;
        }
        state.owed = state
            .owed
            .saturating_sub(total.min(reserved) - (*arrived).min(reserved));
        *arrived = total;
    }
    if *arrived > reserved {
        state.refused = Some(Refused::Overrun);
        return Err(Refused::Overrun);
    }
    Ok(())
}

impl Drop for Ticket {
    fn drop(&mut self) {
        if !self.ended {
            let mut state = self.ledger.lock();
            state.open = state.open.saturating_sub(1);
            state.reconciled.abandoned += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MB: u64 = 1_000_000;

    fn article(bytes: u32) -> Article {
        Article {
            // 10 bytes, so a BODY reserves bytes + bytes/32 + 77.
            id: "a@provider".to_owned(),
            bytes,
        }
    }

    fn budget(bytes: u64) -> NonZeroU64 {
        NonZeroU64::new(bytes).expect("a test budget is positive")
    }

    /// Bytes read from the job's connections; the quota counts them too.
    fn receive(ledger: &Ledger, bytes: u64) {
        // `Usage::add` is the transport's; this is what it leaves behind.
        ledger.meter().set_used(ledger.meter().used() + bytes);
        ledger.quota.set_used(ledger.quota.used() + bytes);
    }

    #[test]
    fn a_body_reserves_framing_and_a_margin() {
        assert_eq!(
            Command::Body(&article(640_000)).reservation(),
            640_000 + 20_000 + 64 + 10 + 3
        );
        assert_eq!(Command::Stat(&article(640_000)).reservation(), 74);
        assert_eq!(Command::Setup.reservation(), 4_096);
    }

    #[test]
    fn bytes_of_a_pending_reply_are_charged_once() {
        let available = 1_500_000;
        let ledger = Ledger::new(Arc::new(Usage::default()), budget(available)).expect("no quota");
        let mut first = ledger
            .admit(Command::Body(&article(640_000)))
            .expect("fits");
        let reserved = first.reserved();
        receive(&ledger, 400_000);
        // Received but not yet reported: charged twice for a moment, never zero times.
        assert_eq!(
            ledger.spend().received + ledger.spend().owed,
            400_000 + reserved
        );
        assert_eq!(
            ledger.admit(Command::Body(&article(640_000))).err(),
            Some(Refused::Pending)
        );
        assert_eq!(ledger.spend().refused, None);
        first.arrived(400_000).expect("within the reservation");
        let spend = ledger.spend();
        assert_eq!((spend.received, spend.owed), (400_000, reserved - 400_000));
        // received + owed = one reservation, so a second full one fits.
        assert_eq!(spend.received + spend.owed, reserved);
        let second = ledger
            .admit(Command::Body(&article(640_000)))
            .expect("the first reply is not charged twice");
        assert_eq!(ledger.spend().owed, 2 * reserved - 400_000);

        receive(&ledger, 240_000);
        first
            .finish(Outcome::Complete { bytes: 640_000 })
            .expect("within the reservation");
        second.finish(Outcome::Unsent).expect("nothing arrived");
        let spend = ledger.spend();
        assert_eq!((spend.received, spend.owed, spend.open), (640_000, 0, 0));
        assert_eq!(
            spend.reconciled,
            Reconciled {
                complete: 1,
                unsent: 1,
                ..Reconciled::default()
            }
        );
    }

    #[test]
    fn the_budget_counts_received_and_owed_bytes() {
        let body = Command::Body(&article(640_000)).reservation();
        let ledger = Ledger::new(Arc::new(Usage::default()), budget(SETUP_BYTES + 2 * body))
            .expect("no quota");
        let setup = ledger.admit(Command::Setup).expect("fits");
        receive(&ledger, 1_000);
        setup.finish(Outcome::Closed).expect("ended");
        // Setup took 1,000 bytes of its 4,096: the rest is free again.
        let _a = ledger
            .admit(Command::Body(&article(640_000)))
            .expect("fits");
        let _b = ledger
            .admit(Command::Body(&article(640_000)))
            .expect("fits");
        assert_eq!(
            ledger.spend().received + ledger.spend().owed,
            1_000 + 2 * body
        );
        assert_eq!(
            ledger.admit(Command::Body(&article(100_000))).err(),
            Some(Refused::Budget)
        );
        // Once refused, nothing more is sent, even a command that would fit.
        assert_eq!(
            ledger.admit(Command::Stat(&article(1))).err(),
            Some(Refused::Budget)
        );
    }

    #[test]
    fn the_quota_left_bounds_owed_bytes_and_caps_the_budget() {
        let quota = Arc::new(Usage::default());
        quota.set_cap(Some(10 * MB));
        quota.set_used(9 * MB);
        let ledger = Ledger::new(Arc::clone(&quota), budget(5 * MB)).expect("1 MB left");
        assert_eq!(ledger.budget(), MB, "capped at the quota left");
        let mut first = ledger
            .admit(Command::Body(&article(640_000)))
            .expect("fits");
        receive(&ledger, 500_000);
        first.arrived(500_000).expect("within the reservation");
        // Production traffic on the same provider uses up most of the rest.
        quota.set_used(quota.used() + 300_000);
        // 200,000 left; 160,077 still owed to the first reply.
        let stat = ledger.admit(Command::Stat(&article(1))).expect("fits");
        stat.finish(Outcome::Missing).expect("ended");
        assert_eq!(
            ledger.admit(Command::Body(&article(100_000))).err(),
            Some(Refused::Quota)
        );
        first.finish(Outcome::Closed).expect("ended");
    }

    #[test]
    fn a_used_up_quota_starts_no_test() {
        let quota = Arc::new(Usage::default());
        quota.set_cap(Some(MB));
        quota.set_used(MB);
        assert_eq!(Ledger::new(quota, budget(MB)).err(), Some(Refused::Quota));
    }

    #[test]
    fn a_reply_larger_than_reserved_stops_the_test() {
        let ledger = Ledger::new(Arc::new(Usage::default()), budget(10 * MB)).expect("no quota");
        let mut ticket = ledger
            .admit(Command::Body(&article(640_000)))
            .expect("fits");
        let over = ticket.reserved() + 1;
        assert_eq!(ticket.arrived(over), Err(Refused::Overrun));
        assert_eq!(ticket.arrived(over + 10), Err(Refused::Overrun));
        assert_eq!(
            ticket.finish(Outcome::Complete { bytes: over + 10 }),
            Err(Refused::Overrun)
        );
        let spend = ledger.spend();
        assert_eq!((spend.owed, spend.reconciled.overruns), (0, 1));
        assert_eq!(
            ledger.admit(Command::Stat(&article(1))).err(),
            Some(Refused::Overrun)
        );
    }

    #[test]
    fn every_outcome_releases_what_did_not_arrive_once() {
        let ledger = Ledger::new(Arc::new(Usage::default()), budget(10 * MB)).expect("no quota");
        for outcome in [Outcome::Missing, Outcome::Closed, Outcome::Unsent] {
            let mut ticket = ledger
                .admit(Command::Body(&article(640_000)))
                .expect("fits");
            ticket.arrived(1_000).expect("within the reservation");
            ticket.finish(outcome).expect("ended");
            assert_eq!(ledger.spend().owed, 0, "{outcome:?}");
        }
        let spend = ledger.spend();
        assert_eq!(
            spend.reconciled,
            Reconciled {
                missing: 1,
                unsent: 1,
                closed: 1,
                ..Reconciled::default()
            }
        );
        assert_eq!(spend.open, 0);
    }

    #[test]
    fn a_dropped_ticket_keeps_its_bytes_charged() {
        let ledger = Ledger::new(Arc::new(Usage::default()), budget(10 * MB)).expect("no quota");
        let mut ticket = ledger
            .admit(Command::Body(&article(640_000)))
            .expect("fits");
        let reserved = ticket.reserved();
        ticket.arrived(1_000).expect("within the reservation");
        drop(ticket);
        let spend = ledger.spend();
        assert_eq!((spend.owed, spend.open), (reserved - 1_000, 0));
        assert_eq!(spend.reconciled.abandoned, 1);
    }

    #[test]
    fn overflowing_sums_are_refused() {
        let quota = Arc::new(Usage::default());
        let ledger = Ledger::new(Arc::clone(&quota), budget(u64::MAX)).expect("no quota");
        receive(&ledger, u64::MAX - 10);
        assert_eq!(
            ledger.admit(Command::Body(&article(640_000))).err(),
            Some(Refused::Budget)
        );
    }
}
