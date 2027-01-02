//! Slows password guessing at sign-in, one client at a time.
//!
//! A client gets [`FREE`] failed sign-ins. After that, each failure blocks it for twice
//! as long as the one before, from [`FIRST_BLOCK`] up to [`MAX_BLOCK`]. A successful
//! sign-in clears the client's record, and a record is forgotten [`FORGET`] after the
//! client's last failure.
//!
//! A client has at most one sign-in in flight. Parallel guesses therefore cannot slip
//! past the count, and one client cannot fill the queue for the single password-hashing
//! slot. A refused attempt is answered before any hashing.
//!
//! Clients are told apart by IP address (resolved through trusted proxies), and IPv6
//! clients by their /64, which one host usually holds whole. Blocking one client never
//! blocks another, so nobody can lock the admin out from somewhere else.

use std::collections::HashMap;
use std::hash::Hash;
use std::net::{IpAddr, Ipv6Addr};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// Failed sign-ins a client gets before it is blocked.
const FREE: u32 = 5;
const FIRST_BLOCK: Duration = Duration::from_secs(1);
const MAX_BLOCK: Duration = Duration::from_mins(15);
/// A record this long past its last failure is dropped.
const FORGET: Duration = Duration::from_hours(1);
/// Clients tracked at once. Past this, forgotten records go first, then the one whose
/// last failure is oldest. A record with a sign-in in flight is never dropped, so when
/// every record has one, a new client is refused until one ends.
const MAX_CLIENTS: usize = 4096;

/// Who is signing in, as the throttle tells clients apart.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Client {
    Ip(IpAddr),
    /// No peer address is known, as when a test calls the router directly.
    Unknown,
}

impl Client {
    pub(crate) fn new(ip: Option<IpAddr>) -> Self {
        match ip.map(|ip| ip.to_canonical()) {
            Some(IpAddr::V6(v6)) => {
                let prefix = u128::from(v6) & !(u128::from(u64::MAX));
                Self::Ip(IpAddr::V6(Ipv6Addr::from(prefix)))
            }
            Some(ip) => Self::Ip(ip),
            None => Self::Unknown,
        }
    }
}

impl std::fmt::Display for Client {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Ip(IpAddr::V6(v6)) => write!(f, "{v6}/64"),
            Self::Ip(ip) => ip.fmt(f),
            Self::Unknown => f.write_str("unknown"),
        }
    }
}

/// Why a sign-in was refused before its password was checked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Refused {
    /// Too many failures; the client may try again after this long.
    Blocked(Duration),
    /// The client already has a sign-in in flight.
    Busy,
    /// [`MAX_CLIENTS`] sign-ins are already in flight.
    Full,
}

struct Record {
    failures: u32,
    last_failure: Instant,
    blocked_until: Instant,
    in_flight: bool,
}

impl Record {
    const fn new(now: Instant) -> Self {
        Self {
            failures: 0,
            last_failure: now,
            blocked_until: now,
            in_flight: false,
        }
    }

    fn forgotten(&self, now: Instant) -> bool {
        !self.in_flight && now.saturating_duration_since(self.last_failure) >= FORGET
    }
}

struct Table<K> {
    clients: HashMap<K, Record>,
    /// Records with `in_flight` set, so a full table of them is refused without a scan.
    in_flight: usize,
}

impl<K: Copy + Eq + Hash> Table<K> {
    /// Makes room for one more record. False when every record has a sign-in in flight.
    fn make_room(&mut self, now: Instant) -> bool {
        if self.in_flight >= MAX_CLIENTS {
            return false;
        }
        self.clients.retain(|_, r| !r.forgotten(now));
        if self.clients.len() >= MAX_CLIENTS {
            // `in_flight < MAX_CLIENTS <= len`, so a record without one exists.
            let oldest = self
                .clients
                .iter()
                .filter(|(_, r)| !r.in_flight)
                .min_by_key(|(_, r)| r.last_failure)
                .map(|(client, _)| *client);
            if let Some(oldest) = oldest {
                self.clients.remove(&oldest);
            }
        }
        true
    }

    /// Clears `client`'s in-flight mark, if set.
    fn land(&mut self, client: K) {
        if let Some(record) = self.clients.get_mut(&client)
            && record.in_flight
        {
            record.in_flight = false;
            self.in_flight -= 1;
        }
    }
}

/// `K` tells the callers apart.
#[derive(Clone)]
pub(crate) struct Throttle<K = Client> {
    table: Arc<Mutex<Table<K>>>,
}

