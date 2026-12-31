//! The two HTTP clients, and the checks every file host response passes before its bytes
//! are used.

use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::ops::Range;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use bytes::Bytes;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::header::{
    ACCEPT_ENCODING, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_RANGE, ETAG, HeaderMap, HeaderName,
    LOCATION, RANGE, RETRY_AFTER,
};
use reqwest::{Client, ClientBuilder, Response, StatusCode, Url, redirect, retry};
use tokio::time::timeout;

use crate::error::Error;

/// DNS, TCP and TLS together.
const CONNECT: Duration = Duration::from_secs(10);
/// Longest silence of a file host: before its answer, and inside a body.
pub(crate) const STALL: Duration = Duration::from_secs(15);
const MAX_REDIRECTS: usize = 3;
/// How long a connection waits for the next range of any file. A player that reads 8 MB in
/// this time or faster keeps its connection.
const IDLE: Duration = Duration::from_secs(10);
/// Pause after a "too many requests" from a file host that does not say how long.
const HOST_PAUSE: Duration = Duration::from_secs(5);
/// Instance metadata on Alibaba Cloud, the one such address outside the private ranges.
const METADATA_V4: Ipv4Addr = Ipv4Addr::new(100, 100, 100, 200);

/// Settings shared by both clients. Neither follows redirects by itself, repeats a
/// request, takes a proxy from the environment or tells a host where a link came from.
fn builder() -> ClientBuilder {
    Client::builder()
        // Another client turns on reqwest's HTTP/2. Here a dropped range must end its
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
    builder().build().map_err(|_| no_client())
}

fn no_client() -> Error {
    Error::unavailable("the HTTP client could not start")
}

/// Why a file host's answer is of no use.
#[derive(Debug)]
pub(crate) enum Fault {
    /// The link is refused or does not lead to the file. Another link may.
    Link(Error),
    Other(Error),
}

impl From<Error> for Fault {
    fn from(error: Error) -> Self {
        Self::Other(error)
    }
}

/// Fetches ranges from the hosts that delivery links point to. Sends them no credential.
#[derive(Debug)]
pub(crate) struct Hosts {
    /// Holds the connections of one account, so that they can all be closed.
    http: Mutex<Option<Client>>,
    /// Tests serve files from this machine without TLS.
    loopback: bool,
}

impl Hosts {
    pub(crate) const fn new(loopback: bool) -> Self {
        Self {
            http: Mutex::new(None),
            loopback,
        }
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
            .https_only(!self.loopback)
            .dns_resolver(Guard {
                loopback: self.loopback,
            })
            .pool_idle_timeout(IDLE)
            .build()
            .map_err(|_| no_client())?;
        *http = Some(client.clone());
        drop(http);
        Ok(client)
    }

    /// Whether `url` may be fetched. Host names are checked again when they resolve.
    pub(crate) fn check(&self, url: &Url) -> Result<(), Error> {
        let scheme = url.scheme() == "https" || (self.loopback && url.scheme() == "http");
        let host = url.host_str().unwrap_or_default();
        let literal = host.trim_start_matches('[').trim_end_matches(']').parse();
        if !scheme || host.is_empty() || !url.username().is_empty() || url.password().is_some() {
            return Err(Error::Malformed("a file link that is not plain HTTPS"));
        }
        if literal.is_ok_and(|ip| !reachable(ip, self.loopback)) {
            return Err(LOCAL);
        }
        Ok(())
    }

