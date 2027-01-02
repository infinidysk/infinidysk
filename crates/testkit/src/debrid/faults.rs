//! What a test can break, and for how long.

use std::ops::Range;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::content::Pack;

/// An API call by what it does, so one test can run against both services.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Call {
    /// `TorBox` `user/me`, Real-Debrid `/user`.
    User,
    /// `TorBox` `checkcached`, Real-Debrid `instantAvailability`.
    Cached,
    /// `TorBox` `createtorrent`, Real-Debrid `addMagnet` and `addTorrent`.
    Add,
    /// `TorBox` `mylist`, Real-Debrid `/torrents`.
    List,
    /// `TorBox` `myitem`, Real-Debrid `/torrents/info/{id}`.
    Item,
    /// Real-Debrid `selectFiles`.
    Select,
    /// `TorBox` `requestdl`, Real-Debrid `unrestrict/link`.
    Link,
    /// Real-Debrid `unrestrict/check`.
    Check,
    /// `TorBox` `controltorrent`, Real-Debrid `/torrents/delete/{id}`.
    Control,
    /// `TorBox` `getqueued`.
    Queued,
    /// Real-Debrid `activeCount` and `availableHosts`.
    Limits,
    /// Signing in with a code, and Real-Debrid's tokens for that.
    SignIn,
    /// Anything else a client asked for.
    Other,
}

/// How long a fault stays.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum When {
    /// The next matching request only.
    Once,
    /// This many matching requests.
    Times(u32),
    /// This many milliseconds on the service's clock, from now.
    Millis(u64),
    /// Until the faults are cleared.
    Always,
}

/// What an API call does instead of its work, or on top of it.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApiFault {
    /// A documented error, without doing the work: a `TorBox` error name, or a Real-Debrid
    /// error number as text. See [`ApiFault::error`].
    Error(String),
    /// An HTML page with this status, as a proxy in front of the service sends it.
    Status(u16),
    /// The service's own 429, with a `Retry-After` in seconds if given.
    Throttled { retry_after: Option<u64> },
    /// Does the work, then closes the connection without a reply.
    LostReply,
    /// Closes the connection without doing the work.
    NoWork,
    /// Never answers and does no work. Ends when the client gives up.
    Hang,
    /// Answers after this many milliseconds. The work happens first.
    Slow(u64),
    /// Does the work and answers with JSON that stops in the middle.
    Malformed,
    /// Does the work and answers with an object that has none of the documented fields.
    Empty,
}

impl ApiFault {
    /// A documented error by its `TorBox` name or its Real-Debrid number:
    /// `ApiFault::error("ACTIVE_LIMIT")`, `ApiFault::error("35")`. One the documents do not
    /// have answers 501.
    #[must_use]
    pub fn error(which: &str) -> Self {
        Self::Error(which.to_owned())
    }
}

/// What the file host does wrong. Positions count from the first byte of the response
/// body, not of the file. A fault waits for a response in which it can happen: one of the
/// body is not used up by a redirect, an error, a HEAD or a body that ends before it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostFault {
    /// This status and no file.
    Status { code: u16, retry_after: Option<u64> },
    /// The link has expired, from this request on.
    Expired,
    /// The link expires after this many bytes, and the connection closes. If the response
    /// ends before that, the link expires with it.
    ExpireAfter(u64),
    /// 200 with the whole file, whatever range was asked for.
    IgnoreRange,
    /// Another range than the one asked for, honestly labelled.
    ShiftedRange(u64),
    /// Bytes from this much further on, labelled as the range asked for.
    WrongBytes(u64),
    /// This file size in `Content-Range`.
    WrongTotal(u64),
    /// A `Content-Length` this much too small, with a body to match.
    ShortBody(u64),
    /// Closes the connection after this many bytes.
    Truncate(u64),
    /// Stops sending after this many bytes, for so many milliseconds or for good.
    Stall { after: u64, millis: Option<u64> },
    /// Marks the body as compressed, which it is not.
    Encoded,
    /// 200 with an HTML page, as a login wall or an error page behind a CDN does.
    Page,
    /// A redirect to this address.
    Redirect(String),
    /// Accepts the request and never answers.
    Hang,
    /// Closes the connection without an answer.
    Drop,
}

