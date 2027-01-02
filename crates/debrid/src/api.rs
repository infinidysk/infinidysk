//! Requests to a service's API: one origin, a bounded answer, limits for the account and
//! for each path, and no error that repeats what was sent.

use std::collections::HashMap;
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use reqwest::header::{HeaderMap, HeaderValue};
use reqwest::{Client, Method, RequestBuilder, StatusCode, Url};
use serde::de::DeserializeOwned;
use serde_json::{Map, Number, Value};
use tokio::time::{Instant, timeout};

use crate::account::Standing;
use crate::error::Error;
use crate::gate::{Gate, Limits, Urgency};
use crate::net::{failure, retry_after};
use crate::remote::{Lookup, RemoteId};
use crate::sign_in::Session;

/// One API call: connect, send and read the whole answer.
const CALL: Duration = Duration::from_secs(30);
/// Largest answer read. A list of 1000 torrents without their files is far below this.
const MAX_ANSWER: usize = 64_000_000;
/// Pause after a "too many requests" that does not say how long.
const PAUSE: Duration = Duration::from_mins(1);
/// How long a new item can be unknown to the service that just made it.
const NEW_ITEM: Duration = Duration::from_secs(30);
/// Real-Debrid refuses every add for minutes when they come faster than this.
const BETWEEN_ADDS: Duration = Duration::from_secs(20);
/// How long a service may fail to verify the token before the token counts as wrong.
const DOUBT: Duration = Duration::from_mins(10);

/// The longest pause a service gets. `TorBox` counts some adds by the hour.
const LONGEST: Duration = Duration::from_hours(1);

/// A limit that counts by the minute starts over within this, with a second for the clocks.
pub(crate) const MINUTE: Duration = Duration::from_secs(61);

/// What a service allows one account.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Rates {
    pub(crate) total: Limits,
    /// Calls to any one path.
    pub(crate) path: Limits,
    /// The path that makes delivery links, and its own limits.
    pub(crate) links: (&'static str, Limits),
    /// What new links get after they were shut out for longer than a minute.
    pub(crate) careful: Limits,
}

/// The API of one account.
pub(crate) struct Line {
    http: Client,
    base: Url,
    token: String,
    /// What stands behind a saved sign-in. Without it the token itself is sent.
    session: Option<Arc<Session>>,
    rates: Rates,
    total: Arc<Gate>,
    paths: Mutex<HashMap<&'static str, Arc<Gate>>>,
    standing: Arc<Standing>,
    requests: AtomicU64,
    notes: Mutex<Notes>,
}

/// What the account remembers between calls.
#[derive(Default)]
struct Notes {
    /// Since when the service cannot verify the token, with no good answer in between.
    doubt: Option<Instant>,
    /// Items we added a moment ago.
    new: Vec<(RemoteId, Instant)>,
    /// An add runs, or the next one has to wait until then.
    adding: bool,
    next_add: Option<Instant>,
}

/// Never shows the token.
impl fmt::Debug for Line {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Line").finish_non_exhaustive()
    }
}

/// The line as one caller uses it.
#[derive(Clone, Copy)]
pub(crate) struct Api<'a> {
    pub(crate) line: &'a Line,
    pub(crate) urgency: &'a Urgency,
    /// Works on a suspended account too.
    pub(crate) always: bool,
}

pub(crate) struct Answer {
    pub(crate) status: StatusCode,
    pub(crate) headers: HeaderMap,
    body: Vec<u8>,
    pub(crate) path: &'static str,
}

impl Answer {
    pub(crate) fn json<T: DeserializeOwned>(&self) -> Option<T> {
        serde_json::from_slice(&self.body).ok()
    }

    /// The error for an answer without a readable explanation. Only the service's own
    /// words may blame the account or the item, so nothing here does.
    pub(crate) fn unexplained(&self) -> Error {
        if self.status.is_server_error() {
            Error::unavailable(format!("the debrid service is failing ({})", self.status))
        } else {
            Error::Malformed("an answer that does not match its documentation")
        }
    }
}