    /// Requests `range` of a file of `size` bytes. The answer is checked in full, so the
    /// bytes of the returned body are those of `range`.
    pub(crate) async fn get(
        &self,
        link: &Url,
        range: &Range<u64>,
        size: u64,
    ) -> Result<Body, Fault> {
        let http = self.client()?;
        let mut url = link.clone();
        for _ in 0..=MAX_REDIRECTS {
            self.check(&url)?;
            let request = http
                .get(url.clone())
                .header(RANGE, format!("bytes={}-{}", range.start, range.end - 1))
                .header(ACCEPT_ENCODING, "identity");
            let response = timeout(STALL, request.send())
                .await
                .map_err(|_| Error::Timeout)?
                .map_err(|e| failure(&e, "the file host"))?;
            if !response.status().is_redirection() {
                return Body::check(response, range, size);
            }
            url = response
                .headers()
                .get(LOCATION)
                .and_then(|to| url.join(to.to_str().ok()?).ok())
                .ok_or(Fault::Link(Error::Malformed("a redirect to nowhere")))?;
        }
        Err(Fault::Link(Error::Malformed("too many redirects")))
    }
}

const LOCAL: Error = Error::Malformed("a file link to a private or local address");

/// The body of a checked range response.
#[derive(Debug)]
pub(crate) struct Body {
    response: Response,
    left: u64,
    pub(crate) proof: Option<Proof>,
}

