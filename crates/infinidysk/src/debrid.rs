//! The debrid accounts of this installation while it runs.
//!
//! [`Debrid`] is built once, before the queue, the file system and the mount, and gives
//! them the one [`Accounts`] everything opens files and adds torrents through. An account
//! says itself whether it serves, [`Accounts::suspensions`] tells when one stops, and the
//! stored state holds its jobs back.
//!
//! An account serves only for the provider user its files belong to. A token is *held*,
//! and serves nothing, until the service names that user: a save asks before it takes a
//! new token ([`Debrid::confirm`]), and [`Debrid::run`] asks for every other one in the
//! background. An account the service refuses is suspended and looked at again every hour.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use infinidysk_db::torrents::{AccountBinding, AccountState, DebridAccount};
use infinidysk_db::{Db, now_ms};
use infinidysk_debrid::{
    Account, AccountConfig, Accounts, Endpoints, Error, Profile, ReadLimits, Service, Suspension,
};
use sha2::{Digest as _, Sha256};
use tokio::sync::{Mutex, Notify};
use tokio::task::JoinSet;
use tokio::time::{Instant, sleep_until, timeout};
use tracing::{info, warn};
use uuid::Uuid;

use crate::config::{self, Preset, Settings};

mod access;
pub(crate) mod api;
pub(crate) mod checks;
pub(crate) mod health_api;
pub(crate) mod sign_in;
#[cfg(test)]
mod tests;
mod verdict;

pub(crate) use verdict::HostedFileState;

/// Replaces the addresses of both services with simulated ones, as
/// `torbox=http://127.0.0.1:4101,real_debrid=http://127.0.0.1:4102`. For tests with
/// `cargo run -p infinidysk-testkit --example fake-debrid`, never for production: the
/// accounts' tokens go to these addresses, without TLS. It takes loopback and private IP
/// addresses only.
pub const SIMULATOR: &str = "INFINIDYSK_DEBRID_SIMULATOR";

/// How long an account that serves goes without a look at its plan.
const LOOK: Duration = Duration::from_hours(6);
/// When a suspended account is looked at again.
const SUSPENDED: Duration = Duration::from_hours(1);
/// Between looks that got no answer. An account that is held starts sooner and backs off
/// to this, because it serves nothing until one succeeds.
const UNANSWERED: Duration = Duration::from_mins(30);
const HELD: Duration = Duration::from_mins(1);
/// The longest a look or a save waits for a service.
const ANSWER: Duration = Duration::from_secs(20);
const OTHER_USER: &str = "This is a different account at the service. Add it as a new account.";
const IN_LIST: &str = "This debrid account is already in the list.";
const TWICE: &str = "This debrid account is in the list twice. Remove one of the two entries.";
const DISABLED: &str = "The account is disabled. Enable it in the settings.";
const REMOVED: &str = "The account is no longer in the settings. Add the same account again to \
                       restore its files.";
const UNCONFIRMED: &str = "Waiting for the service to confirm this account.";
const USED_UP: &str = "The account has used up its allowance at the service. Files that did not \
                       play lately have to wait.";
const UNPAID: &str = "The account has no plan that allows access. Renew the plan at the service, \
                      then reconnect.";

/// See the [module](self).
pub struct Debrid {
    db: Db,
    accounts: Arc<Accounts>,
    /// The setting an environment variable fixes, when one defines the accounts.
    locked: Option<String>,
    /// Orders everything that changes an account: a save, the end of a look, a suspension.
    /// Never held while a service is asked.
    entries: Mutex<Vec<Entry>>,
    /// The last [`Entry::version`]. It never starts over, so a late answer cannot fit an
    /// account that was removed and added again.
    versions: AtomicU64,
    /// Looks for accounts that are due sooner than the loop planned.
    wake: Notify,
    /// Accounts whose refusal an earlier run stored.
    refused_before: Vec<Uuid>,
    /// Sign-ins that wait for a person.
    sign_ins: sign_in::SignIns,
}

