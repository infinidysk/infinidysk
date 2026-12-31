//! The one answer to "how is this file?" for files a debrid account serves: a state, a
//! sentence and one next action. The API, the log and notifications all use it, so they
//! cannot disagree. It reads what is stored and asks nobody.
//!
//! For one file the account comes first: while it serves nothing, no file of it can be read,
//! whatever is known about the file. In a list of files each row keeps its own state, and the
//! trouble of the account is told once, at the account.

use infinidysk_core::ByteRange;
use infinidysk_db::torrents::{
    Fault, FaultKind, HOSTED_MISS_GAP_MS, HandoffState, HostedState, TorrentFile,
};
use infinidysk_debrid::Service;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;

use super::api::{DebridAccountView, DebridState};
use super::sentence;
use crate::config::DebridService;

/// How a hosted file is doing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum HostedFileState {
    /// Nothing speaks against it. That is no promise that it plays: only a read proves it.
    Available,
    /// Nothing is known yet.
    Unchecked,
    /// The last check proved nothing. What was known before still stands.
    Unknown,
    /// The service says that it cannot serve the file now. After a day of that it is missing.
    Unavailable,
    /// The service has the file again after it was missing. A read has to prove it.
    Returned,
    /// Bytes a player waited for did not come, and no verified read covered them since.
    ReadFailed,
    /// The service said once that it does not have the file. A second check decides.
    Suspected,
    /// The service does not have the file any more.
    Missing,
    /// The account serves nothing now, so this file cannot be read either. Only the answer
    /// about one file says so; rows of a list keep their own state.
    AccountDown,
}

impl From<HostedState> for HostedFileState {
    fn from(state: HostedState) -> Self {
        match state {
            HostedState::Available => Self::Available,
            HostedState::Unchecked => Self::Unchecked,
            HostedState::Unknown => Self::Unknown,
            HostedState::Unavailable => Self::Unavailable,
            HostedState::Returned => Self::Returned,
            HostedState::ReadFailed => Self::ReadFailed,
            HostedState::Suspected => Self::Suspected,
            HostedState::Missing => Self::Missing,
        }
    }
}

impl HostedFileState {
    /// The stored state to filter by. `None` for one that is not a file's own.
    pub(super) const fn stored(self) -> Option<HostedState> {
        Some(match self {
            Self::Available => HostedState::Available,
            Self::Unchecked => HostedState::Unchecked,
            Self::Unknown => HostedState::Unknown,
            Self::Unavailable => HostedState::Unavailable,
            Self::Returned => HostedState::Returned,
            Self::ReadFailed => HostedState::ReadFailed,
            Self::Suspected => HostedState::Suspected,
            Self::Missing => HostedState::Missing,
            Self::AccountDown => return None,
        })
    }
}

/// The one thing to do next.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum HostedAction {
    /// Nothing.
    None,
    /// Nothing for a person: infinidysk looks again by itself.
    Wait,
    /// Run Check access on the file.
    CheckAccess,
    /// Reconnect the account.
    Reconnect,
    /// Switch the account on.
    EnableAccount,
    /// Add the account again. Its files work again with the same user.
    AddAccount,
    /// Look at the file in the Arr that has it, and choose another release there.
    ReviewInArr,
    /// No Arr has the file. Decide here whether to keep or remove it.
    Review,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum HostedFaultKind {
    /// The service or its file host did not deliver.
    Unavailable,
    /// Other bytes than the file's came, or nothing proved that they are the same.
    Changed,
    /// The answer was short or malformed.
    Invalid,
}

/// Bytes a player or a check waited for and did not get.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, ToSchema)]
pub struct HostedFault {
    kind: HostedFaultKind,
    /// Why the latest of them failed.
    reason: String,
    /// When reads first and last failed, Unix milliseconds.
    first_at: i64,
    last_at: i64,
    /// How many of these bytes no verified read has covered since. Absent when it is not
    /// known which ones failed.
    left_bytes: Option<u64>,
    /// Where they are.
    left: Vec<HostedRange>,
}

/// Bytes `start` up to but without `end`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, ToSchema)]
pub struct HostedRange {
    start: u64,
    end: u64,
}

