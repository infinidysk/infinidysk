//! The two HTTP clients, the limits of the file hosts, and the checks every file host
//! response passes before its bytes are used.

use std::collections::HashMap;
use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::ops::Range;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use bytes::Bytes;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::header::{
    ACCEPT_ENCODING, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_RANGE, ETAG, HeaderMap, HeaderName,
    LAST_MODIFIED, LOCATION, RANGE, RETRY_AFTER,
};
use reqwest::{Client, ClientBuilder, Response, StatusCode, Url, redirect, retry};
use tokio::time::error::Elapsed;
use tokio::time::{Instant, timeout};
use tracing::warn;

use crate::account::Standing;
use crate::error::Error;
use crate::gate::{Gate, Limits, Permit, Urgency};

/// DNS, TCP and TLS together.
const CONNECT: Duration = Duration::from_secs(10);
/// Longest silence of a file host: before its answer, and inside a body.
pub(crate) const STALL: Duration = Duration::from_secs(15);
const MAX_REDIRECTS: usize = 3;
/// How long a connection waits for the next request to its host. A slow player needs this
/// long between two.
const IDLE: Duration = Duration::from_secs(30);
/// Requests to one `TorBox` file host, counted by address and not by account. It refuses
/// connections for an hour after about 300 in a minute. This starts at most 240. Reports
/// about the connections it allows differ, from 16 up.
const TORBOX_HOST: Limits = Limits {
    concurrent: 12,
    every: Duration::from_millis(300),
    burst: 40,
};
/// Pause after "too many requests" without a time. A `TorBox` host says so when it has too
/// many connections, and takes new ones as soon as others end.
const TOO_MANY: Duration = Duration::from_secs(5);
/// A pause this long is worth a warning.
const LONG: Duration = Duration::from_secs(30);
const ANY_HOST: Limits = Limits::rate(Duration::ZERO, 0);
/// File requests of one account at the same time.
const PLACES: Limits = Limits {
    concurrent: 16,
    every: Duration::ZERO,
    burst: 0,
};
/// Longest pause a service can ask for.
pub(crate) const MAX_PAUSE: Duration = Duration::from_mins(10);
/// How long an unused host is remembered.
const KEEP_HOST: Duration = Duration::from_mins(10);
/// What a Real-Debrid file host says about itself.
const X_ERROR: HeaderName = HeaderName::from_static("x-error");
/// Instance metadata on Alibaba Cloud, the one such address outside the private ranges.
const METADATA_V4: Ipv4Addr = Ipv4Addr::new(100, 100, 100, 200);

/// Settings shared by both clients. Neither follows redirects by itself, repeats a
/// request, takes a proxy from the environment or tells a host where a link came from.
fn builder() -> ClientBuilder {
    Client::builder()
        // Another client turns on reqwest's HTTP/2. Here a dropped request must end its
        // connection, so every request has its own.
        .http1_only()
        .user_agent("infinidysk")
        .redirect(redirect::Policy::none())
        .retry(retry::never())
        .no_proxy()
        .referer(false)
        .connect_timeout(CONNECT)
}

pub(crate) fn api_client() -> Result<Client, Error> {
    builder().build().map_err(|error| no_client(&error))
}

/// Says the innermost cause, such as missing CA certificates.
fn no_client(error: &reqwest::Error) -> Error {
    let mut cause: &dyn std::error::Error = error;
    while let Some(inner) = cause.source() {
        cause = inner;
    }
    Error::unavailable(format!("the HTTP client could not start: {cause}"))
}

/// Why no byte came, and what may help.
#[derive(Clone, Debug)]
pub(crate) enum Fault {
    /// The link is refused or does not lead to the file. Another link may.
    Link(Error),
    /// The same, but a link that is a moment old can say so and work a second later.
    Fresh(Error),
    /// The host refused a new link too. After this time another one may be made.
    Gap(Error, Duration),
    /// The host is closed, silent or crawls. The link may be good, and one to another host
    /// better.
    Host(Error),
    /// Neither another link nor another try within the same read is any use.
    Final(Error),
    /// The service itself fails and gives no link now. That says nothing about the file.
    NoLink(Error),
    Other(Error),
}