/// An account of the settings and what is known about it.
struct Entry {
    config: AccountConfig,
    name: String,
    /// Changes with the token and the switch. A look that began before says nothing about
    /// the account after it.
    version: u64,
    /// Nobody confirmed whose token this is, so the account serves nothing.
    held: bool,
    /// The stored state is about this token, see [`Self::stored`].
    confirmed: bool,
    /// Why it cannot be an account of its service: a variable gives it the id of an account at
    /// the other one. Its token is not sent anywhere then.
    other_service: Option<String>,
    /// It serves, but the database did not take that, so its jobs still wait.
    unstored: bool,
    next_look: Instant,
    /// Looks in a row that got no answer, and why the last one did not.
    unanswered: u32,
    silence: Option<String>,
    /// What the service last said about the user, and when.
    profile: Option<(Profile, i64)>,
    /// The suspension the service caused, until it ends.
    outage: Option<Outage>,
}

struct Outage {
    state: AccountState,
    reason: String,
}

/// A token of a save and the user the service just named for it.
pub(crate) struct Confirmed {
    account: AccountConfig,
    profile: Profile,
}

/// Why a token was not taken.
#[derive(Debug, thiserror::Error)]
pub(crate) enum Refusal {
    /// About the account at this position.
    #[error("{1}")]
    Token(usize, String),
    #[error(transparent)]
    Settings(#[from] config::Error),
    #[error(transparent)]
    Db(#[from] infinidysk_db::Error),
}

/// How a look at an account ended.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Look {
    /// The same provider user answered and the account serves.
    Serves,
    /// It serves nothing, for this reason.
    Suspended(String),
    /// The service gave no usable answer; nothing changed.
    Silent(String),
    /// The account is gone, switched off or got another token in the meantime.
    Outdated,
}

impl Entry {
    fn new(version: u64, config: AccountConfig, name: String) -> Self {
        Self {
            config,
            name,
            version,
            held: true,
            confirmed: false,
            other_service: None,
            unstored: false,
            next_look: Instant::now(),
            unanswered: 0,
            silence: None,
            profile: None,
            outage: None,
        }
    }

    /// Starts over after its token or switch changed.
    fn change(&mut self, version: u64, held: bool) {
        self.version = version;
        self.held = held;
        self.unstored = false;
        self.next_look = Instant::now();
        self.unanswered = 0;
        self.silence = None;
        self.outage = None;
    }

    /// The state to store for an account that is in `state`. The stored one is about the
    /// token that was confirmed last, so a refusal of any other token only holds the jobs.
    const fn stored(&self, state: AccountState) -> AccountState {
        if self.confirmed {
            state
        } else {
            AccountState::Disabled
        }
    }

