//! The debrid accounts of this installation while it runs.
//!
//! [`Debrid`] is built once, before the queue, the file system and the mount, and gives
//! each of them the two things they need:
//!
//! - [`Debrid::accounts`]: the one [`Accounts`] everything opens files and adds torrents
//!   through.
//! - [`Debrid::standing`]: which accounts serve and why the others do not. It is a state,
//!   not a list of events, so whoever looks late or starts late misses nothing.
//!
//! An account serves only for the provider user its files belong to. A token is *held*,
//! and serves nothing, until the service names that user: a save asks before it takes a
//! new token ([`Debrid::confirm`]), and [`Debrid::run`] asks for every other one in the
//! background. An account the service refuses is suspended and looked at again every hour.

use std::collections::{BTreeMap, HashMap};
use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

use infinidysk_db::torrents::{AccountBinding, AccountState, DebridAccount};
use infinidysk_db::{Db, now_ms};
use infinidysk_debrid::{
    Account, AccountConfig, Accounts, Endpoints, Error, Profile, ReadLimits, Service, Suspension,
};
use sha2::{Digest as _, Sha256};
use tokio::sync::{Mutex, Notify, watch};
use tokio::task::JoinSet;
use tokio::time::{Instant, sleep_until, timeout};
use tracing::{info, warn};
use uuid::Uuid;

use crate::config::{self, Preset, Settings};

mod access;
pub(crate) mod api;
pub(crate) mod checks;
pub(crate) mod health_api;
#[cfg(test)]
mod tests;
mod verdict;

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
/// A plan can look fine and still be refused. After such a suspension ended by itself, the
/// same one is the same outage for this long.
const STEADY: Duration = Duration::from_hours(1);

const OTHER_USER: &str = "This token belongs to a different account. Add it as a new account.";
const IN_LIST: &str = "This debrid account is already in the list.";

/// Every account in the settings and, while it serves nothing, why. An account that is
/// absent has been removed: [`Accounts::get`] does not know it either.
pub type Standing = BTreeMap<Uuid, Option<Suspension>>;

/// See the [module](self).
pub struct Debrid {
    db: Db,
    accounts: Arc<Accounts>,
    standing: watch::Sender<Arc<Standing>>,
    /// Orders everything that changes an account: a save, the end of a look, a suspension.
    /// Never held while a service is asked.
    entries: Mutex<Vec<Entry>>,
    /// Looks for accounts that are due sooner than the loop planned.
    wake: Notify,
}

/// An account of the settings and what is known about it.
struct Entry {
    config: AccountConfig,
    name: String,
    /// Counts changes of the token and the switch. A look that began before one says
    /// nothing about the account after it.
    version: u64,
    /// Nobody confirmed whose token this is, so the account serves nothing.
    held: bool,
    next_look: Instant,
    /// Looks in a row that got no answer, and why the last one did not.
    unanswered: u32,
    silence: Option<String>,
    /// What the service last said about the user, and when.
    profile: Option<(Profile, i64)>,
    outage: Option<Outage>,
}

/// A suspension the service caused.
struct Outage {
    state: AccountState,
    reason: String,
    /// When it ended by itself. Kept until that proves true, see [`STEADY`].
    ended: Option<Instant>,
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
    fn new(config: AccountConfig, name: String) -> Self {
        Self {
            config,
            name,
            version: 0,
            held: true,
            next_look: Instant::now(),
            unanswered: 0,
            silence: None,
            profile: None,
            outage: None,
        }
    }

    /// The outage that lasts, not one that ended and is only watched.
    fn lasting(&self) -> Option<&Outage> {
        self.outage.as_ref().filter(|o| o.ended.is_none())
    }