impl Fault {
    /// [`Error::word`], and what only a file host does.
    pub(crate) const fn word(&self) -> &'static str {
        match self {
            Self::Link(Error::Unavailable(_)) | Self::Fresh(_) | Self::Gap(..) => "link_refused",
            Self::Host(Error::Throttled { .. }) => "host_closed",
            Self::Link(error)
            | Self::Host(error)
            | Self::Final(error)
            | Self::NoLink(error)
            | Self::Other(error) => error.word(),
        }
    }
}

impl fmt::Display for Fault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Link(error)
            | Self::Fresh(error)
            | Self::Gap(error, _)
            | Self::Host(error)
            | Self::Final(error)
            | Self::NoLink(error)
            | Self::Other(error) => error.fmt(f),
        }
    }
}

impl From<Error> for Fault {
    fn from(error: Error) -> Self {
        Self::Other(error)
    }
}

/// The file hosts of every account. Their limits count what one address does.
#[derive(Debug, Default)]
pub(crate) struct HostLimits(Mutex<HashMap<String, Arc<HostLimit>>>);

#[derive(Debug)]
struct HostLimit {
    gate: Arc<Gate>,
    used: Mutex<Instant>,
}

impl HostLimits {
    fn of(&self, host: &str, limits: Limits) -> Arc<HostLimit> {
        let now = Instant::now();
        let used = |limit: &HostLimit| *limit.used.lock().unwrap_or_else(PoisonError::into_inner);
        let mut hosts = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(limit) = hosts.get(host) {
            *limit.used.lock().unwrap_or_else(PoisonError::into_inner) = now;
            return Arc::clone(limit);
        }
        hosts.retain(|_, limit| {
            Arc::strong_count(limit) > 1 || now.duration_since(used(limit)) < KEEP_HOST
        });
        let limit = Arc::new(HostLimit {
            gate: Gate::new(limits),
            used: Mutex::new(now),
        });
        hosts.insert(host.to_owned(), Arc::clone(&limit));
        drop(hosts);
        limit
    }
}

impl HostLimit {
    /// The host turned a request away without an answer, as one does that is closed to us.
    fn turned_away(turn: &mut Permit, host: &str, reason: &str) -> Fault {
        let (after, first) = turn.turned_away();
        // It stays closed until it answers, so one warning is enough.
        if first {
            Self::warn(host, reason, after);
        }
        Fault::Host(Error::Throttled { after })
    }

    /// The host asked everyone to wait.
    fn pause(&self, host: &str, after: Duration) {
        if self.gate.pause(after) && after >= LONG {
            Self::warn(host, "it asked for a pause", after);
        }
    }

    fn warn(host: &str, reason: &str, after: Duration) {
        let seconds = after.as_secs();
        warn!(host, reason, seconds, "a debrid file host turns us away");
    }
}

/// Fetches ranges for one account from the hosts that delivery links point to. Adds no
/// credential to a link.
#[derive(Debug)]
pub(crate) struct Hosts {
    /// Holds the connections of the account, so that they can all be closed.
    http: Mutex<Option<Client>>,
    limits: Arc<HostLimits>,
    standing: Arc<Standing>,
    /// Orders the requests of the account to all hosts.
    places: Arc<Gate>,
    torbox: bool,
    /// Tests serve files from this machine or its network, without TLS.
    simulated: bool,
}

impl Hosts {
    pub(crate) fn new(
        limits: Arc<HostLimits>,
        standing: Arc<Standing>,
        torbox: bool,
        simulated: bool,
    ) -> Self {
        Self {
            http: Mutex::new(None),
            limits,
            standing,
            places: Gate::new(PLACES),
            torbox,
            simulated,
        }
    }

    fn limit(&self, host: &str) -> Arc<HostLimit> {
        let limits = if self.torbox { TORBOX_HOST } else { ANY_HOST };
        self.limits.of(host, limits)
    }