    fn answered(&mut self, profile: Profile, now: i64) {
        self.unanswered = 0;
        if self.silence.take().is_some() {
            info!(account = %self.name, service = %self.config.service.title(),
                "the debrid service answers again");
        }
        self.profile = Some((profile, now));
    }
}

fn account_config(account: &config::DebridAccount) -> AccountConfig {
    AccountConfig {
        id: account.id,
        service: account.service.into(),
        token: account.token.0.clone(),
        enabled: account.enabled,
    }
}

/// What the database knows a provider user by. It is as private as the user id, which it
/// would not take long to find by trying: keep it out of logs, the API and support packs.
pub(crate) fn identity(service: Service, user_id: &str) -> String {
    hex_digest(&format!("{service}:{user_id}"))
}

/// The hex SHA-256 of `text`.
fn hex_digest(text: &str) -> String {
    use std::fmt::Write as _;
    Sha256::digest(text)
        .iter()
        .fold(String::with_capacity(64), |mut hex, byte| {
            // Writing to a String cannot fail.
            let _ = write!(hex, "{byte:02x}");
            hex
        })
}

/// Why the account of `row` cannot be one of `service`. Its token belongs to the service it
/// was confirmed at, so nothing is asked anywhere else.
fn other_service(row: &DebridAccount, service: Service) -> Option<String> {
    let known = row.service.parse::<Service>().ok();
    let other = known.map_or(row.service.as_str(), |s| s.title());
    (row.service != service.as_str()).then(|| {
        format!(
            "This id belongs to a {other} account. Give the {} account an id of its own, or \
             another name if its entry has no id.",
            service.title()
        )
    })
}

/// Asks who the account's token belongs to.
async fn ask(account: &Account) -> Result<Profile, Error> {
    timeout(ANSWER, account.profile())
        .await
        .unwrap_or(Err(Error::Timeout))
}

const fn suspension(state: AccountState) -> Option<Suspension> {
    match state {
        AccountState::Unauthorized => Some(Suspension::Unauthorized),
        AccountState::Plan => Some(Suspension::Plan),
        AccountState::Ready | AccountState::Quota | AccountState::Disabled => None,
    }
}

/// Unix milliseconds of `at`, for people and the database.
fn unix_ms(at: Instant) -> i64 {
    let ahead = at.saturating_duration_since(Instant::now());
    now_ms().saturating_add(i64::try_from(ahead.as_millis()).unwrap_or(i64::MAX))
}

impl Debrid {
    /// Sets the accounts up as they were left, without asking a service. A stored
    /// suspension holds from here on, and a token nobody confirmed is held. `locked` is the
    /// setting an environment variable fixes, when one defines the accounts.
    pub async fn start(
        db: Db,
        settings: &Settings,
        locked: Option<String>,
        endpoints: Endpoints,
    ) -> anyhow::Result<Self> {
        let preset = settings.performance.preset;
        let accounts = Arc::new(Accounts::new(read_limits(preset), endpoints)?);
        let rows = db.debrid_accounts().await?;
        let mut debrid = Self {
            db,
            accounts,
            locked,
            entries: Mutex::default(),
            versions: AtomicU64::new(0),
            wake: Notify::new(),
            refused_before: Vec::new(),
            sign_ins: sign_in::SignIns::default(),
        };
        let mut entries: Vec<Entry> = Vec::new();
        for account in &settings.debrid.accounts {
            let config = account_config(account);
            let mut entry = Entry::new(debrid.version(), config, account.name.clone());
            if let Some(row) = rows.iter().find(|row| row.id == account.id) {
                // The stored state is about the token that was confirmed last, at the service
                // of the row. A variable, or a database from elsewhere, can bring others.
                let service = entry.config.service;
                entry.other_service = other_service(row, service);
                let digest = hex_digest(&entry.config.token);
                entry.confirmed =
                    entry.other_service.is_none() && row.token_digest.as_deref() == Some(&digest);
                let serves = matches!(row.state, AccountState::Ready | AccountState::Quota);
                entry.held = !(entry.confirmed && serves);
                entry.outage = suspension(row.state)
                    .filter(|_| entry.confirmed)
                    .map(|_| Outage {
                        state: row.state,
                        reason: row
                            .state_reason
                            .clone()
                            .unwrap_or_else(|| refused(service, row.state)),
                    });
            }
            entries.push(entry);
        }
        let refused = entries.iter().filter(|e| e.outage.is_some());
        debrid.refused_before = refused.map(|e| e.config.id).collect();
        debrid.set_up(&entries, |_| true);
        for row in &rows {
            let entry = entries.iter().find(|e| e.config.id == row.id);
            debrid.settle_switch(row, entry).await;
        }
        *debrid.entries.lock().await = entries;
        Ok(debrid)
    }

    fn version(&self) -> u64 {
        self.versions.fetch_add(1, Ordering::Relaxed)
    }

    /// The accounts everything shares. Hold on to them, never to one [`Account`] longer
    /// than a piece of work: a changed token replaces it.
    pub const fn accounts(&self) -> &Arc<Accounts> {
        &self.accounts
    }

    /// Makes [`Accounts`] those of `entries`. One that is `fresh` starts unchecked. It is let
    /// go when it may serve, or gets the suspension it was left with.
    fn set_up(&self, entries: &[Entry], fresh: impl Fn(Uuid) -> bool) {
        self.accounts
            .apply(entries.iter().map(|e| e.config.clone()).collect());
        for entry in entries
            .iter()
            .filter(|e| e.config.enabled && fresh(e.config.id))
        {
            let Some(account) = self.accounts.get(entry.config.id) else {
                continue;
            };
            if let Some(why) = entry.outage.as_ref().and_then(|o| suspension(o.state)) {
                account.suspend(why);
            } else if !entry.held {
                account.resume();
            }
        }
    }

    /// Stores that an account may not work yet or any more, so its jobs wait: it is switched
    /// off, gone from the settings, or nobody confirmed its token.
    async fn settle_switch(&self, row: &DebridAccount, entry: Option<&Entry>) {
        let reason = match entry {
            None => REMOVED,
            Some(entry) if !entry.config.enabled => DISABLED,
            Some(entry) if entry.held && entry.outage.is_none() => UNCONFIRMED,
            Some(_) => return,
        };
        if row.state != AccountState::Disabled || row.state_reason.as_deref() != Some(reason) {
            self.store(row.id, AccountState::Disabled, Some(reason), None)
                .await;
        }
    }