impl From<&Fault> for HostedFault {
    fn from(fault: &Fault) -> Self {
        Self {
            kind: match fault.kind {
                FaultKind::Unavailable => HostedFaultKind::Unavailable,
                FaultKind::Changed => HostedFaultKind::Changed,
                FaultKind::Invalid => HostedFaultKind::Invalid,
            },
            reason: fault.reason.clone(),
            first_at: fault.at,
            last_at: fault.seen_at,
            left_bytes: (!fault.left.is_empty()).then(|| bytes(&fault.left)),
            left: fault
                .left
                .iter()
                .map(|r| HostedRange {
                    start: r.start,
                    end: r.end,
                })
                .collect(),
        }
    }
}

pub(super) fn bytes(ranges: &[ByteRange]) -> u64 {
    ranges.iter().map(|r| r.end - r.start).sum()
}

/// What is known about access to one hosted file. All times are Unix milliseconds.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, ToSchema)]
pub struct HostedFileHealth {
    account: Uuid,
    /// The account's name in the settings; absent once it left them.
    account_name: Option<String>,
    /// Absent when this version does not know the service.
    service: Option<DebridService>,
    pub(super) state: HostedFileState,
    /// The state in a sentence, with the reason.
    pub(super) summary: String,
    pub(super) action: HostedAction,
    /// When the account's list last named the file, or at Real-Debrid its torrent. That
    /// proves little there: the list also names torrents whose files are dead.
    listed_at: Option<i64>,
    /// When the publication or a lookup last proved that the service has it, or that it does
    /// not.
    proved_at: Option<i64>,
    /// When the last lookup of this file ended, whatever it proved.
    checked_at: Option<i64>,
    /// When the next lookup of its own is due. Absent when none is planned.
    next_check_at: Option<i64>,
    /// Since when lookups find it absent.
    missed_at: Option<i64>,
    /// Since when every lookup with an answer says that the service cannot serve it.
    unavailable_at: Option<i64>,
    /// When bytes of it were last read and verified, to the hour.
    read_ok_at: Option<i64>,
    fault: Option<HostedFault>,
}

/// What a file's sentence says about its account.
#[derive(Clone, Copy)]
pub(super) struct Context<'a> {
    pub(super) account: Option<&'a DebridAccountView>,
    /// Routine checks run.
    pub(super) routine: bool,
}

impl Context<'_> {
    /// The name people know the service by.
    pub(super) fn service(&self) -> &'static str {
        self.account
            .map_or("The debrid service", |a| Service::from(a.service).title())
    }

    /// Why the account serves nothing, and what to do; `None` while it serves.
    pub(super) fn down(&self) -> Option<(String, HostedAction)> {
        let Some(account) = self.account else {
            return Some((
                "The debrid account is not known here. Add it in settings to play again."
                    .to_owned(),
                HostedAction::AddAccount,
            ));
        };
        let name = account.name.as_deref().unwrap_or_default();
        let why = account.reason.as_deref().unwrap_or_default();
        let why = why.trim().trim_end_matches('.');
        Some(match account.state {
            DebridState::Ready | DebridState::Quota => return None,
            DebridState::Checking => (
                format!(
                    "infinidysk waits for {} to confirm the account {name}.",
                    self.service()
                ),
                HostedAction::Wait,
            ),
            DebridState::Unauthorized | DebridState::Plan if why.is_empty() => (
                format!("The account {name} cannot be used."),
                HostedAction::Reconnect,
            ),
            DebridState::Unauthorized | DebridState::Plan => (
                format!("The account {name} cannot be used: {why}."),
                HostedAction::Reconnect,
            ),
            DebridState::Disabled => (
                format!("The account {name} is disabled. Enable it to play again."),
                HostedAction::EnableAccount,
            ),
            DebridState::Removed => (
                format!(
                    "This {} account is no longer in settings. Add it again to restore access.",
                    self.service()
                ),
                HostedAction::AddAccount,
            ),
        })
    }
}

impl HostedFileHealth {
    /// The answer about one file, where an account that serves nothing comes first.
    pub(super) fn of(file: &TorrentFile, context: Context<'_>) -> Self {
        let mut health = Self::row(file, context);
        if let Some((why, action)) = context.down() {
            health.state = HostedFileState::AccountDown;
            health.summary = why;
            health.action = action;
        }
        health
    }

