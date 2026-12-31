//! Logins of the apps and the sessions they get.
//!
//! A session belongs to one client and to the credentials it was opened with, so changed
//! credentials end it. Failed logins are throttled per address and client: one app with a
//! wrong password cannot lock out another behind the same proxy.

use std::collections::HashMap;
use std::time::Instant;

use sha2::{Digest as _, Sha256};
use uuid::Uuid;

use super::SESSION;
use crate::auth::throttle::{Client as Caller, Throttle};
use crate::config::TorrentClient;
use crate::sab::same;

/// Sessions kept at once, in total and for one client. An app opens one per process and per
/// connection test.
const MAX_SESSIONS: usize = 512;
const MAX_PER_CLIENT: usize = 32;

type Digest = [u8; 32];

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub(super) enum Refused {
    #[error("wrong username or password")]
    Credentials,
    #[error("too many failed logins")]
    Blocked,
}

struct Session {
    client: Uuid,
    credentials: Digest,
    used: Instant,
}

#[derive(Default)]
pub(super) struct Sessions {
    /// By the digest of their id, so a lookup tells nothing about the ids that exist.
    open: HashMap<Digest, Session>,
    /// Callers with the client whose username they gave, nil when there is none.
    throttle: Throttle<(Caller, Uuid)>,
}

fn credentials(client: &TorrentClient) -> Digest {
    let mut digest = Sha256::new();
    digest.update(client.username.len().to_be_bytes());
    digest.update(&client.username);
    digest.update(&client.password.0);
    digest.finalize().into()
}

impl Sessions {
    /// Opens a session for the client with these credentials. Returns its id and that client.
    pub(super) fn log_in(
        &mut self,
        caller: Caller,
        clients: &[TorrentClient],
        username: &str,
        password: &str,
        now: Instant,
    ) -> Result<(String, Uuid), Refused> {
        // Every client is compared in full, so the time taken names none.
        let (mut named, mut found) = (Uuid::nil(), None);
        for client in clients {
            let user = same(client.username.as_bytes(), username.as_bytes());
            let pass = same(client.password.0.as_bytes(), password.as_bytes());
            if user {
                named = client.id;
            }
            if user & pass & !client.password.0.is_empty() {
                found = Some(client);
            }
        }
        let attempt = self
            .throttle
            .begin((caller, named), now)
            .map_err(|_| Refused::Blocked)?;
        let Some(client) = found else {
            attempt.failed(now);
            return Err(Refused::Credentials);
        };
        attempt.succeeded();
        self.open
            .retain(|_, s| now.saturating_duration_since(s.used) < SESSION);
        self.make_room(client.id);
        let id = Uuid::new_v4().simple().to_string();
        let session = Session {
            client: client.id,
            credentials: credentials(client),
            used: now,
        };
        self.open.insert(Sha256::digest(&id).into(), session);
        Ok((id, client.id))
    }

    /// Drops the session of `client`, or of anyone, that was idle the longest.
    fn make_room(&mut self, client: Uuid) {
        let own = self.open.values().filter(|s| s.client == client).count();
        let any = self.open.len() >= MAX_SESSIONS;
        if own < MAX_PER_CLIENT && !any {
            return;
        }
        let idle = self
            .open
            .iter()
            .filter(|(_, s)| s.client == client || (any && own == 0))
            .min_by_key(|(_, s)| s.used)
            .map(|(id, _)| *id);
        if let Some(idle) = idle {
            self.open.remove(&idle);
        }
    }