    /// Asks the services whose tokens `wanted` brings that `current` does not have, before
    /// any of it is saved. An account whose user was here before gets its earlier id, also
    /// in the clients that name it. Refuses a token of another user than the account's, a
    /// second account of one user, a token no service vouched for, and any change of
    /// accounts that a variable defines.
    pub(crate) async fn confirm(
        &self,
        current: &Settings,
        wanted: &mut Settings,
    ) -> Result<Vec<Confirmed>, Refusal> {
        let mut checked = wanted.debrid.clone();
        checked.restore(&current.debrid)?;
        checked.check_values()?;
        if let Some(path) = &self.locked
            && checked != current.debrid
        {
            return Err(config::Error::Locked(path.clone()).into());
        }
        // TorBox gives the same key at every sign-in. Where it refused that key before, one that
        // is entered again counts as new.
        let again = |i: usize, id: Uuid| {
            let known = self.accounts.get(id).and_then(|a| a.suspension());
            known == Some(Suspension::Unauthorized)
                && wanted.debrid.accounts[i].token.0 != config::MASK
        };
        let new: Vec<(usize, AccountConfig)> = (checked.accounts.iter().enumerate())
            .filter(|(i, account)| !current.debrid.has_token(account) || again(*i, account.id))
            .map(|(i, account)| (i, account_config(account)))
            .collect();
        if new.is_empty() {
            return Ok(Vec::new());
        }
        let rows = self.db.debrid_accounts().await?;
        for (i, account) in &new {
            let row = rows.iter().find(|row| row.id == account.id);
            if let Some(why) = row.and_then(|row| other_service(row, account.service)) {
                return Err(Refusal::Token(*i, why));
            }
        }
        let answers = futures_util::future::join_all(new.into_iter().map(|(i, account)| {
            let unsaved = self
                .accounts
                .unsaved(account.service, account.token.clone());
            async move { (i, ask(&unsaved).await, account) }
        }))
        .await;
        let mut confirmed: Vec<Confirmed> = Vec::new();
        for (i, answer, mut account) in answers {
            let refuse = |why: String| Refusal::Token(i, why);
            let profile = answer.map_err(|error| {
                let why = unusable(account.service, &error);
                refuse(format!("{why} The settings were not saved."))
            })?;
            let user = identity(account.service, &profile.user_id);
            let earlier = rows.iter().find(|row| row.identity == user).map(|r| r.id);
            let own = rows.iter().any(|row| row.id == account.id);
            if own && earlier != Some(account.id) {
                return Err(refuse(OTHER_USER.to_owned()));
            }
            let id = earlier.unwrap_or(account.id);
            let twin = checked
                .accounts
                .iter()
                .enumerate()
                .any(|(j, other)| j != i && other.id == id)
                || confirmed.iter().any(|c| {
                    c.account.service == account.service && c.profile.user_id == profile.user_id
                });
            if twin {
                return Err(refuse(IN_LIST.to_owned()));
            }
            for client in &mut wanted.torrents.clients {
                if client.account == Some(account.id) {
                    client.account = Some(id);
                }
            }
            wanted.debrid.accounts[i].id = id;
            account.id = id;
            confirmed.push(Confirmed { account, profile });
        }
        Ok(confirmed)
    }