impl Line {
    pub(crate) fn new(
        http: Client,
        base: Url,
        token: String,
        session: Option<Arc<Session>>,
        rates: Rates,
        standing: Arc<Standing>,
    ) -> Self {
        Self {
            http,
            base,
            token,
            session,
            rates,
            total: Gate::new(rates.total),
            paths: Mutex::default(),
            standing,
            requests: AtomicU64::new(0),
            notes: Mutex::default(),
        }
    }

    pub(crate) fn token(&self) -> &str {
        &self.token
    }

    pub(crate) fn requests(&self) -> u64 {
        self.requests.load(Ordering::Relaxed)
    }

    pub(crate) fn gate(&self, path: &'static str) -> Arc<Gate> {
        let (links, limits) = self.rates.links;
        let limits = if path == links {
            limits
        } else {
            self.rates.path
        };
        let mut paths = self.paths.lock().unwrap_or_else(PoisonError::into_inner);
        Arc::clone(paths.entry(path).or_insert_with(|| Gate::new(limits)))
    }

    /// Whoever waits at the gate before goes on there.
    fn limit_links(&self, limits: Limits) {
        let gate = self.gate(self.rates.links.0);
        if gate.limits.every != limits.every {
            let mut paths = self.paths.lock().unwrap_or_else(PoisonError::into_inner);
            paths.insert(self.rates.links.0, gate.relimited(limits));
        }
    }

    fn notes(&self) -> MutexGuard<'_, Notes> {
        self.notes.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Remembers an item that this account just got.
    pub(crate) fn added(&self, id: &RemoteId) {
        let now = Instant::now();
        let mut notes = self.notes();
        notes
            .new
            .retain(|(_, at)| now.duration_since(*at) < NEW_ITEM);
        notes.new.push((id.clone(), now));
    }

    /// The service does not know the item. For one that was just added that says nothing.
    pub(crate) fn unknown(&self, id: &RemoteId) -> Result<Lookup, Error> {
        let new = |(known, at): &(RemoteId, Instant)| known == id && at.elapsed() < NEW_ITEM;
        if self.notes().new.iter().any(new) {
            return Err(Error::unavailable(
                "the debrid service does not show the new torrent yet",
            ));
        }
        Ok(Lookup::Gone)
    }

    /// The right to add one torrent to Real-Debrid now.
    pub(crate) fn add_turn(&self) -> Result<AddTurn<'_>, Error> {
        let now = Instant::now();
        let mut notes = self.notes();
        let left = notes.next_add.map(|at| at.saturating_duration_since(now));
        let left = left.filter(|left| !left.is_zero());
        if let Some(after) = left.or_else(|| notes.adding.then_some(BETWEEN_ADDS)) {
            return Err(Error::Throttled { after });
        }
        notes.adding = true;
        drop(notes);
        Ok(AddTurn(self))
    }

    /// The meaning of an answer that the token could not be verified: try again, unless
    /// nothing else has come for a while.
    pub(crate) fn unverified(&self) -> Error {
        let since = *self.notes().doubt.get_or_insert_with(Instant::now);
        if since.elapsed() < DOUBT {
            Error::unavailable("the debrid service could not verify the account's token")
        } else {
            Error::Unauthorized
        }
    }

    /// The account got a good answer.
    pub(crate) fn verified(&self) {
        self.notes().doubt = None;
    }
}

/// A running Real-Debrid add. The distance to the next one counts from its end.
pub(crate) struct AddTurn<'a>(&'a Line);

impl Drop for AddTurn<'_> {
    fn drop(&mut self) {
        let mut notes = self.0.notes();
        notes.adding = false;
        notes.next_add = Some(Instant::now() + BETWEEN_ADDS);
    }
}