    /// The client of session `id`, while its credentials are those it was opened with.
    pub(super) fn client<'a>(
        &mut self,
        id: &str,
        clients: &'a [TorrentClient],
        now: Instant,
    ) -> Option<&'a TorrentClient> {
        let id: Digest = Sha256::digest(id).into();
        let session = self.open.get_mut(&id)?;
        let client = clients
            .iter()
            .find(|c| c.id == session.client && credentials(c) == session.credentials);
        if client.is_none() || now.saturating_duration_since(session.used) >= SESSION {
            self.open.remove(&id);
            return None;
        }
        session.used = now;
        client
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Secret;

    fn client(n: u128) -> TorrentClient {
        TorrentClient {
            id: Uuid::from_u128(n),
            name: format!("client {n}"),
            username: format!("user-{n}"),
            password: Secret(format!("placeholder-{n}")),
            account: None,
            downloads: None,
        }
    }

    fn log_in(s: &mut Sessions, all: &[TorrentClient], n: u128, now: Instant) -> String {
        let c = client(n);
        s.log_in(Caller::Unknown, all, &c.username, &c.password.0, now)
            .unwrap()
            .0
    }

    #[test]
    fn a_session_belongs_to_one_client_and_its_credentials() {
        let (mut sessions, now) = (Sessions::default(), Instant::now());
        let mut clients = vec![client(1), client(2)];
        let (one, two) = (
            log_in(&mut sessions, &clients, 1, now),
            log_in(&mut sessions, &clients, 2, now),
        );
        let who = |s: &mut Sessions, id: &str, clients: &[TorrentClient], now| {
            s.client(id, clients, now).map(|c| c.id.as_u128())
        };
        assert_eq!(who(&mut sessions, &one, &clients, now), Some(1));
        assert_eq!(who(&mut sessions, &two, &clients, now), Some(2));
        assert_eq!(who(&mut sessions, "", &clients, now), None);
        assert_eq!(who(&mut sessions, &one[1..], &clients, now), None);
        // A new password ends it, also when the old one comes back.
        clients[0].password = Secret("placeholder-new".into());
        assert_eq!(who(&mut sessions, &one, &clients, now), None);
        clients[0] = client(1);
        assert_eq!(who(&mut sessions, &one, &clients, now), None);
        // So does an hour without a call, and a client that is gone.
        let later = now + SESSION;
        assert_eq!(who(&mut sessions, &two, &clients, later), None);
        let two = log_in(&mut sessions, &clients, 2, later);
        assert_eq!(who(&mut sessions, &two, &clients[..1], later), None);
    }

    #[test]
    fn a_wrong_password_blocks_only_its_own_client() {
        let (mut sessions, now) = (Sessions::default(), Instant::now());
        let clients = [client(1), client(2)];
        let mut tries = Vec::new();
        for _ in 0..7 {
            let tried = sessions.log_in(Caller::Unknown, &clients, "user-1", "wrong", now);
            tries.push(tried.unwrap_err());
        }
        assert_eq!(tries[5], Refused::Credentials);
        assert_eq!(tries[6], Refused::Blocked);
        let right = |s: &mut Sessions, n: u128, now| {
            let c = client(n);
            s.log_in(Caller::Unknown, &clients, &c.username, &c.password.0, now)
        };
        assert_eq!(right(&mut sessions, 1, now), Err(Refused::Blocked));
        assert!(right(&mut sessions, 2, now).is_ok());
        let soon = now + std::time::Duration::from_secs(2);
        assert!(right(&mut sessions, 1, soon).is_ok());
    }

    #[test]
    fn sessions_stay_bounded_and_the_idle_one_goes_first() {
        let (mut sessions, now) = (Sessions::default(), Instant::now());
        let clients: Vec<_> = (0..20).map(client).collect();
        let at = |n: u64| now + std::time::Duration::from_millis(n);
        let first = log_in(&mut sessions, &clients, 0, now);
        for n in 1..=MAX_PER_CLIENT as u64 {
            log_in(&mut sessions, &clients, 0, at(n));
        }
        assert_eq!(sessions.open.len(), MAX_PER_CLIENT);
        assert!(sessions.client(&first, &clients, at(99)).is_none());
        for n in 1..20 {
            for _ in 0..MAX_PER_CLIENT {
                log_in(&mut sessions, &clients, n, at(100));
            }
        }
        assert!(sessions.open.len() <= MAX_SESSIONS);
    }
}