    /// Starts over after its token or switch changed.
    fn change(&mut self, held: bool) {
        self.version += 1;
        self.held = held;
        self.next_look = Instant::now();
        self.unanswered = 0;
        self.silence = None;
        self.outage = None;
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
    use std::fmt::Write as _;
    Sha256::digest(format!("{service}:{user_id}")).iter().fold(
        String::with_capacity(64),
        |mut hex, byte| {
            // Writing to a String cannot fail.
            let _ = write!(hex, "{byte:02x}");
            hex
        },
    )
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
    /// suspension holds from here on. `variables`: environment variables define the
    /// accounts, so a token may have changed without anyone asking whose it is.
    pub async fn start(
        db: Db,
        settings: &Settings,
        variables: bool,
        endpoints: Endpoints,
    ) -> anyhow::Result<Self> {
        let preset = settings.performance.preset;
        let accounts = Arc::new(Accounts::new(read_limits(preset), endpoints)?);
        let rows = db.debrid_accounts().await?;
        let mut entries: Vec<Entry> = Vec::new();
        for account in &settings.debrid.accounts {
            let mut entry = Entry::new(account_config(account), account.name.clone());
            if let Some(row) = rows.iter().find(|row| row.id == account.id) {
                // A save that switches an account on asks first, as this start does now.
                entry.held = variables || row.state == AccountState::Disabled;
                entry.outage = suspension(row.state).map(|_| Outage {
                    state: row.state,
                    reason: row.state_reason.clone().unwrap_or_default(),
                    ended: None,
                });
            }
            entries.push(entry);
        }
        let debrid = Self {
            db,
            accounts,
            standing: watch::Sender::default(),
            entries: Mutex::default(),
            wake: Notify::new(),
        };
        debrid.set_up(&entries, |_| true);
        for row in &rows {
            let entry = entries.iter().find(|e| e.config.id == row.id);
            debrid.settle_switch(row, entry).await?;
        }
        *debrid.entries.lock().await = entries;
        Ok(debrid)
    }

    /// The accounts everything shares. Hold on to them, never to one [`Account`] longer
    /// than a piece of work: a changed token replaces it.
    pub const fn accounts(&self) -> &Arc<Accounts> {
        &self.accounts
    }

    /// Follows which accounts serve. When an account turns up suspended here, its readers
    /// have already ended and new ones are refused: drop what is cached of its files. When
    /// it serves again, the same provider user was confirmed: wake its work.
    pub fn standing(&self) -> watch::Receiver<Arc<Standing>> {
        self.standing.subscribe()
    }

    /// Makes [`Accounts`] those of `entries`, with the ones that are `fresh` suspended from
    /// the start unless they may serve.
    fn set_up(&self, entries: &[Entry], fresh: impl Fn(Uuid) -> bool) {
        let waits = |e: &Entry| fresh(e.config.id) && (e.held || e.lasting().is_some());
        // An account that starts switched off is suspended before anyone can get it.
        self.accounts.apply(
            entries
                .iter()
                .map(|e| AccountConfig {
                    enabled: e.config.enabled && !waits(e),
                    ..e.config.clone()
                })
                .collect(),
        );
        for entry in entries.iter().filter(|e| e.config.enabled && waits(e)) {
            if let Some(account) = self.accounts.get(entry.config.id) {
                account.suspend(entry.why_held());
            }
        }
        let ids: Vec<Uuid> = entries.iter().map(|e| e.config.id).collect();
        self.publish(&ids);
    }

    fn suspension(&self, id: Uuid) -> Option<Suspension> {
        self.accounts
            .get(id)
            .map_or(Some(Suspension::Removed), |account| account.suspension())
    }

    /// Tells [`Self::standing`] what changed, without waiting for anything.
    fn announce(&self) {
        let ids: Vec<Uuid> = self.standing.borrow().keys().copied().collect();
        self.publish(&ids);
    }

    fn publish(&self, ids: &[Uuid]) {
        self.standing.send_if_modified(|standing| {
            let now: Standing = ids.iter().map(|&id| (id, self.suspension(id))).collect();
            if now == **standing {
                return false;
            }
            *standing = Arc::new(now);
            true
        });
    }

    /// Stores that an account is switched off or gone from the settings, so its jobs wait.
    async fn settle_switch(
        &self,
        row: &DebridAccount,
        entry: Option<&Entry>,
    ) -> Result<(), infinidysk_db::Error> {
        let reason = match entry {
            None => "The account is no longer in the settings",
            Some(entry) if !entry.config.enabled => "The account is switched off",
            Some(_) => return Ok(()),
        };
        if row.state != AccountState::Disabled || row.state_reason.as_deref() != Some(reason) {
            self.db
                .set_debrid_account_state(
                    row.id,
                    AccountState::Disabled,
                    Some(reason),
                    None,
                    now_ms(),
                )
                .await?;
        }
        Ok(())
    }

    /// Asks the services whose tokens `wanted` brings that `current` does not have, before
    /// any of it is saved. An account whose user was here before gets its earlier id, also
    /// in the clients that name it. Refuses a token of another user than the account's, a
    /// second account of one user, and a token no service vouched for.
    pub(crate) async fn confirm(
        &self,
        current: &Settings,
        wanted: &mut Settings,
    ) -> Result<Vec<Confirmed>, Refusal> {
        let mut checked = wanted.debrid.clone();
        checked.restore(&current.debrid)?;
        checked.check_values()?;
        let new: Vec<(usize, AccountConfig)> = checked
            .new_tokens(&current.debrid)
            .map(|(i, account)| (i, account_config(account)))
            .collect();
        if new.is_empty() {
            return Ok(Vec::new());
        }
        let answers = futures_util::future::join_all(new.into_iter().map(|(i, account)| {
            let unsaved = self
                .accounts
                .unsaved(account.service, account.token.clone());
            async move { (i, ask(&unsaved).await, account) }
        }))
        .await;
        let rows = self.db.debrid_accounts().await?;
        let mut confirmed: Vec<(usize, Confirmed)> = Vec::new();
        for (i, answer, mut account) in answers {
            let refuse = |why: String| Refusal::Token(i, why);
            let profile = answer.map_err(|error| refuse(unusable(account.service, &error)))?;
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
                || confirmed.iter().any(|(_, c)| {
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
            confirmed.push((i, Confirmed { account, profile }));
        }
        Ok(confirmed.into_iter().map(|(_, c)| c).collect())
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
                Some(entry) if entry.config == config => {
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
                    }
                    entry
                }
                None => Entry::new(config.clone(), account.name.clone()),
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
            if proved.is_some() && entry.lasting().is_some() {
                works_again(&entry);
            }
            entry.change(proved.is_none());
            if let Some(profile) = proved {
                entry.next_look = Instant::now() + LOOK;
                entry.answered(profile, now_ms());
                if entry.config.enabled {
                    ready.push(id);
                }
            }
            entries.push(entry);
        }
        self.set_up(&entries, |id| fresh.contains(&id));
        for id in ready {
            self.resumed(id).await;
        }
        for id in old.into_keys().chain(fresh) {
            let entry = entries.iter().find(|e| e.config.id == id);
            let settled = match self.db.debrid_account(id).await {
                Ok(Some(row)) => self.settle_switch(&row, entry).await,
                Ok(None) => Ok(()),
                Err(error) => Err(error),
            };
            if let Err(error) = settled {
                not_stored(&error);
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
            .verify_debrid_account(config.id, config.service.as_str(), &user, now_ms())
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

    /// The state is a copy for the job worker and the next start. The account itself has
    /// changed already, so a failed write is reported and not repeated.
    async fn store(
        &self,
        id: Uuid,
        state: AccountState,
        reason: Option<&str>,
        retry_at: Option<i64>,
    ) {
        if let Err(error) = self
            .db
            .set_debrid_account_state(id, state, reason, retry_at, now_ms())
            .await
        {
            not_stored(&error);
        }
    }

    /// Stores that the account serves again and lets its jobs go on at once.
    async fn resumed(&self, id: Uuid) {
        self.store(id, AccountState::Ready, None, None).await;
        if let Err(error) = self.db.wake_account_torrents(id).await {
            not_stored(&error);
        }
    }

    /// Follows suspensions and looks after the accounts until it is dropped. Without
    /// accounts it only waits for the first one.
    pub async fn run(self: Arc<Self>) {
        let mut suspensions = self.accounts.suspensions();
        let mut looks = JoinSet::new();
        loop {
            self.announce();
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
            let state = match self.suspension(id) {
                Some(Suspension::Unauthorized) => Some(AccountState::Unauthorized),
                Some(Suspension::Plan) => Some(AccountState::Plan),
                _ => None,
            };
            if let Some(state) = state
                && entry.lasting().is_none()
            {
                let why = suspension(state).map(|s| sentence(&s.to_string()));
                self.suspend(entry, state, why.unwrap_or_default()).await;
            }
            let now = Instant::now();
            if let Some(outage) = &entry.outage
                && let Some(ended) = outage.ended
            {
                if now < ended + STEADY {
                    next = Some(next.map_or(ended + STEADY, |n| n.min(ended + STEADY)));
                } else {
                    entry.outage = None;
                    works_again(entry);
                }
            }
            if entry.next_look <= now {
                // Moved on before the look, so that a look that is lost is repeated.
                entry.next_look = now + SUSPENDED;
                if let Some(outage) = entry.lasting() {
                    let retry = Some(unix_ms(entry.next_look));
                    self.store(id, outage.state, Some(&outage.reason), retry)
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
    /// the account back, so it is tried again whatever the plan looks like.
    pub(crate) async fn look(&self, id: Uuid, asked: bool) -> Look {
        let version = {
            let entries = self.entries.lock().await;
            entries
                .iter()
                .find(|e| e.config.id == id && e.config.enabled)
                .map(|e| e.version)
        };
        let (Some(version), Some(account)) = (version, self.accounts.get(id)) else {
            return Look::Outdated;
        };
        let answer = ask(&account).await;
        let mut entries = self.entries.lock().await;
        let Some(entry) = entries
            .iter_mut()
            .find(|e| e.config.id == id && e.version == version)
        else {
            return Look::Outdated;
        };
        let look = self.settle(entry, &account, answer, asked).await;
        drop(entries);
        self.announce();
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
                Ok(None) => return self.serve(entry, account, profile, asked).await,
                Ok(Some(why)) => {
                    entry.answered(profile, now_ms());
                    entry.held = true;
                    (AccountState::Unauthorized, why.to_owned())
                }
                Err(error) => {
                    not_stored(&error);
                    return Self::silent(entry, "The database did not answer".to_owned());
                }
            },
            Err(error @ Error::Unauthorized) => {
                (AccountState::Unauthorized, sentence(&error.to_string()))
            }
            Err(Error::Plan(why)) => (AccountState::Plan, why),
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
    ) -> Result<Option<&'static str>, infinidysk_db::Error> {
        let config = &entry.config;
        let user = identity(config.service, &profile.user_id);
        let binding = self
            .db
            .verify_debrid_account(config.id, config.service.as_str(), &user, now_ms())
            .await?;
        Ok(match binding {
            AccountBinding::Bound => None,
            AccountBinding::OtherUser => Some(OTHER_USER),
            // A save would have given it that id. A variable has to name it.
            AccountBinding::Known(_) => Some(
                "infinidysk knows this debrid account under another id. Remove it and add it \
                 again, or give it its earlier id in the environment variable.",
            ),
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
        let id = entry.config.id;
        let was_paid = entry.profile.as_ref().is_some_and(|(p, _)| p.paid);
        let paid = profile.paid;
        entry.answered(profile, now_ms());
        let outage = entry.lasting().map(|o| (o.state, o.reason.clone()));
        if let Some((AccountState::Plan, why)) = &outage
            && !paid
            && !asked
        {
            let why = why.clone();
            self.suspend(entry, AccountState::Plan, why.clone()).await;
            return Look::Suspended(why);
        }
        if account.suspension().is_some() {
            account.resume();
            if account.suspension().is_some() {
                // Only a change of the settings suspends it for good, and that look is next.
                return Look::Outdated;
            }
        } else if !asked {
            // It served all along. Leave a quota the job worker noted alone.
            entry.next_look = Instant::now() + LOOK;
            return Look::Serves;
        }
        entry.next_look = Instant::now() + LOOK;
        entry.held = false;
        self.announce();
        self.resumed(id).await;
        if let Some((state, _)) = outage {
            // A paid plan was refused before, so it may be again at the next request.
            let doubtful = state == AccountState::Plan && was_paid && !asked;
            if doubtful && let Some(outage) = &mut entry.outage {
                outage.ended = Some(Instant::now());
            } else {
                entry.outage = None;
                works_again(entry);
            }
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
        self.store(entry.config.id, state, Some(&reason), retry)
            .await;
        entry.outage = Some(Outage {
            state,
            reason,
            ended: None,
        });
    }

    /// Records a look that settled nothing, with one line until the service answers.
    fn silent(entry: &mut Entry, reason: String) -> Look {
        let wait = if entry.lasting().is_some() {
            SUSPENDED
        } else if entry.held {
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

impl Entry {
    /// Why it serves nothing before anyone looked at it.
    fn why_held(&self) -> Suspension {
        // No suspension says "not confirmed yet"; this one is about the token too.
        self.lasting()
            .and_then(|o| suspension(o.state))
            .unwrap_or(Suspension::Replaced)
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

/// Why a token was not taken, for the person who typed it.
fn unusable(service: Service, error: &Error) -> String {
    let service = service.title();
    match error {
        Error::Unauthorized => format!("{service} rejected this token."),
        Error::Plan(why) => why.clone(),
        error => format!("{service} did not confirm this token, so it was not saved: {error}."),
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
