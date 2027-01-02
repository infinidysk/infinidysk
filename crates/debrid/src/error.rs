//! What can go wrong, in terms a person or a caller can act on.

use std::fmt;
use std::io;
use std::time::Duration;

/// Why an account call or a hosted read failed. No text in here carries a token, a link,
/// a magnet or a file name.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    /// The service does not hold this torrent ready, and nothing was started.
    #[error("the debrid service does not have this torrent ready")]
    NotCached,
    /// The token is wrong, expired or revoked. The account is suspended.
    #[error("the debrid service rejected the account's token")]
    Unauthorized,
    /// The account as a whole may not do this: its plan, a lock or where it connects from.
    /// The account is suspended.
    #[error("{0}")]
    Plan(String),
    /// The account used up an allowance. `until` is Unix seconds when the service says so.
    #[error("the debrid account has used up its allowance")]
    Quota { until: Option<i64> },
    /// Too many requests. Wait `after` before the next one.
    #[error("the debrid service asked for a pause of {} seconds", after.as_secs())]
    Throttled { after: Duration },
    /// Every download slot of the account is taken.
    #[error("the debrid account has no free download slot")]
    Busy,
    /// The service or this client will not handle this torrent or file.
    #[error("{0}")]
    Refused(String),
    /// The service itself said that this exact item is not in the account.
    #[error("the torrent is no longer in the debrid account")]
    Gone,
    /// The item or the bytes are not the ones this file was bound to, or nothing proves
    /// that they are.
    #[error("the debrid service does not prove that this is still the same file")]
    Changed,
    /// The service, a file host or a limit of this client is in the way for now. After an add
    /// this says nothing about whether the torrent was added.
    #[error("{0}")]
    Unavailable(String),
    /// No answer in time. After an add this says nothing about whether the torrent was added.
    #[error("the debrid service did not answer in time")]
    Timeout,
    /// An answer that does not follow the service's documentation. Proves nothing.
    #[error("the debrid service sent an unexpected answer: {0}")]
    Malformed(&'static str),
    /// The same while a reader asked for a link. It says nothing about the file, whoever else
    /// is served.
    #[error("the debrid service sent an unexpected answer")]
    NoLink,
    /// The account is suspended, so nothing is requested or served.
    #[error("{0}")]
    Suspended(Suspension),
}

impl Error {
    pub(crate) fn unavailable(reason: impl Into<String>) -> Self {
        Self::Unavailable(reason.into())
    }

    /// The hosted failure behind the error of a [`RangeReader`](crate::RangeReader).
    #[must_use]
    pub fn of(error: &io::Error) -> Option<&Self> {
        error.get_ref()?.downcast_ref()
    }

    /// The kind of failure in a word, for a trace. The texts can repeat a service's own.
    pub(crate) const fn word(&self) -> &'static str {
        match self {
            Self::NotCached => "not_cached",
            Self::Unauthorized => "unauthorized",
            Self::Plan(_) => "plan",
            Self::Quota { .. } => "quota",
            Self::Throttled { .. } => "throttled",
            Self::Busy => "busy",
            Self::Refused(_) => "refused",
            Self::Gone => "gone",
            Self::Changed => "changed",
            Self::Unavailable(_) => "unavailable",
            Self::Timeout => "timeout",
            Self::Malformed(_) | Self::NoLink => "malformed",
            Self::Suspended(_) => "suspended",
        }
    }

    /// The same request may succeed soon.
    #[must_use]
    pub const fn is_transient(&self) -> bool {
        matches!(
            self,
            Self::Throttled { .. }
                | Self::Busy
                | Self::Unavailable(_)
                | Self::Timeout
                | Self::NoLink
        )
    }
}

/// Why an account serves nothing for now. Nothing else ends open readers.
/// [`Account::resume`](crate::Account::resume) lifts `Unchecked`, `Unauthorized` and `Plan`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Suspension {
    /// Switched off in the settings.
    Disabled,
    /// In use again, but nobody has seen yet that it still belongs to the same user.
    Unchecked,
    /// Deleted from the settings.
    Removed,
    /// The settings now hold another token for this account.
    Replaced,
    /// The service rejected the token.
    Unauthorized,
    /// The plan or the account's state does not allow access.
    Plan,
}

impl fmt::Display for Suspension {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Disabled => "the debrid account is disabled",
            Self::Unchecked => "the debrid account has not been checked yet",
            Self::Removed => "the debrid account was removed",
            Self::Replaced => "the debrid account was reconnected",
            Self::Unauthorized => "the debrid service rejected the account's token",
            Self::Plan => "the debrid account's plan does not allow access",
        })
    }
}

impl From<Error> for io::Error {
    fn from(error: Error) -> Self {
        let kind = match error {
            Error::Timeout => io::ErrorKind::TimedOut,
            _ => io::ErrorKind::Other,
        };
        Self::new(kind, error)
    }
}

/// Longest text of a service passed on.
const MAX_TEXT: usize = 200;

/// A service's own explanation, made safe to show and store: one short line, dropped
/// altogether when it repeats something that may be secret.
pub(crate) fn explanation(text: &str, token: &str) -> Option<String> {
    let line: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(MAX_TEXT)
        .collect();
    let line = line.trim();
    let lower = line.to_ascii_lowercase();
    let secret = lower.contains("://") || lower.contains("magnet:") || lower.contains("btih");
    // The cut above may have split the token, so look for it in the whole text.
    let secret = secret || (!token.is_empty() && text.contains(token));
    (!line.is_empty() && !secret).then(|| line.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_explanation_never_repeats_a_secret() {
        let safe = |s: &str| explanation(s, "placeholder-token");
        assert_eq!(
            safe(" Too\nlarge. ").as_deref(),
            Some("Too large."),
            "one trimmed line"
        );
        assert_eq!(safe("bad token placeholder-token"), None);
        let split = format!("{}placeholder-token", "a".repeat(MAX_TEXT - 5));
        assert_eq!(safe(&split), None);
        assert_eq!(safe("see https://host/file?token=x"), None);
        assert_eq!(safe("magnet:?xt=urn:btih:00"), None);
        assert_eq!(safe("\n \t"), None);
        assert_eq!(safe(&"é".repeat(500)).map(|s| s.chars().count()), Some(200));
    }

    #[test]
    fn a_hosted_failure_survives_an_io_error() {
        let io: io::Error = Error::Changed.into();
        assert_eq!(Error::of(&io), Some(&Error::Changed));
        assert_eq!(Error::of(&io::Error::other("else")), None);
    }
}