impl HostFault {
    /// Where in the body it happens, for a fault that waits for a position.
    pub(super) const fn position(&self) -> Option<u64> {
        match self {
            Self::Truncate(after) | Self::ExpireAfter(after) | Self::Stall { after, .. } => {
                Some(*after)
            }
            _ => None,
        }
    }
}

/// Which file host requests a fault applies to. The default is all of them.
#[derive(Clone, Debug, Default)]
pub struct Target {
    file: Option<(String, u32)>,
    starts: Option<Range<u64>>,
    host: Option<String>,
}

impl Target {
    /// Requests for one file of a pack.
    #[must_use]
    pub fn file(pack: &Pack, index: u32) -> Self {
        Self {
            file: Some((pack.hash().to_owned(), index)),
            ..Self::default()
        }
    }

    /// Requests to one host name, whatever the file.
    #[must_use]
    pub fn host(name: &str) -> Self {
        Self {
            host: Some(name.to_owned()),
            ..Self::default()
        }
    }

    /// Only requests whose range starts within `range` of the file.
    #[must_use]
    pub fn starting(mut self, range: Range<u64>) -> Self {
        self.starts = Some(range);
        self
    }

    /// Whether this covers a request to `host` for `file` that starts at `start`,
    /// which is `None` when the file has no such byte.
    pub(super) fn covers(
        &self,
        host: &str,
        file: Option<&(String, u32)>,
        start: Option<u64>,
    ) -> bool {
        let name = host.rsplit_once(':').map_or(host, |(name, _)| name);
        self.host.as_ref().is_none_or(|wanted| name == wanted)
            && self.file.as_ref().is_none_or(|wanted| file == Some(wanted))
            && self
                .starts
                .as_ref()
                .is_none_or(|s| start.is_some_and(|start| s.contains(&start)))
    }
}

/// The faults waiting for a request. The oldest one that matches applies.
#[derive(Debug)]
pub(super) struct Script<K, F>(Mutex<Vec<Rule<K, F>>>);

#[derive(Debug)]
struct Rule<K, F> {
    key: K,
    fault: F,
    left: Option<u32>,
    until: Option<Duration>,
}

impl<K, F> Default for Script<K, F> {
    fn default() -> Self {
        Self(Mutex::default())
    }
}

impl<K, F: Clone> Script<K, F> {
    pub(super) fn add(&self, key: K, when: When, fault: F, now: Duration) {
        let (left, until) = match when {
            When::Once => (Some(1), None),
            When::Times(times) => (Some(times), None),
            When::Millis(millis) => (None, Some(now + Duration::from_millis(millis))),
            When::Always => (None, None),
        };
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(Rule {
                key,
                fault,
                left,
                until,
            });
    }

    pub(super) fn clear(&self) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }

    /// The fault for a request that `matches` accepts, if one is due.
    pub(super) fn take(&self, now: Duration, matches: impl Fn(&K, &F) -> bool) -> Option<F> {
        let mut rules = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        rules.retain(|rule| rule.left != Some(0) && rule.until.is_none_or(|until| now < until));
        let rule = rules
            .iter_mut()
            .find(|rule| matches(&rule.key, &rule.fault))?;
        if let Some(left) = &mut rule.left {
            *left -= 1;
        }
        let fault = rule.fault.clone();
        drop(rules);
        Some(fault)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn faults_end_by_count_and_by_time() {
        let script = Script::default();
        let at = Duration::from_millis;
        script.add(Call::Add, When::Times(2), "count", at(0));
        script.add(Call::Add, When::Millis(100), "time", at(0));
        let take = |now| script.take(at(now), |call, _| *call == Call::Add);
        assert_eq!(script.take(at(0), |call, _| *call == Call::List), None);
        assert_eq!(take(0), Some("count"));
        assert_eq!(take(1), Some("count"));
        assert_eq!(take(2), Some("time"));
        assert_eq!(take(99), Some("time"));
        assert_eq!(take(100), None);
    }
}