    /// Applies saved settings. Accounts that did not change keep running; one that is gone,
    /// switched off or has another token ends its readers before this returns. A token that
    /// is not among `confirmed` is held, and so is an account that was switched on, until
    /// [`Self::run`] has asked whose it is.
    pub(crate) async fn apply(&self, settings: &Settings, confirmed: Vec<Confirmed>) {
        self.accounts
            .set_limits(read_limits(settings.performance.preset));
        let mut entries = self.entries.lock().await;
        let mut confirmed: HashMap<Uuid, Confirmed> =
            confirmed.into_iter().map(|c| (c.account.id, c)).collect();
        let mut old: HashMap<Uuid, Entry> = entries.drain(..).map(|e| (e.config.id, e)).collect();
        let (mut fresh, mut ready) = (Vec::new(), Vec::new());
        for account in &settings.debrid.accounts {
            let config = account_config(account);
            let id = config.id;
            let mut entry = match old.remove(&id) {
                // Unless the service just named its user: that ends what suspended it.
                Some(entry) if entry.config == config && !confirmed.contains_key(&id) => {
                    entries.push(Entry {
                        name: account.name.clone(),
                        ..entry
                    });
                    continue;
                }
                Some(mut entry) => {
                    entry.name.clone_from(&account.name);
                    if entry.config.token != config.token || entry.config.service != config.service
                    {
                        entry.profile = None;
                        entry.confirmed = false;
                        entry.other_service = None;
                    }
                    entry
                }
                None => Entry::new(self.version(), config.clone(), account.name.clone()),
            };
            entry.config = config;
            fresh.push(id);
            let proof = confirmed
                .remove(&id)
                .filter(|c| c.account.token == entry.config.token);
            let proved = match proof {
                Some(proof) => self.bind(&entry, proof.profile).await,
                None => None,
            };
            let suspended = self.accounts.get(id).and_then(|a| a.suspension());
            let outage = entry.outage.take();
            entry.change(self.version(), proved.is_none());
            if let Some(profile) = proved {
                let refused = suspended == Some(Suspension::Plan)
                    || outage
                        .as_ref()
                        .is_some_and(|o| o.state == AccountState::Plan);
                let unpaid = refused && !profile.paid;
                entry.confirmed = true;
                entry.next_look = Instant::now() + LOOK;
                entry.answered(profile, now_ms());
                if entry.config.enabled && unpaid {
                    // Another token does not renew the plan.
                    entry.outage = outage;
                    self.suspend(&mut entry, AccountState::Plan, UNPAID.to_owned())
                        .await;
                } else if entry.config.enabled {
                    if outage.is_some() {
                        works_again(&entry);
                    }
                    ready.push(id);
                }
            }
            entries.push(entry);
        }
        self.set_up(&entries, |id| fresh.contains(&id));
        for entry in entries.iter_mut() {
            if ready.contains(&entry.config.id) {
                self.resumed(entry).await;
            }
        }
        for id in old.into_keys().chain(fresh) {
            let entry = entries.iter().find(|e| e.config.id == id);
            match self.db.debrid_account(id).await {
                Ok(Some(row)) => self.settle_switch(&row, entry).await,
                Ok(None) => {}
                Err(error) => not_stored(&error),
            }
        }
        drop(entries);
        self.wake.notify_one();
    }

    /// Records that the service just named the account's user. `None` when that is not the
    /// user the id belongs to, or could not be recorded.
    async fn bind(&self, entry: &Entry, profile: Profile) -> Option<Profile> {
        let config = &entry.config;
        let user = identity(config.service, &profile.user_id);
        match self
            .db
            .verify_debrid_account(
                config.id,
                config.service.as_str(),
                &user,
                &hex_digest(&config.token),
                now_ms(),
            )
            .await
        {
            Ok(AccountBinding::Bound) => Some(profile),
            Ok(AccountBinding::OtherUser | AccountBinding::Known(_)) => None,
            Err(error) => {
                not_stored(&error);
                None
            }
        }
    }

    /// The state is a copy for the job worker and the next start; the account itself has
    /// changed already. Returns whether the database took it.
    async fn store(
        &self,
        id: Uuid,
        state: AccountState,
        reason: Option<&str>,
        retry_at: Option<i64>,
    ) -> bool {
        self.db
            .set_debrid_account_state(id, state, reason, retry_at, now_ms())
            .await
            .inspect_err(not_stored)
            .is_ok()
    }

    /// Stores that the account serves again and lets its jobs go on at once. They wait as
    /// long as the database does not take that, so it is tried again soon.
    async fn resumed(&self, entry: &mut Entry) {
        let id = entry.config.id;
        entry.unstored = !self.store(id, AccountState::Ready, None, None).await
            || self
                .db
                .wake_account_torrents(id)
                .await
                .inspect_err(not_stored)
                .is_err();
        entry.next_look = Instant::now() + if entry.unstored { HELD } else { LOOK };
    }

