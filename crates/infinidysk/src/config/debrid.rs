//! Debrid accounts, and the logins of the apps that add torrents to them.

use std::collections::HashSet;

use super::{Error, MASK, Secret, invalid};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;

const ACCOUNTS: &str = "debrid.accounts";
const CLIENTS: &str = "torrents.clients";

const MAX_ACCOUNTS: usize = 16;
pub(crate) const MAX_CLIENTS: usize = 64;
/// Characters in a name, a username or a password.
const MAX_TEXT: usize = 100;
const MAX_TOKEN: usize = 1000;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(default)]
pub struct Debrid {
    /// At most 16 accounts, each of another provider user.
    pub accounts: Vec<DebridAccount>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub enum DebridService {
    #[serde(rename = "torbox")]
    TorBox,
    #[serde(rename = "real_debrid")]
    RealDebrid,
}

impl From<DebridService> for infinidysk_debrid::Service {
    fn from(service: DebridService) -> Self {
        match service {
            DebridService::TorBox => Self::TorBox,
            DebridService::RealDebrid => Self::RealDebrid,
        }
    }
}

impl From<infinidysk_debrid::Service> for DebridService {
    fn from(service: infinidysk_debrid::Service) -> Self {
        match service {
            infinidysk_debrid::Service::TorBox => Self::TorBox,
            infinidysk_debrid::Service::RealDebrid => Self::RealDebrid,
        }
    }
}

/// One login at a debrid service. Its files name `id`, so the id belongs to one provider
/// user for good: another user is another account.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct DebridAccount {
    /// A save that adds a user infinidysk knew before replaces it with that user's earlier
    /// id, so the files of that user work again.
    #[serde(default = "Uuid::now_v7")]
    pub id: Uuid,
    pub name: String,
    pub service: DebridService,
    /// The API token. A save asks the service whose it is before it takes a new one.
    #[serde(default)]
    pub token: Secret,
    #[serde(default = "enabled")]
    pub enabled: bool,
}

const fn enabled() -> bool {
    true
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(default)]
pub struct Torrents {
    /// At most 64 logins for the qBittorrent-compatible API, one for each app.
    pub clients: Vec<TorrentClient>,
}

/// The login of one app that adds torrents, and what it may do.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct TorrentClient {
    #[serde(default = "Uuid::now_v7")]
    pub id: Uuid,
    pub name: String,
    pub username: String,
    /// Saving an empty password makes a random one.
    #[serde(default)]
    pub password: Secret,
    /// The debrid account its torrents go to. Without one every torrent is refused.
    #[serde(default)]
    pub account: Option<Uuid>,
    /// Whether the service may download what it does not hold ready. `null` until someone
    /// chooses, and again once `account` changes: every torrent is refused until then.
    #[serde(default)]
    pub downloads: Option<bool>,
}

/// Trims `value` and checks that it is one short line.
fn check_text(value: &mut String, path: String, what: &str) -> Result<(), Error> {
    *value = value.trim().to_owned();
    check_length(value, path, what)
}

fn check_length(value: &str, path: String, what: &str) -> Result<(), Error> {
    let problem = if value.is_empty() {
        "must not be empty".to_owned()
    } else if value.chars().count() > MAX_TEXT {
        format!("must be at most {MAX_TEXT} characters")
    } else if value.contains(char::is_control) {
        "must be one line of text".to_owned()
    } else {
        return Ok(());
    };
    Err(invalid(path, format!("{what} {problem}")))
}

/// A nil id stands for "no client" and "not saved" elsewhere, so no entry may have it.
fn check_id(ids: &mut HashSet<Uuid>, id: Uuid, path: String) -> Result<(), Error> {
    if id.is_nil() || !ids.insert(id) {
        return Err(invalid(
            path,
            "Another entry already has this id".to_owned(),
        ));
    }
    Ok(())
}

impl Debrid {
    /// The dotted path of a field of the account at `index`.
    pub(crate) fn path(index: usize, field: &str) -> String {
        format!("{ACCOUNTS}.{index}.{field}")
    }

    pub(crate) fn check_values(&mut self) -> Result<(), Error> {
        if self.accounts.len() > MAX_ACCOUNTS {
            return Err(invalid(
                ACCOUNTS,
                format!("Configure at most {MAX_ACCOUNTS} debrid accounts"),
            ));
        }
        let mut ids = HashSet::new();
        for (i, account) in self.accounts.iter_mut().enumerate() {
            check_id(&mut ids, account.id, Self::path(i, "id"))?;
            check_text(&mut account.name, Self::path(i, "name"), "Account name")?;
            let token = account.token.0.trim().to_owned();
            // An HTTP header carries it, so nothing but visible ASCII can be a token.
            let problem = if token.is_empty() || token == MASK {
                Some("Enter the account's API token")
            } else if token.len() > MAX_TOKEN || !token.bytes().all(|b| b.is_ascii_graphic()) {
                Some("This is not an API token")
            } else {
                None
            };
            if let Some(problem) = problem {
                return Err(invalid(Self::path(i, "token"), problem.to_owned()));
            }
            account.token = Secret(token);
        }
        Ok(())
    }