    /// Closes every idle connection. Running ones end with their request.
    pub(crate) fn close(&self) {
        *self.http.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }

    fn client(&self) -> Result<Client, Error> {
        let mut http = self.http.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(client) = &*http {
            return Ok(client.clone());
        }
        let client = builder()
            .https_only(!self.simulated)
            .dns_resolver(Guard {
                simulated: self.simulated,
            })
            .pool_idle_timeout(IDLE)
            .build()
            .map_err(|error| no_client(&error))?;
        *http = Some(client.clone());
        drop(http);
        Ok(client)
    }

    /// Whether `url` may be fetched. Host names are checked again when they resolve.
    pub(crate) fn check(&self, url: &Url) -> Result<(), Error> {
        let scheme = url.scheme() == "https" || (self.simulated && url.scheme() == "http");
        let host = url.host_str().unwrap_or_default();
        let literal = host.trim_start_matches('[').trim_end_matches(']').parse();
        if !scheme || host.is_empty() || !url.username().is_empty() || url.password().is_some() {
            return Err(Error::Malformed("a file link that is not plain HTTPS"));
        }
        if literal.is_ok_and(|ip| !reachable(ip, self.simulated)) {
            return Err(LOCAL);
        }
        Ok(())
    }

    /// Why the host is closed to us, if that is what this answer to a request can mean. After a
    /// `test` of a closed one everything but a response means that. For [`SILENCE`] the
    /// requests before it decide, see [`Permit::unanswered`].
    fn is_closed(&self, answer: &Answer, test: bool) -> Option<&'static str> {
        match answer {
            Ok(Ok(_)) => None,
            // We went nowhere.
            Ok(Err(e)) if is_local(e) => None,
            Ok(Err(e)) if is_refused(e) => Some("connection refused"),
            // A TorBox host that had enough is silent before it refuses connections.
            Err(_) if self.torbox => Some(SILENCE),
            Ok(Err(e)) if self.torbox && e.is_connect() && e.is_timeout() => Some(SILENCE),
            _ => test.then_some(SILENCE),
        }
    }

    /// Requests `range` of a file of `size` bytes once its host and the account have a place
    /// for `urgency`. The answer is checked in full, so the bytes of the returned body are
    /// those of `range`. `sent` is called for each request that goes out.
    pub(crate) async fn get(
        &self,
        link: &Url,
        range: &Range<u64>,
        size: u64,
        urgency: &Urgency,
        sent: impl Fn(),
    ) -> Result<Body, Fault> {
        let mut url = link.clone();
        for _ in 0..=MAX_REDIRECTS {
            self.check(&url)?;
            let host = url.host_str().unwrap_or_default();
            let limit = self.limit(host);
            // The host first: waiting for a closed one must not take a place from others.
            let late = |after| Fault::Final(Error::Throttled { after });
            let mut turn = limit.gate.enter(urgency).await.map_err(late)?;
            let place = self.places.enter(urgency).await.map_err(late)?;
            self.standing.check()?;
            let request = self
                .client()?
                .get(url.clone())
                .header(RANGE, format!("bytes={}-{}", range.start, range.end - 1))
                .header(ACCEPT_ENCODING, "identity");
            sent();
            let sent_at = jiff::Timestamp::now().as_millisecond();
            let answer = timeout(STALL, request.send()).await;
            if let Some(reason) = self.is_closed(&answer, turn.is_test()) {
                if reason == SILENCE && !turn.unanswered() {
                    // It may just be lost.
                    return Err(Fault::Host(Error::Timeout));
                }
                return Err(HostLimit::turned_away(&mut turn, host, reason));
            }
            let response = match answer {
                Ok(Ok(response)) => response,
                Ok(Err(e)) => return Err(failure(&e, "the file host").into()),
                Err(_) => return Err(Fault::Host(Error::Timeout)),
            };
            turn.answered();
            if !response.status().is_redirection() {
                let body = Body::check(response, range, size, sent_at, [turn, place]);
                if let Err(Fault::Other(Error::Throttled { after })) = &body {
                    limit.pause(host, *after);
                }
                return body;
            }
            url = response
                .headers()
                .get(LOCATION)
                .and_then(|to| url.join(to.to_str().ok()?).ok())
                .ok_or(Fault::Link(Error::Malformed("a redirect to nowhere")))?;
        }
        // Some servers of Real-Debrid do this to every file they are asked for. Another link
        // leads to another one, sooner or later.
        Err(Fault::Link(Error::unavailable(
            "the file server of the debrid service only points to itself",
        )))
    }
}