    /// Follows suspensions and looks after the accounts until it is dropped. Without
    /// accounts it only waits for the first one.
    pub async fn run(self: Arc<Self>) {
        let mut suspensions = self.accounts.suspensions();
        let mut looks = JoinSet::new();
        loop {
            let (due, next) = self.due().await;
            for id in due {
                let debrid = Arc::clone(&self);
                looks.spawn(async move { debrid.look(id, false).await });
            }
            tokio::select! {
                // What it says is not needed, nor how many were missed: `due` looks at
                // every account.
                _ = suspensions.recv() => {}
                () = self.wake.notified() => {}
                Some(_) = looks.join_next() => {}
                () = async {
                    match next {
                        Some(at) => sleep_until(at).await,
                        None => std::future::pending().await,
                    }
                } => {}
            }
        }
    }

    /// Records what suspended an account since the last time, and returns the accounts to
    /// look at now and when to come back for the others.
    async fn due(&self) -> (Vec<Uuid>, Option<Instant>) {
        let mut entries = self.entries.lock().await;
        let mut due = Vec::new();
        let mut next: Option<Instant> = None;
        for entry in entries.iter_mut().filter(|e| e.config.enabled) {
            let id = entry.config.id;
            let account = self.accounts.get(id);
            let state = match account.and_then(|a| a.suspension()) {
                Some(Suspension::Unauthorized) => Some(AccountState::Unauthorized),
                Some(Suspension::Plan) => Some(AccountState::Plan),
                _ => None,
            };
            if let Some(state) = state
                && entry.outage.as_ref().is_none_or(|o| o.state != state)
            {
                let why = refused(entry.config.service, state);
                self.suspend(entry, state, why).await;
            }
            let now = Instant::now();
            if entry.next_look <= now && entry.unstored && entry.outage.is_none() {
                // Needs no answer of the service, and comes back by itself when it fails.
                self.resumed(entry).await;
            }
            if entry.next_look <= now {
                // Moved on before the look, so that a look that is lost is repeated.
                entry.next_look = now + SUSPENDED;
                if let Some(outage) = &entry.outage {
                    let retry = Some(unix_ms(entry.next_look));
                    self.store(id, entry.stored(outage.state), Some(&outage.reason), retry)
                        .await;
                }
                due.push(id);
            }
            next = Some(next.map_or(entry.next_look, |n| n.min(entry.next_look)));
        }
        drop(entries);
        (due, next)
    }

    /// Asks whose the account's token is and acts on the answer. `asked`: a person wants
    /// the account to go on, so its jobs stop waiting even if it served all along.
    pub(crate) async fn look(&self, id: Uuid, asked: bool) -> Look {
        let mut entries = self.entries.lock().await;
        let found = entries
            .iter_mut()
            .find(|e| e.config.id == id && e.config.enabled);
        let (Some(entry), Some(account)) = (found, self.accounts.get(id)) else {
            return Look::Outdated;
        };
        if let Some(why) = entry.other_service.clone() {
            account.suspend(Suspension::Unauthorized);
            self.suspend(entry, AccountState::Unauthorized, why.clone())
                .await;
            return Look::Suspended(why);
        }
        let version = entry.version;
        drop(entries);
        let before = account.suspension();
        let answer = ask(&account).await;
        let mut entries = self.entries.lock().await;
        let Some(entry) = entries
            .iter_mut()
            .find(|e| e.config.id == id && e.version == version)
        else {
            return Look::Outdated;
        };
        let after = account.suspension();
        let look = if answer.is_ok() && after.is_some() && after != before {
            // The answer is older than what suspended the account.
            Look::Outdated
        } else {
            self.settle(entry, &account, answer, asked).await
        };
        drop(entries);
        self.wake.notify_one();
        look
    }

    async fn settle(
        &self,
        entry: &mut Entry,
        account: &Account,
        answer: Result<Profile, Error>,
        asked: bool,
    ) -> Look {
        let (state, why) = match answer {
            Ok(profile) => match self.user(entry, &profile).await {
                Ok(None) => {
                    entry.confirmed = true;
                    return self.serve(entry, account, profile, asked).await;
                }
                Ok(Some(why)) => {
                    entry.answered(profile, now_ms());
                    entry.held = true;
                    (AccountState::Unauthorized, why)
                }
                Err(error) => {
                    not_stored(&error);
                    return Self::silent(entry, "The database did not answer".to_owned());
                }
            },
            Err(Error::Unauthorized) => {
                let state = AccountState::Unauthorized;
                (state, refused(entry.config.service, state))
            }
            Err(Error::Plan(words)) => {
                let service = entry.config.service.title();
                let why = format!("{} Solve this at {service}, then reconnect.", ended(&words));
                (AccountState::Plan, why)
            }
            Err(Error::Throttled { after }) => {
                let look = Self::silent(entry, sentence(&Error::Throttled { after }.to_string()));
                entry.next_look = entry.next_look.max(Instant::now() + after);
                return look;
            }
            Err(error) => return Self::silent(entry, sentence(&error.to_string())),
        };
        if let Some(suspension) = suspension(state) {
            account.suspend(suspension);
        }
        self.suspend(entry, state, why.clone()).await;
        Look::Suspended(why)
    }

