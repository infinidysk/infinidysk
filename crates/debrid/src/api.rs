//! Requests to a service's API: one origin, a bounded answer, and no error that repeats
//! what was sent.

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use reqwest::header::{HeaderMap, HeaderValue};
use reqwest::{Client, Method, RequestBuilder, StatusCode, Url};
use serde::de::DeserializeOwned;
use serde_json::Number;
use tokio::time::timeout;

use crate::error::Error;
use crate::gate::{Gate, Urgency};
use crate::net::failure;

/// One API call: connect, send and read the whole answer.
const CALL: Duration = Duration::from_secs(30);
/// Largest answer read. A list of 1000 torrents without their files is far below this.
const MAX_ANSWER: usize = 64_000_000;
/// Longest a rate limit keeps every call of the account back. Both services count per
/// minute, so more would only delay a player.
const MAX_PAUSE: Duration = Duration::from_mins(1);

/// The API of one account.
pub(crate) struct Api {
    http: Client,
    base: Url,
    token: String,
    gate: Arc<Gate>,
    requests: AtomicU64,
}

/// Never shows the token.
impl fmt::Debug for Api {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Api").finish_non_exhaustive()
    }
}

pub(crate) struct Answer {
    pub(crate) status: StatusCode,
    pub(crate) headers: HeaderMap,
    body: Vec<u8>,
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

impl Api {
    pub(crate) fn new(http: Client, base: Url, token: String, gate: Arc<Gate>) -> Self {
        Self {
            http,
            base,
            token,
            gate,
            requests: AtomicU64::new(0),
        }
    }

    pub(crate) fn token(&self) -> &str {
        &self.token
    }

    pub(crate) fn requests(&self) -> u64 {
        self.requests.load(Ordering::Relaxed)
    }

    /// A request to `path` below the service's base address, without the token.
    pub(crate) fn plain(&self, method: Method, path: &str) -> RequestBuilder {
        let mut url = self.base.clone();
        url.set_path(&format!("{}{path}", self.base.path()));
        self.http.request(method, url)
    }

    /// The same with the token in its header.
    pub(crate) fn request(&self, method: Method, path: &str) -> Result<RequestBuilder, Error> {
        // A token that no header can hold is none the service ever issued.
        let mut value = HeaderValue::from_str(&format!("Bearer {}", self.token))
            .map_err(|_| Error::Unauthorized)?;
        value.set_sensitive(true);
        Ok(self
            .plain(method, path)
            .header(reqwest::header::AUTHORIZATION, value))
    }

    /// Waits for a turn, then sends `request` once and reads its answer.
    pub(crate) async fn send(
        &self,
        urgency: &Urgency,
        request: RequestBuilder,
    ) -> Result<Answer, Error> {
        let _turn = self
            .gate
            .enter(urgency)
            .await
            .map_err(|after| Error::Throttled { after })?;
        self.requests.fetch_add(1, Ordering::Relaxed);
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
            })
        };
        timeout(CALL, exchange).await.map_err(|_| Error::Timeout)?
    }

    /// Holds every call of the account back after the service said it gets too many.
    pub(crate) fn pause(&self, after: Duration) {
        self.gate.pause(after.min(MAX_PAUSE));
    }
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
mod tests {
    use super::*;

    #[test]
    fn numbers_and_dates_are_read_leniently() {
        let n = |s: &str| count(Some(&serde_json::from_str(s).unwrap()));
        assert_eq!((n("7"), n("7.9"), n("-1"), count(None)), (7, 7, 0, 0));
        assert_eq!(unix(Some("2026-01-01T00:00:00Z")), Some(1_767_225_600));
        assert_eq!(unix(Some("2026-01-01T00:00:00.000Z")), Some(1_767_225_600));
        assert_eq!(unix(Some("soon")), None);
    }
}