    /// The answer for a list of files: always the file's own state. While the account serves
    /// nothing, a check has to wait for it.
    pub(super) fn row(file: &TorrentFile, context: Context<'_>) -> Self {
        let access = &file.access;
        let state = file.state();
        let (summary, action) = explain(file, state, context);
        let action = if action == HostedAction::CheckAccess && context.down().is_some() {
            HostedAction::Wait
        } else {
            action
        };
        Self {
            account: file.account,
            account_name: context.account.and_then(|a| a.name.clone()),
            service: context.account.map(|a| a.service),
            state: state.into(),
            summary,
            action,
            listed_at: access.listed_at,
            proved_at: access.presence_at,
            checked_at: access.checked_at,
            next_check_at: access.next_check_at,
            missed_at: access.missed_at,
            unavailable_at: access.unavailable_at,
            read_ok_at: access.read_ok_at,
            fault: file.fault.as_ref().map(Into::into),
        }
    }
}

/// The sentence and the next action for a file whose account serves.
fn explain(file: &TorrentFile, state: HostedState, context: Context<'_>) -> (String, HostedAction) {
    let service = context.service();
    let access = &file.access;
    let reason = access
        .check_reason
        .as_deref()
        .unwrap_or("no reason is known");
    let reason = reason.trim_end_matches('.');
    // Without routine checks nobody looks again unless a person does.
    let again = if context.routine {
        HostedAction::Wait
    } else {
        HostedAction::CheckAccess
    };
    let review = if file.handoff == HandoffState::Imported {
        HostedAction::ReviewInArr
    } else {
        HostedAction::Review
    };
    match state {
        HostedState::Available => {
            let asked = access.listed_at.max(access.checked_at);
            let text = if access
                .read_ok_at
                .is_some_and(|read| asked.is_none_or(|at| read >= at))
            {
                "Last read succeeded.".to_owned()
            } else {
                format!("{service} says that it has this file.")
            };
            (text, HostedAction::None)
        }
        HostedState::Unchecked => (
            "Nobody has checked this file yet.".to_owned(),
            HostedAction::CheckAccess,
        ),
        HostedState::Unknown => (format!("The last check proved nothing: {reason}."), again),
        HostedState::Unavailable => (
            format!("{service} says it cannot serve this file right now. This may be temporary."),
            again,
        ),
        HostedState::Returned => (
            format!("{service} has this file again. Check access to prove that it can be read."),
            HostedAction::CheckAccess,
        ),
        HostedState::ReadFailed => {
            let why = file.fault.as_ref().map_or("", |f| f.reason.as_str());
            (
                format!("Reading this file failed: {}.", why.trim_end_matches('.')),
                HostedAction::CheckAccess,
            )
        }
        HostedState::Suspected => (
            format!(
                "{service} said that it does not have this file. A second check at least {} \
                 minutes later decides.",
                HOSTED_MISS_GAP_MS / 60_000
            ),
            again,
        ),
        // Real-Debrid says of an aged link that it cannot serve it, never that it is gone.
        HostedState::Missing if access.unavailable_at.is_some() => (
            format!("{service} could not serve this file for a day. It counts as lost."),
            review,
        ),
        HostedState::Missing => (format!("{service} no longer has this file."), review),
    }
}

/// How many files of an account are in each state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, ToSchema)]
pub struct HostedFileCounts {
    pub(super) total: u64,
    pub(super) available: u64,
    pub(super) unchecked: u64,
    pub(super) unknown: u64,
    pub(super) unavailable: u64,
    pub(super) returned: u64,
    pub(super) read_failed: u64,
    pub(super) suspected: u64,
    pub(super) missing: u64,
}

impl HostedFileCounts {
    pub(super) const fn add(&mut self, state: HostedState, files: u64) {
        let slot = match state {
            HostedState::Available => &mut self.available,
            HostedState::Unchecked => &mut self.unchecked,
            HostedState::Unknown => &mut self.unknown,
            HostedState::Unavailable => &mut self.unavailable,
            HostedState::Returned => &mut self.returned,
            HostedState::ReadFailed => &mut self.read_failed,
            HostedState::Suspected => &mut self.suspected,
            HostedState::Missing => &mut self.missing,
        };
        *slot += files;
        self.total += files;
    }
}