    /// `None` when `profile` is the user this account belongs to, else why it is not.
    async fn user(
        &self,
        entry: &Entry,
        profile: &Profile,
    ) -> Result<Option<String>, infinidysk_db::Error> {
        let config = &entry.config;
        let user = identity(config.service, &profile.user_id);
        let binding = self
            .db
            .verify_debrid_account(
                config.id,
                config.service.as_str(),
                &user,
                &hex_digest(&config.token),
                now_ms(),
            )
            .await?;
        Ok(match binding {
            AccountBinding::Bound => None,
            AccountBinding::OtherUser => Some(OTHER_USER.to_owned()),
            AccountBinding::Known(id) if self.accounts.get(id).is_some() => Some(TWICE.to_owned()),
            // A save gives an account its earlier id. A variable has to name it.
            AccountBinding::Known(id) => Some(match &self.locked {
                Some(path) => format!(
                    "infinidysk knows this debrid account under another id. Add \"id\": \"{id}\" \
                     to its entry in {}.",
                    config::variable(path)
                ),
                None => format!(
                    "infinidysk knows this debrid account under the id {id}. Remove it and add it \
                     again."
                ),
            }),
        })
    }

    /// Lets the account serve, now that its own user answered.
    async fn serve(
        &self,
        entry: &mut Entry,
        account: &Account,
        profile: Profile,
        asked: bool,
    ) -> Look {
        let paid = profile.paid;
        entry.answered(profile, now_ms());
        let suspended = account.suspension();
        // A read can have suspended it before anyone took note.
        let refused = suspended == Some(Suspension::Plan)
            || entry
                .outage
                .as_ref()
                .is_some_and(|o| o.state == AccountState::Plan);
        if refused && !paid {
            self.suspend(entry, AccountState::Plan, UNPAID.to_owned())
                .await;
            return Look::Suspended(UNPAID.to_owned());
        }
        if suspended.is_some() {
            if !account.resume() {
                // Only a change of the settings suspends it for good, and that look is next.
                return Look::Outdated;
            }
        } else if !asked && !entry.unstored {
            // It served all along. Leave a quota the job worker noted alone.
            entry.next_look = Instant::now() + LOOK;
            return Look::Serves;
        }
        entry.held = false;
        self.resumed(entry).await;
        if entry.outage.take().is_some() {
            works_again(entry);
        }
        Look::Serves
    }

    /// Records that the service refuses the account, with one line for each outage.
    async fn suspend(&self, entry: &mut Entry, state: AccountState, reason: String) {
        entry.next_look = Instant::now() + SUSPENDED;
        let known = entry.outage.as_ref().is_some_and(|o| o.state == state);
        if !known {
            warn!(account = %entry.name, service = %entry.config.service.title(), %reason,
                "a debrid account is suspended; its files cannot be read");
        }
        let retry = Some(unix_ms(entry.next_look));
        self.store(entry.config.id, entry.stored(state), Some(&reason), retry)
            .await;
        entry.outage = Some(Outage { state, reason });
    }