/// What came of a request, or that nothing did in time.
type Answer = Result<Result<Response, reqwest::Error>, Elapsed>;

const LOCAL: Error = Error::Malformed("a file link to a private or local address");
/// Why a host is taken for closed that says nothing.
const SILENCE: &str = "no answer";

/// The body of a checked range response, with the places it takes at its host and in its
/// account.
pub(crate) struct Body {
    response: Response,
    left: u64,
    /// What the host says to tell versions of the file apart, if it says anything.
    pub(crate) validator: Option<String>,
    /// When its request went out, in Unix milliseconds.
    pub(crate) sent_at: i64,
    places: [Permit; 2],
}

/// The response would show its URL.
impl fmt::Debug for Body {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Body")
            .field("left", &self.left)
            .finish_non_exhaustive()
    }
}

impl Body {
    fn check(
        response: Response,
        range: &Range<u64>,
        size: u64,
        sent_at: i64,
        places: [Permit; 2],
    ) -> Result<Self, Fault> {
        let headers = response.headers();
        let odd = |what| Err(Fault::Link(Error::Malformed(what)));
        // Says nothing about the item: the link alone may have expired.
        let refused = Error::unavailable("the file host refused the link");
        match response.status() {
            StatusCode::PARTIAL_CONTENT => {}
            StatusCode::OK => return odd("a whole file in place of a range"),
            StatusCode::BAD_REQUEST => return Err(Fault::Fresh(refused)),
            StatusCode::UNAUTHORIZED
            | StatusCode::FORBIDDEN
            | StatusCode::NOT_FOUND
            | StatusCode::GONE => return Err(Fault::Link(refused)),
            StatusCode::RANGE_NOT_SATISFIABLE => {
                let total =
                    header(headers, &CONTENT_RANGE).and_then(|r| r.strip_prefix("bytes */"));
                if total
                    .and_then(|t| t.parse().ok())
                    .is_some_and(|t: u64| t != size)
                {
                    return Err(Error::Changed.into());
                }
                return odd("a refused range inside the file");
            }
            StatusCode::TOO_MANY_REQUESTS => {
                let after = retry_after(headers, MAX_PAUSE).unwrap_or(TOO_MANY);
                return Err(Error::Throttled { after }.into());
            }
            status if status.is_server_error() => {
                return Err(match retry_after(headers, MAX_PAUSE) {
                    _ if header(headers, &X_ERROR) == Some("bytes_limit_reached") => {
                        Error::Quota { until: None }
                    }
                    Some(after) => Error::Throttled { after },
                    None => Error::unavailable("the file host is failing"),
                }
                .into());
            }
            _ => return odd("a file host status outside the documentation"),
        }
        let encoded = headers.get_all(CONTENT_ENCODING).iter();
        if encoded.into_iter().any(|e| e != "identity") {
            return odd("an encoded file body");
        }
        let Some((start, end, total)) = header(headers, &CONTENT_RANGE).and_then(content_range)
        else {
            return odd("a partial file without its position");
        };
        if total != size {
            return Err(Error::Changed.into());
        }
        if (start, end) != (range.start, range.end) {
            return odd("another range than the requested one");
        }
        let left = range.end - range.start;
        if headers.contains_key(CONTENT_LENGTH)
            && header(headers, &CONTENT_LENGTH).and_then(|l| l.parse().ok()) != Some(left)
        {
            return odd("a body length that does not match its range");
        }
        let validator = header(headers, &ETAG).or_else(|| header(headers, &LAST_MODIFIED));
        let validator = validator.map(str::to_owned);
        Ok(Self {
            response,
            left,
            validator,
            sent_at,
            places,
        })
    }