    pub(super) fn mask(&mut self) {
        for account in &mut self.accounts {
            account.token = account.token.masked();
        }
    }

    /// Puts the saved tokens back. A token never goes to another service than the one it
    /// was saved for.
    pub(crate) fn restore(&mut self, current: &Self) -> Result<(), Error> {
        for (i, account) in self.accounts.iter_mut().enumerate() {
            let Some(saved) = current.accounts.iter().find(|a| a.id == account.id) else {
                continue;
            };
            if saved.service != account.service {
                return Err(invalid(
                    Self::path(i, "service"),
                    "An account cannot change its service. Add it as a new account.".to_owned(),
                ));
            }
            account.token.restore(&saved.token);
        }
        Ok(())
    }

    /// The accounts of these settings whose token `current` does not have, by position.
    pub(crate) fn new_tokens<'a>(
        &'a self,
        current: &'a Self,
    ) -> impl Iterator<Item = (usize, &'a DebridAccount)> {
        self.accounts.iter().enumerate().filter(|(_, account)| {
            !current
                .accounts
                .iter()
                .any(|saved| saved.id == account.id && saved.token == account.token)
        })
    }
}

impl Torrents {
    fn path(index: usize, field: &str) -> String {
        format!("{CLIENTS}.{index}.{field}")
    }

    pub(super) fn check_values(&mut self) -> Result<(), Error> {
        if self.clients.len() > MAX_CLIENTS {
            return Err(invalid(
                CLIENTS,
                format!("Configure at most {MAX_CLIENTS} torrent clients"),
            ));
        }
        let (mut ids, mut names) = (HashSet::new(), HashSet::new());
        for (i, client) in self.clients.iter_mut().enumerate() {
            check_id(&mut ids, client.id, Self::path(i, "id"))?;
            check_text(&mut client.name, Self::path(i, "name"), "Client name")?;
            check_text(&mut client.username, Self::path(i, "username"), "Username")?;
            if !names.insert(client.username.to_lowercase()) {
                return Err(invalid(
                    Self::path(i, "username"),
                    "Another torrent client uses this username".to_owned(),
                ));
            }
            if client.password.0 == MASK {
                return Err(invalid(
                    Self::path(i, "password"),
                    "Enter a password, or leave it empty for a random one".to_owned(),
                ));
            }
            check_length(&client.password.0, Self::path(i, "password"), "Password")?;
            // The choice is about one account's downloads.
            if client.account.is_none() {
                client.downloads = None;
            }
        }
        Ok(())
    }

    /// Every client's account has to be one of `accounts`.
    pub(super) fn validate(&self, accounts: &[DebridAccount]) -> Result<(), Error> {
        let missing = |client: &TorrentClient| {
            client
                .account
                .is_some_and(|id| !accounts.iter().any(|a| a.id == id))
        };
        match self.clients.iter().position(missing) {
            Some(i) => Err(invalid(
                Self::path(i, "account"),
                "This debrid account does not exist".to_owned(),
            )),
            None => Ok(()),
        }
    }

    pub(super) fn mask(&mut self) {
        for client in &mut self.clients {
            client.password = client.password.masked();
        }
    }

    /// Puts the saved passwords back, then lets the clients follow their accounts: a client
    /// loses an account that is removed, and one that moves to another account has to
    /// choose again. A client without a password gets a random one.
    pub(super) fn follow(&mut self, current: &Self, accounts: &[DebridAccount]) {
        for client in &mut self.clients {
            if let Some(saved) = current.clients.iter().find(|c| c.id == client.id) {
                client.password.restore(&saved.password);
                if client.account == saved.account
                    && !accounts.iter().any(|a| Some(a.id) == client.account)
                {
                    client.account = None;
                }
                if saved.account.is_some() && client.account != saved.account {
                    client.downloads = None;
                }
            }
            if client.password.0.is_empty() {
                client.password = Secret(Uuid::new_v4().simple().to_string());
            }
        }
    }

    /// On load: a client whose account is no longer there refuses torrents, but does not
    /// stop startup.
    pub(super) fn drop_missing_accounts(&mut self, accounts: &[DebridAccount]) {
        for client in &mut self.clients {
            if client
                .account
                .is_some_and(|id| !accounts.iter().any(|a| a.id == id))
            {
                tracing::warn!(
                    client = %client.name,
                    reason = "its debrid account is no longer in the settings",
                    "a torrent client has no account and refuses torrents"
                );
                client.account = None;
                client.downloads = None;
            }
        }
    }
}