impl Api<'_> {
    /// A request to `path` below the service's base address, without the token.
    pub(crate) fn plain(&self, method: Method, path: &str) -> RequestBuilder {
        let mut url = self.line.base.clone();
        url.set_path(&format!("{}{path}", self.line.base.path()));
        self.line.http.request(method, url)
    }

    /// The same with the token in its header. That of a sign-in changes, so [`Self::send`]
    /// adds it.
    pub(crate) fn request(&self, method: Method, path: &str) -> Result<RequestBuilder, Error> {
        if self.line.session.is_some() {
            return Ok(self.plain(method, path));
        }
        // A token that no header can hold is none the service ever issued.
        let mut value = HeaderValue::from_str(&format!("Bearer {}", self.line.token))
            .map_err(|_| Error::Unauthorized)?;
        value.set_sensitive(true);
        Ok(self
            .plain(method, path)
            .header(reqwest::header::AUTHORIZATION, value))
    }

    /// Waits for a turn, then sends `request` once and reads its answer. `path` names what
    /// it counts for, without ids.
    pub(crate) async fn send(
        &self,
        path: &'static str,
        request: RequestBuilder,
    ) -> Result<Answer, Error> {
        let late = |after| Error::Throttled { after };
        let _turn = loop {
            let gate = self.line.gate(path);
            drop(gate.enter(self.urgency).await.map_err(late)?);
            let turn = self.line.total.enter(self.urgency).await.map_err(late)?;
            // The path may have closed while this waited for its place among all calls.
            if !self.line.gate(path).is_paused() {
                break turn;
            }
        };
        // The account may have been suspended while this waited.
        if !self.always {
            self.line.standing.check()?;
        }
        if let Some(session) = &self.line.session {
            return Box::pin(self.send_signed_in(session, path, request)).await;
        }
        self.count();
        exchange(path, request).await
    }

    /// Sends `request` with the access token of the moment.
    async fn send_signed_in(
        &self,
        session: &Arc<Session>,
        path: &'static str,
        request: RequestBuilder,
    ) -> Result<Answer, Error> {
        // The service says so in JSON. A page of something in between proves nothing.
        let rejected = |answer: &Answer| {
            answer.status == StatusCode::UNAUTHORIZED
                && answer.json::<Map<String, Value>>().is_some()
        };
        let again = request.try_clone();
        let (key, answer) = self.send_with_key(session, path, request).await?;
        let Some(again) = again.filter(|_| rejected(&answer)) else {
            return Ok(answer);
        };
        // The token ended before its time. With a new one the same request can still work.
        session.rejected(&key);
        let (key, answer) = self.send_with_key(session, path, again).await?;
        if rejected(&answer) && !session.rejected(&key) {
            // Another call has a newer one already, so this proves nothing.
            return Err(Error::unavailable("the access ended while it was used"));
        }
        Ok(answer)
    }

    async fn send_with_key(
        &self,
        session: &Arc<Session>,
        path: &'static str,
        request: RequestBuilder,
    ) -> Result<(String, Answer), Error> {
        let key = session.key().await?;
        // That can take a while, and the account may have been suspended meanwhile.
        if !self.always {
            self.line.standing.check()?;
        }
        self.count();
        let answer = exchange(path, request.bearer_auth(&key)).await?;
        Ok((key, answer))
    }

    fn count(&self) {
        self.line.requests.fetch_add(1, Ordering::Relaxed);
    }

    /// Holds the path of `answer` back for every caller, because it gets too many calls.
    pub(crate) fn throttled(&self, answer: &Answer) -> Error {
        let after = retry_after(&answer.headers, LONGEST).unwrap_or(PAUSE);
        if answer.path == self.line.rates.links.0 && after > MINUTE {
            self.line.limit_links(self.line.rates.careful);
        }
        self.line.gate(answer.path).pause(after);
        Error::Throttled { after }
    }
}