    /// Records a look that settled nothing, with one line until the service answers.
    fn silent(entry: &mut Entry, reason: String) -> Look {
        let wait = if entry.outage.is_some() {
            SUSPENDED
        } else if entry.held || entry.unstored {
            HELD.saturating_mul(1 << entry.unanswered.min(5))
                .min(UNANSWERED)
        } else {
            UNANSWERED
        };
        entry.next_look = Instant::now() + wait;
        entry.unanswered = entry.unanswered.saturating_add(1);
        if entry.silence.is_none() {
            warn!(account = %entry.name, service = %entry.config.service.title(), %reason,
                "could not check a debrid account");
        }
        entry.silence = Some(reason.clone());
        Look::Silent(reason)
    }
}

fn works_again(entry: &Entry) {
    info!(account = %entry.name, service = %entry.config.service.title(),
        "the debrid account works again");
}

fn not_stored(error: &infinidysk_db::Error) {
    warn!(reason = %error, "could not store the state of a debrid account");
}

/// An error's text as a sentence of its own.
fn sentence(text: &str) -> String {
    let mut chars = text.chars();
    let first = chars.next().into_iter().flat_map(char::to_uppercase);
    first.chain(chars).collect()
}

/// A service's own words with exactly one period at their end.
fn ended(text: &str) -> String {
    format!("{}.", text.trim_end_matches('.'))
}

/// Why the service refuses an account, and what to do, when it gave no words of its own.
fn refused(service: Service, state: AccountState) -> String {
    let service = service.title();
    match state {
        AccountState::Unauthorized => {
            format!(
                "{service} no longer accepts the token or the sign-in of this account. Sign in \
                 again, or give it a new token."
            )
        }
        _ => format!(
            "{service} does not allow this account access. Check at the service whether the \
             plan runs, the account is open and the address of this server is allowed. Then \
             reconnect."
        ),
    }
}

/// Why a token does not work, for the person who typed it.
fn unusable(service: Service, error: &Error) -> String {
    let service = service.title();
    match error {
        Error::Unauthorized => format!("{service} rejected this token."),
        Error::Plan(words) => ended(words),
        error => ended(&format!("{service} did not confirm this token: {error}")),
    }
}

/// How far hosted files are read ahead under `preset`.
const fn read_limits(preset: Preset) -> ReadLimits {
    match preset {
        Preset::Balanced => ReadLimits::BALANCED,
        Preset::MaxPlayback => ReadLimits::MAX_PLAYBACK,
        Preset::LowResources => ReadLimits::LOW_RESOURCES,
    }
}

/// The services' own addresses, or those [`SIMULATOR`] names in `vars`.
pub(crate) fn endpoints(vars: &[(String, String)]) -> Result<Endpoints, config::Error> {
    let Some((_, value)) = vars.iter().find(|(name, _)| name == SIMULATOR) else {
        return Ok(Endpoints::default());
    };
    let bad = |reason| config::Error::Input {
        path: SIMULATOR.to_owned(),
        reason,
    };
    let (mut torbox, mut real_debrid) = (None, None);
    for part in value.split(',') {
        let (service, url) = part
            .trim()
            .split_once('=')
            .ok_or_else(|| bad("expected torbox=URL,real_debrid=URL"))?;
        let url = simulated(url)
            .ok_or_else(|| bad("takes http:// addresses with a loopback or private IP only"))?;
        match service {
            "torbox" => torbox = Some(url),
            "real_debrid" => real_debrid = Some(url),
            _ => return Err(bad("expected torbox=URL,real_debrid=URL")),
        }
    }
    let (Some(torbox), Some(real_debrid)) = (torbox, real_debrid) else {
        return Err(bad("needs both torbox and real_debrid"));
    };
    let real_debrid = real_debrid
        .join("rest/1.0/")
        .map_err(|_| bad("expected torbox=URL,real_debrid=URL"))?;
    Ok(Endpoints::simulated(torbox, real_debrid))
}

/// Logs that [`SIMULATOR`] is in effect.
pub(crate) fn warn_simulator(vars: &[(String, String)]) {
    if vars.iter().any(|(name, _)| name == SIMULATOR) {
        warn!(
            variable = SIMULATOR,
            "debrid services are simulated: every debrid token goes to a test address. Never \
             use this in production"
        );
    }
}

/// The origin of a simulated service: an IP address, so that no name can lead elsewhere.
fn simulated(url: &str) -> Option<reqwest::Url> {
    let url = reqwest::Url::parse(url).ok()?;
    let host = url.host_str()?.trim_matches(['[', ']']);
    let local = match host.parse::<IpAddr>().ok()?.to_canonical() {
        IpAddr::V4(ip) => ip.is_loopback() || ip.is_private(),
        IpAddr::V6(ip) => ip.is_loopback() || ip.is_unique_local(),
    };
    let bare = url.username().is_empty()
        && url.password().is_none()
        && url.path() == "/"
        && url.query().is_none()
        && url.fragment().is_none();
    (local && bare && matches!(url.scheme(), "http" | "https")).then_some(url)
}