impl<K> Default for Throttle<K> {
    fn default() -> Self {
        Self {
            table: Arc::new(Mutex::new(Table {
                clients: HashMap::new(),
                in_flight: 0,
            })),
        }
    }
}

impl<K: Copy + Eq + Hash> Throttle<K> {
    fn table(&self) -> MutexGuard<'_, Table<K>> {
        // The table stays consistent between statements, so a poisoned lock is safe to use.
        self.table.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Starts a sign-in for `client`, or says why it must wait.
    pub(crate) fn begin(&self, client: K, now: Instant) -> Result<Attempt<K>, Refused> {
        let mut table = self.table();
        if table.clients.get(&client).is_some_and(|r| r.forgotten(now)) {
            table.clients.remove(&client);
        }
        if !table.clients.contains_key(&client)
            && table.clients.len() >= MAX_CLIENTS
            && !table.make_room(now)
        {
            return Err(Refused::Full);
        }
        let record = table
            .clients
            .entry(client)
            .or_insert_with(|| Record::new(now));
        let wait = record.blocked_until.saturating_duration_since(now);
        let started = if !wait.is_zero() {
            Err(Refused::Blocked(wait))
        } else if record.in_flight {
            Err(Refused::Busy)
        } else {
            record.in_flight = true;
            table.in_flight += 1;
            Ok(())
        };
        drop(table);
        started.map(|()| Attempt {
            throttle: self.clone(),
            client,
            active: true,
        })
    }
}

/// A sign-in in flight. Dropping it without an outcome (a server error, or the client
/// went away) frees the client's slot and counts nothing.
pub(crate) struct Attempt<K: Copy + Eq + Hash = Client> {
    throttle: Throttle<K>,
    client: K,
    active: bool,
}

impl<K: Copy + Eq + Hash> Attempt<K> {
    /// The password was right: the client starts over.
    pub(crate) fn succeeded(mut self) {
        let mut table = self.throttle.table();
        table.land(self.client);
        self.active = false;
        table.clients.remove(&self.client);
    }

    /// The password was wrong. Returns how long the client is now blocked, if it is.
    pub(crate) fn failed(mut self, now: Instant) -> Option<Duration> {
        let mut table = self.throttle.table();
        table.land(self.client);
        let record = table
            .clients
            .entry(self.client)
            .or_insert_with(|| Record::new(now));
        record.failures = record.failures.saturating_add(1);
        record.last_failure = now;
        let block = record
            .failures
            .checked_sub(FREE + 1)
            .map(|over| FIRST_BLOCK.saturating_mul(1 << over.min(20)).min(MAX_BLOCK));
        if let Some(block) = block {
            record.blocked_until = now + block;
        }
        self.active = false;
        drop(table);
        block
    }
}