impl Body {
    fn check(response: Response, range: &Range<u64>, size: u64) -> Result<Self, Fault> {
        let headers = response.headers();
        let odd = |what| Err(Fault::Link(Error::Malformed(what)));
        match response.status() {
            StatusCode::PARTIAL_CONTENT => {}
            StatusCode::OK => return odd("a whole file in place of a range"),
            StatusCode::BAD_REQUEST
            | StatusCode::UNAUTHORIZED
            | StatusCode::FORBIDDEN
            | StatusCode::NOT_FOUND
            | StatusCode::GONE => {
                // Says nothing about the item: the link alone may have expired.
                return Err(Fault::Link(Error::unavailable(
                    "the file host refused the link",
                )));
            }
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
                let after = retry_after(headers).unwrap_or(HOST_PAUSE);
                return Err(Error::Throttled { after }.into());
            }
            status if status.is_server_error() => {
                return Err(match retry_after(headers) {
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
        let proof = Proof::strong(headers);
        Ok(Self {
            response,
            left,
            proof,
        })
    }

    /// The next bytes, never more than the range holds. `None` only once the range is
    /// complete.
    pub(crate) async fn chunk(&mut self) -> Result<Option<Bytes>, Error> {
        loop {
            let chunk = timeout(STALL, self.response.chunk())
                .await
                .map_err(|_| Error::Timeout)?
                .map_err(|e| failure(&e, "the file host"))?;
            let Some(chunk) = chunk else {
                return if self.left == 0 {
                    Ok(None)
                } else {
                    Err(Error::unavailable(
                        "the file host closed the connection early",
                    ))
                };
            };
            let len = chunk.len() as u64;
            if len > self.left {
                return Err(Error::Malformed("more bytes than the range holds"));
            }
            self.left -= len;
            if len > 0 {
                return Ok(Some(chunk));
            }
        }
    }
}

/// What shows that responses hold the same bytes: the strong validator that every response
/// of a handle carried.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct Proof(pub(crate) String);

impl Proof {
    /// The one strong `ETag` of a response.
    fn strong(headers: &HeaderMap) -> Option<Self> {
        let tag = header(headers, &ETAG)?;
        let inner = tag.strip_prefix('"')?.strip_suffix('"')?;
        (!inner.is_empty() && !inner.contains('"')).then(|| Self(tag.to_owned()))
    }

    /// The form to store, and to compare with a stored one.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A host may put anything into a validator, so logs do not get it.
impl fmt::Debug for Proof {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Proof(..)")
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

/// How long `Retry-After` asks to wait, as seconds or as a date.
pub(crate) fn retry_after(headers: &HeaderMap) -> Option<Duration> {
    let value = header(headers, &RETRY_AFTER)?.trim();
    if let Ok(seconds) = value.parse() {
        return Some(Duration::from_secs(seconds));
    }
    let at = httpdate::parse_http_date(value).ok()?;
    Some(
        at.duration_since(std::time::SystemTime::now())
            .unwrap_or_default(),
    )
}

/// The error for a request without a usable answer. Nothing of `error` is kept, as its
/// text can hold the URL.
pub(crate) fn failure(error: &reqwest::Error, who: &str) -> Error {
    if refused_address(error) {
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

/// The [`Guard`] refused an address.
#[derive(Debug)]
struct Refused;

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the host resolves to a private or local address")
    }
}

impl std::error::Error for Refused {}

fn refused_address(error: &reqwest::Error) -> bool {
    let mut source = std::error::Error::source(error);
    while let Some(cause) = source {
        if cause.is::<Refused>() {
            return true;
        }
        source = cause.source();
    }
    false
}

/// Resolves names and refuses the whole answer unless every address may be fetched, so a
/// connection only ever uses addresses checked here.
struct Guard {
    loopback: bool,
}

impl Resolve for Guard {
    fn resolve(&self, name: Name) -> Resolving {
        let loopback = self.loopback;
        let host = name.as_str().to_owned();
        Box::pin(async move {
            let addrs: Vec<SocketAddr> =
                tokio::net::lookup_host((host.as_str(), 0)).await?.collect();
            if addrs.iter().any(|a| !reachable(a.ip(), loopback)) {
                return Err(Refused.into());
            }
            Ok(Box::new(addrs.into_iter()) as Addrs)
        })
    }
}

/// Whether a file host may live at `ip`: public addresses only, and loopback for tests.
fn reachable(ip: IpAddr, loopback: bool) -> bool {
    (loopback && ip.is_loopback())
        || match ip {
            IpAddr::V4(v4) => public_v4(v4),
            IpAddr::V6(v6) => public_v6(v6),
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
        // Benchmarking, 198.18.0.0/15.
        || (a == 198 && b & 0xfe == 18)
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
            "2606:4700::1111",
            "::ffff:1.1.1.1",
        ] {
            assert!(reachable(public.parse().unwrap(), false), "{public}");
        }
        assert!(reachable("127.0.0.1".parse().unwrap(), true));
        assert!(!reachable("192.168.1.1".parse().unwrap(), true));
    }

    #[test]
    fn links_must_be_plain_https_to_a_public_host() {
        let hosts = Hosts::new(false);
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
        let hosts = Hosts::new(false);
        let fault = hosts.get(&url, &(0..1), 1).await.unwrap_err();
        assert!(matches!(fault, Fault::Other(e) if e == LOCAL));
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
    fn only_one_strong_etag_is_proof() {
        let proof = |tags: &[&'static str]| {
            let mut headers = HeaderMap::new();
            for tag in tags {
                headers.append(ETAG, tag.parse().unwrap());
            }
            Proof::strong(&headers).map(|p| p.0)
        };
        assert_eq!(proof(&["\"a-1\""]).as_deref(), Some("\"a-1\""));
        for none in [
            &["W/\"a\""][..],
            &["a"],
            &["\"\""],
            &["\""],
            &["\"a\"", "\"b\""],
            &[],
        ] {
            assert_eq!(proof(none), None, "{none:?}");
        }
    }

    #[test]
    fn retry_after_takes_seconds_and_dates() {
        let after = |value: String| {
            let mut headers = HeaderMap::new();
            headers.insert(RETRY_AFTER, value.parse().unwrap());
            retry_after(&headers)
        };
        assert_eq!(after("120".into()), Some(Duration::from_mins(2)));
        assert_eq!(after("soon".into()), None);
        let later = std::time::SystemTime::now() + Duration::from_secs(100);
        let left = after(httpdate::fmt_http_date(later)).unwrap();
        assert!((90..=100).contains(&left.as_secs()), "{left:?}");
        let past = std::time::SystemTime::now() - Duration::from_secs(100);
        assert_eq!(after(httpdate::fmt_http_date(past)), Some(Duration::ZERO));
    }
}