/// Sends `request` once and reads its whole answer.
pub(crate) async fn exchange(path: &'static str, request: RequestBuilder) -> Result<Answer, Error> {
    let exchange = async {
        let broke = |e| failure(&e, "the debrid service");
        let mut response = request.send().await.map_err(broke)?;
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(broke)? {
            if body.len() + chunk.len() > MAX_ANSWER {
                return Err(Error::Malformed("an answer larger than 64 MB"));
            }
            body.extend_from_slice(&chunk);
        }
        Ok(Answer {
            status: response.status(),
            headers: std::mem::take(response.headers_mut()),
            body,
            path,
        })
    };
    // Large, and part of every future that asks a service for something.
    let exchange = Box::pin(exchange);
    timeout(CALL, exchange).await.map_err(|_| Error::Timeout)?
}

/// A number a service sends as an integer or a float, as a count. Negative and absent ones
/// are 0.
pub(crate) fn count(number: Option<&Number>) -> u64 {
    number.map_or(0, |n| {
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "float casts saturate, and these are display values"
        )]
        n.as_u64()
            .unwrap_or_else(|| n.as_f64().unwrap_or(0.0) as u64)
    })
}

/// Unix seconds of a date as both services write it.
pub(crate) fn unix(date: Option<&str>) -> Option<i64> {
    let at: jiff::Timestamp = date?.parse().ok()?;
    Some(at.as_second())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    impl Answer {
        pub(crate) fn recorded(status: u16, path: &'static str, body: &str) -> Self {
            Self {
                status: StatusCode::from_u16(status).unwrap(),
                headers: HeaderMap::new(),
                body: body.into(),
                path,
            }
        }
    }

    pub(crate) fn line() -> Line {
        let base = "http://127.0.0.1:1/".parse().unwrap();
        let http = crate::net::api_client().unwrap();
        Line::new(
            http,
            base,
            "placeholder-token".into(),
            None,
            crate::torbox::RATES,
            Arc::default(),
        )
    }

    #[test]
    fn numbers_and_dates_are_read_leniently() {
        let n = |s: &str| count(Some(&serde_json::from_str(s).unwrap()));
        assert_eq!((n("7"), n("7.9"), n("-1"), count(None)), (7, 7, 0, 0));
        assert_eq!(unix(Some("2026-01-01T00:00:00Z")), Some(1_767_225_600));
        assert_eq!(unix(Some("2026-01-01T00:00:00.000Z")), Some(1_767_225_600));
        assert_eq!(unix(Some("soon")), None);
    }

    #[tokio::test(start_paused = true)]
    async fn a_token_in_doubt_is_wrong_only_after_ten_minutes_without_a_good_answer() {
        let line = line();
        let doubtful = |line: &Line| matches!(line.unverified(), Error::Unavailable(_));
        assert!(doubtful(&line));
        tokio::time::advance(Duration::from_mins(9)).await;
        line.verified();
        assert!(doubtful(&line));
        tokio::time::advance(Duration::from_mins(9)).await;
        assert!(doubtful(&line));
        tokio::time::advance(Duration::from_mins(1)).await;
        assert_eq!(line.unverified(), Error::Unauthorized);
    }

    #[tokio::test(start_paused = true)]
    async fn a_new_item_is_not_gone_before_it_shows() {
        let line = line();
        let id: RemoteId = "1".to_owned().into();
        assert_eq!(line.unknown(&id), Ok(Lookup::Gone));
        line.added(&id);
        assert!(matches!(line.unknown(&id), Err(Error::Unavailable(_))));
        tokio::time::advance(NEW_ITEM).await;
        assert_eq!(line.unknown(&id), Ok(Lookup::Gone));
    }

    #[tokio::test(start_paused = true)]
    async fn adds_go_one_at_a_time_and_20_seconds_apart() {
        let line = line();
        let turn = line.add_turn().unwrap();
        tokio::time::advance(Duration::from_secs(30)).await;
        assert!(line.add_turn().is_err(), "one still runs");
        // The distance counts from the end of the last one.
        drop(turn);
        tokio::time::advance(Duration::from_secs(5)).await;
        let after = Duration::from_secs(15);
        assert_eq!(line.add_turn().err(), Some(Error::Throttled { after }));
        tokio::time::advance(after).await;
        assert!(line.add_turn().is_ok());
    }
}