    /// Completes when another request waits for one of the places of this one.
    pub(crate) async fn wanted(&mut self) {
        let [host, account] = &mut self.places;
        tokio::select! {
            () = host.wanted() => {}
            () = account.wanted() => {}
        }
    }

    /// Whether every byte of the range came.
    pub(crate) const fn is_complete(&self) -> bool {
        self.left == 0
    }

    /// The next bytes, never more than the range holds, within `patience`. `None` only once
    /// the range is complete.
    pub(crate) async fn chunk(&mut self, patience: Duration) -> Result<Option<Bytes>, Fault> {
        loop {
            let chunk = timeout(patience, self.response.chunk())
                .await
                .map_err(|_| Fault::Host(Error::Timeout))?
                .map_err(|e| failure(&e, "the file host"))?;
            let Some(chunk) = chunk else {
                return if self.left == 0 {
                    Ok(None)
                } else {
                    Err(Error::unavailable("the file host closed the connection early").into())
                };
            };
            let len = chunk.len() as u64;
            if len > self.left {
                return Err(Error::Malformed("more bytes than the range holds").into());
            }
            self.left -= len;
            if len > 0 {
                return Ok(Some(chunk));
            }
        }
    }
}

/// The value of a header that appears exactly once.
pub(crate) fn header<'a>(headers: &'a HeaderMap, name: &HeaderName) -> Option<&'a str> {
    let mut values = headers.get_all(name).iter();
    let value = values.next()?;
    values.next().is_none().then(|| value.to_str().ok())?
}

/// `bytes 0-9/100` as start, exclusive end and total.
fn content_range(value: &str) -> Option<(u64, u64, u64)> {
    let (range, total) = value.strip_prefix("bytes ")?.split_once('/')?;
    let (first, last) = range.split_once('-')?;
    let last: u64 = last.parse().ok()?;
    Some((
        first.parse().ok()?,
        last.checked_add(1)?,
        total.parse().ok()?,
    ))
}

/// How long `Retry-After` asks to wait, as seconds or as a date, at most `longest`.
pub(crate) fn retry_after(headers: &HeaderMap, longest: Duration) -> Option<Duration> {
    let value = header(headers, &RETRY_AFTER)?.trim();
    let after = if let Ok(seconds) = value.parse() {
        Duration::from_secs(seconds)
    } else {
        let at = httpdate::parse_http_date(value).ok()?;
        at.duration_since(std::time::SystemTime::now())
            .unwrap_or_default()
    };
    // At once is what brought the refusal, and a huge value overflows the clock.
    Some(after.clamp(Duration::from_secs(1), longest))
}

/// The error for a request without a usable answer. Nothing of `error` is kept, as its
/// text can hold the URL.
pub(crate) fn failure(error: &reqwest::Error, who: &str) -> Error {
    if is_local(error) {
        LOCAL
    } else if error.is_timeout() {
        Error::Timeout
    } else if error.is_dns() {
        Error::unavailable(format!("the name of {who} could not be resolved"))
    } else if error.is_connect() {
        Error::unavailable(format!("no connection to {who}"))
    } else {
        Error::unavailable(format!("the connection to {who} broke"))
    }
}

fn is_local(error: &reqwest::Error) -> bool {
    has_cause(error, <dyn std::error::Error>::is::<Refused>)
}

/// The [`Guard`] refused an address.
#[derive(Debug)]
struct Refused;

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the host resolves to a private or local address")
    }
}

impl std::error::Error for Refused {}

/// Whether a cause of `error` fits.
fn has_cause(error: &reqwest::Error, fits: fn(&(dyn std::error::Error + 'static)) -> bool) -> bool {
    let mut source = std::error::Error::source(error);
    while let Some(cause) = source {
        if fits(cause) {
            return true;
        }
        source = cause.source();
    }
    false
}

/// Whether the other side is there and refused the connection.
fn is_refused(error: &reqwest::Error) -> bool {
    has_cause(error, |cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|e| e.kind() == std::io::ErrorKind::ConnectionRefused)
    })
}