/// What the routine checks of an account last did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Looks {
    /// Why the last one failed, until one succeeds, and when the next one is.
    pub(super) failed: Option<(String, i64)>,
    pub(super) overdue: u64,
}

/// How the files of one account are doing. All times are Unix milliseconds.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, ToSchema)]
pub struct HostedAccountHealth {
    account: Uuid,
    /// Its name in the settings; absent once it left them.
    name: Option<String>,
    service: DebridService,
    /// Whether the account serves its files now. While it does not, none of them can be read
    /// and `files` says what was known before.
    serves: bool,
    /// The state of its files in a sentence.
    pub(super) summary: String,
    pub(super) action: HostedAction,
    pub(super) files: HostedFileCounts,
    /// Files nobody has looked at for longer than the routine checks plan.
    pub(super) overdue: u64,
    /// When the account's whole list was last read, and when the reading under way began.
    listed_at: Option<i64>,
    listing_since: Option<i64>,
    /// Why the last routine check failed, until one works again.
    pub(super) failed: Option<String>,
    /// When it is tried again.
    pub(super) retry_at: Option<i64>,
}

impl HostedAccountHealth {
    pub(super) fn of(
        account: &DebridAccountView,
        files: HostedFileCounts,
        looks: Looks,
        routine: bool,
    ) -> Self {
        let context = Context {
            account: Some(account),
            routine,
        };
        let down = context.down();
        let serves = down.is_none();
        let (summary, action) = match down {
            Some((why, action)) if files.total == 0 => (why, action),
            Some((why, action)) => (
                format!("{why} {} cannot be played.", count(files.total)),
                action,
            ),
            None => overall(context.service(), &files, &looks, routine, account),
        };
        let (failed, retry_at) = looks.failed.unzip();
        Self {
            account: account.id,
            name: account.name.clone(),
            service: account.service,
            serves,
            summary,
            action,
            files,
            overdue: looks.overdue,
            listed_at: account.listed_at,
            listing_since: account.listing_since,
            failed,
            retry_at,
        }
    }
}

fn count(files: u64) -> String {
    if files == 1 {
        "1 file".to_owned()
    } else {
        format!("{files} files")
    }
}

/// The sentence about an account that serves: the worst first.
fn overall(
    service: &str,
    files: &HostedFileCounts,
    looks: &Looks,
    routine: bool,
    account: &DebridAccountView,
) -> (String, HostedAction) {
    if files.total == 0 {
        return (
            "No file of this account is published yet.".to_owned(),
            HostedAction::None,
        );
    }
    if files.missing > 0 {
        // Some may be lost after a day of refusals, which is no word that they are gone.
        let text = format!("{service} no longer serves {}.", count(files.missing));
        return (text, HostedAction::Review);
    }
    if files.read_failed > 0 {
        let text = format!("Reading {} failed.", count(files.read_failed));
        return (text, HostedAction::CheckAccess);
    }
    if files.returned > 0 {
        let they = if files.returned == 1 { "it" } else { "they" };
        let text = format!(
            "{service} has {} again. Check access to prove that {they} can be read.",
            count(files.returned)
        );
        return (text, HostedAction::CheckAccess);
    }
    if !routine {
        return (
            "Routine checks are off. Lost files show only when somebody plays or checks them."
                .to_owned(),
            HostedAction::None,
        );
    }
    if let Some((why, _)) = &looks.failed {
        let why = sentence(why.trim_end_matches('.'));
        return (
            format!("The last check of this account failed: {why}. infinidysk tries again."),
            HostedAction::Wait,
        );
    }
    let open = files.suspected + files.unavailable + files.unknown;
    if open > 0 {
        let text = format!(
            "{} could not be confirmed yet. infinidysk will check again.",
            count(open)
        );
        return (text, HostedAction::Wait);
    }
    if account.listed_at.is_none() {
        return (
            "The first check of this account has not ended yet.".to_owned(),
            HostedAction::Wait,
        );
    }
    (
        format!("No problem is known with {}.", count(files.total)),
        HostedAction::None,
    )
}