impl<K: Copy + Eq + Hash> Drop for Attempt<K> {
    fn drop(&mut self) {
        if self.active {
            self.throttle.table().land(self.client);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: Client = Client::Ip(IpAddr::V4(std::net::Ipv4Addr::new(203, 0, 113, 9)));
    const B: Client = Client::Ip(IpAddr::V4(std::net::Ipv4Addr::new(198, 51, 100, 7)));

    fn fail(throttle: &Throttle, client: Client, now: Instant) -> Option<Duration> {
        throttle.begin(client, now).unwrap().failed(now)
    }

    #[test]
    fn blocks_after_the_free_failures_and_doubles_up_to_the_cap() {
        let throttle = Throttle::default();
        let mut now = Instant::now();
        for _ in 0..FREE {
            assert_eq!(fail(&throttle, A, now), None);
        }
        let mut blocks = Vec::new();
        for _ in 0..14 {
            let block = fail(&throttle, A, now).unwrap();
            assert_eq!(throttle.begin(A, now).err(), Some(Refused::Blocked(block)));
            blocks.push(block.as_secs());
            now += block;
        }
        assert_eq!(
            blocks,
            [1, 2, 4, 8, 16, 32, 64, 128, 256, 512, 900, 900, 900, 900]
        );
    }

    #[test]
    fn a_blocked_client_does_not_block_another() {
        let throttle = Throttle::default();
        let now = Instant::now();
        for _ in 0..=FREE {
            fail(&throttle, A, now);
        }
        assert!(matches!(throttle.begin(A, now), Err(Refused::Blocked(_))));
        assert!(throttle.begin(B, now).is_ok());
    }

    #[test]
    fn success_and_time_clear_the_record() {
        let throttle = Throttle::default();
        let now = Instant::now();
        for _ in 0..FREE {
            fail(&throttle, A, now);
        }
        throttle.begin(A, now).unwrap().succeeded();
        for _ in 0..FREE {
            assert_eq!(fail(&throttle, A, now), None);
        }
        let later = now + FORGET;
        for _ in 0..FREE {
            assert_eq!(fail(&throttle, A, later), None);
        }
        assert!(fail(&throttle, A, later).is_some());
    }

    #[test]
    fn one_sign_in_in_flight_per_client() {
        let throttle = Throttle::default();
        let now = Instant::now();
        let first = throttle.begin(A, now).unwrap();
        assert_eq!(throttle.begin(A, now).err(), Some(Refused::Busy));
        assert!(throttle.begin(B, now).is_ok());
        // Dropped without an outcome: nothing counted, the slot is free again.
        drop(first);
        for _ in 0..FREE {
            assert_eq!(fail(&throttle, A, now), None);
        }
    }

    #[test]
    fn ipv6_clients_are_told_apart_by_their_64() {
        let ip = |s: &str| Client::new(Some(s.parse().unwrap()));
        assert_eq!(ip("2001:db8:1:2::1"), ip("2001:db8:1:2:ffff::9"));
        assert_ne!(ip("2001:db8:1:2::1"), ip("2001:db8:1:3::1"));
        assert_eq!(ip("::ffff:203.0.113.9"), A);
        assert_eq!(ip("2001:db8:1:2::1").to_string(), "2001:db8:1:2::/64");
    }

    #[test]
    fn the_table_stays_bounded() {
        let throttle = Throttle::default();
        let now = Instant::now();
        for i in 0..=u32::try_from(MAX_CLIENTS).unwrap() {
            let client = Client::Ip(IpAddr::V4(i.into()));
            fail(&throttle, client, now + Duration::from_millis(i.into()));
        }
        assert_eq!(throttle.table().clients.len(), MAX_CLIENTS);
        // The oldest failure went first.
        let first = Client::Ip(IpAddr::V4(0.into()));
        assert!(!throttle.table().clients.contains_key(&first));
    }

    #[test]
    fn a_table_full_of_sign_ins_in_flight_refuses_new_clients() {
        let throttle = Throttle::default();
        let now = Instant::now();
        let clients =
            (0..u32::try_from(MAX_CLIENTS).unwrap()).map(|i| Client::Ip(IpAddr::V4(i.into())));
        let open: Vec<_> = clients.map(|c| throttle.begin(c, now).unwrap()).collect();
        let late = Client::Ip(IpAddr::V4(u32::MAX.into()));
        assert_eq!(throttle.begin(late, now).err(), Some(Refused::Full));
        assert_eq!(throttle.table().clients.len(), MAX_CLIENTS);
        // One sign-in ends: its record can now make room.
        let mut open = open.into_iter();
        open.next().unwrap().failed(now);
        let admitted = throttle.begin(late, now).unwrap();
        assert_eq!(throttle.table().clients.len(), MAX_CLIENTS);
        drop(open);
        assert_eq!(throttle.table().in_flight, 1);
        drop(admitted);
        assert_eq!(throttle.table().in_flight, 0);
    }
}

#[cfg(test)]
mod cancellation_tests {
    use super::*;
    use tokio::sync::{Semaphore, oneshot};

    #[tokio::test]
    async fn disconnected_hash_keeps_both_slots_until_work_finishes() {
        let hashing = Arc::new(Semaphore::new(1));
        let throttle = Throttle::default();
        let client = Client::Unknown;
        let attempt = throttle.begin(client, Instant::now()).unwrap();
        let (started, running) = oneshot::channel();
        let (finish, wait) = std::sync::mpsc::channel();
        let request = tokio::spawn({
            let hashing = hashing.clone();
            async move {
                super::super::run_hash(&hashing, move || {
                    started.send(()).unwrap();
                    wait.recv().unwrap();
                    attempt
                })
                .await
            }
        });
        running.await.unwrap();
        request.abort();
        assert!(matches!(request.await, Err(error) if error.is_cancelled()));
        assert_eq!(hashing.available_permits(), 0);
        assert_eq!(
            throttle.begin(client, Instant::now()).err(),
            Some(Refused::Busy)
        );
        finish.send(()).unwrap();
    }
}