/// Resolves names and refuses the whole answer unless every address may be fetched, so a
/// connection only ever uses addresses checked here.
struct Guard {
    simulated: bool,
}

impl Resolve for Guard {
    fn resolve(&self, name: Name) -> Resolving {
        let simulated = self.simulated;
        let host = name.as_str().to_owned();
        Box::pin(async move {
            let addrs: Vec<SocketAddr> =
                tokio::net::lookup_host((host.as_str(), 0)).await?.collect();
            if addrs.iter().any(|a| !reachable(a.ip(), simulated)) {
                return Err(Refused.into());
            }
            Ok(Box::new(addrs.into_iter()) as Addrs)
        })
    }
}

/// Whether a file host may live at `ip`: public addresses only. Simulated ones also live on
/// this machine and in its private networks.
fn reachable(ip: IpAddr, simulated: bool) -> bool {
    match ip {
        IpAddr::V4(v4) => public_v4(v4) || (simulated && (v4.is_private() || v4.is_loopback())),
        IpAddr::V6(v6) => {
            public_v6(v6) || (simulated && (v6.is_unique_local() || v6.is_loopback()))
        }
    }
}

fn public_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    !(ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_documentation()
        || ip == METADATA_V4
        // "This network", multicast and reserved.
        || a == 0
        || a >= 224
        // Shared address space (CGNAT), 100.64.0.0/10.
        || (a == 100 && b & 0xc0 == 64)
        // IETF protocol assignments, 192.0.0.0/24.
        || (a == 192 && b == 0 && c == 0))
}

fn public_v6(ip: Ipv6Addr) -> bool {
    let s = ip.segments();
    let o = ip.octets();
    if let Some(v4) = ip.to_ipv4_mapped() {
        public_v4(v4)
    } else if s[..6] == [0x64, 0xff9b, 0, 0, 0, 0] {
        // NAT64 stands for an IPv4 address.
        public_v4(Ipv4Addr::new(o[12], o[13], o[14], o[15]))
    } else if s[0] == 0x2002 {
        // So does 6to4.
        public_v4(Ipv4Addr::new(o[2], o[3], o[4], o[5]))
    } else {
        // Global unicast without the documentation prefix.
        s[0] & 0xe000 == 0x2000 && !(s[0] == 0x2001 && s[1] == 0x0db8)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gate::Class;

    fn hosts(torbox: bool, simulated: bool) -> Hosts {
        Hosts::new(Arc::default(), Arc::default(), torbox, simulated)
    }

    #[test]
    fn only_public_addresses_are_file_hosts() {
        for local in [
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "100.100.100.200",
            "0.0.0.0",
            "224.0.0.1",
            "255.255.255.255",
            "::1",
            "::",
            "fe80::1",
            "fc00::1",
            "fd00:ec2::254",
            "ff02::1",
            "::ffff:127.0.0.1",
            "::ffff:10.0.0.1",
            "64:ff9b::a9fe:a9fe",
            "2002:7f00:1::",
            "2001:db8::1",
        ] {
            assert!(!reachable(local.parse().unwrap(), false), "{local}");
        }
        for public in [
            "1.1.1.1",
            "100.128.0.1",
            // A home proxy that answers every name with an address of its own.
            "198.18.0.5",
            "2606:4700::1111",
            "::ffff:1.1.1.1",
        ] {
            assert!(reachable(public.parse().unwrap(), false), "{public}");
        }
        for near in ["127.0.0.1", "192.168.1.1", "172.17.0.2", "::1", "fd00::1"] {
            assert!(reachable(near.parse().unwrap(), true), "{near}");
        }
        for never in ["169.254.169.254", "0.0.0.0", "fe80::1"] {
            assert!(!reachable(never.parse().unwrap(), true), "{never}");
        }
    }

    #[test]
    fn links_must_be_plain_https_to_a_public_host() {
        let hosts = hosts(true, false);
        let check = |s: &str| hosts.check(&Url::parse(s).unwrap());
        assert_eq!(check("https://files.example/a?b=c"), Ok(()));
        for bad in [
            "http://files.example/a",
            "ftp://files.example/a",
            "https://user@files.example/a",
            "https://:placeholder-word@files.example/a",
            "https://127.0.0.1/a",
            "https://[::1]/a",
            // The parser turns every spelling of an address into the same literal.
            "https://0x7f000001/a",
            "https://2130706433/a",
        ] {
            assert!(matches!(check(bad), Err(Error::Malformed(_))), "{bad}");
        }
    }

    #[tokio::test]
    async fn a_name_that_resolves_to_this_machine_is_refused() {
        let url = Url::parse("https://localhost:9/a").unwrap();
        let hosts = hosts(true, false);
        let urgency = Urgency::read_ahead();
        let fault = hosts
            .get(&url, &(0..1), 1, &urgency, || {})
            .await
            .unwrap_err();
        assert!(matches!(fault, Fault::Other(e) if e == LOCAL));
    }

    #[tokio::test]
    async fn a_refused_connection_closes_the_host_for_everyone() {
        let closed = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.local_addr().unwrap()
        };
        let url = Url::parse(&format!("http://{closed}/a")).unwrap();
        let hosts = hosts(false, true);
        let sent = std::cell::Cell::new(0);
        let urgency = || Urgency::read(Class::Player, Instant::now() + CONNECT);
        let get = async || {
            let count = || sent.set(sent.get() + 1);
            let got = hosts.get(&url, &(0..1), 1, &urgency(), count).await;
            got.unwrap_err()
        };
        let after = Duration::from_secs(30);
        let first = get().await;
        assert!(matches!(first, Fault::Host(e) if e == Error::Throttled { after }));
        // Nobody else has to find out, and nobody waits for longer than it can.
        let second = get().await;
        assert!(matches!(second, Fault::Final(Error::Throttled { .. })));
        assert_eq!(sent.get(), 1);
        // Waiting for this host takes no place from the others.
        let mut players = Vec::new();
        for _ in 0..PLACES.concurrent {
            players.push(hosts.places.enter(&urgency()).await.unwrap());
        }
    }

    #[test]
    fn a_content_range_is_read_exactly() {
        assert_eq!(content_range("bytes 0-9/100"), Some((0, 10, 100)));
        for bad in [
            "bytes 0-9/*",
            "bytes */100",
            "0-9/100",
            "bytes=0-9/100",
            "bytes 0-18446744073709551615/1",
            "bytes -9/100",
            "bytes 0-9",
        ] {
            assert_eq!(content_range(bad), None, "{bad}");
        }
    }

    #[test]
    fn a_client_that_cannot_start_says_why() {
        let error = Client::builder().user_agent("a\nb").build().unwrap_err();
        let inner = std::error::Error::source(&error).unwrap().to_string();
        let said = no_client(&error).to_string();
        assert!(said.ends_with(&inner) && said.contains("start: "), "{said}");
    }

    #[test]
    fn retry_after_takes_seconds_and_dates() {
        let after = |value: String| {
            let mut headers = HeaderMap::new();
            headers.insert(RETRY_AFTER, value.parse().unwrap());
            retry_after(&headers, MAX_PAUSE)
        };
        assert_eq!(after("120".into()), Some(Duration::from_mins(2)));
        assert_eq!(after("soon".into()), None);
        let later = std::time::SystemTime::now() + Duration::from_secs(100);
        let left = after(httpdate::fmt_http_date(later)).unwrap();
        assert!((90..=100).contains(&left.as_secs()), "{left:?}");
        let past = std::time::SystemTime::now() - Duration::from_secs(100);
        let second = Some(Duration::from_secs(1));
        assert_eq!(after(httpdate::fmt_http_date(past)), second);
        assert_eq!(after("0".into()), second);
        assert_eq!(after(u64::MAX.to_string()), Some(MAX_PAUSE));
    }
}
