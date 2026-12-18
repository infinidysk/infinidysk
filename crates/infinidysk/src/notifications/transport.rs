//! Sends notification requests: one attempt each, bounded in time and response size,
//! with no redirects, retries or proxy. Destinations use HTTPS and never reach
//! link-local or cloud-metadata addresses. Private and loopback addresses, and plain
//! HTTP to them, need an explicit opt-in.
//!
//! Literal addresses are checked in [`validate_url`]. Host names are checked when they
//! resolve, by the [`Guard`] of the client the request goes through, so a name cannot
//! pass validation and then connect somewhere else.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::header::HeaderMap;
use reqwest::{Client, Request, Response, StatusCode, Url, redirect, retry};
use tokio::time::{Instant, timeout_at};

/// DNS, TCP and TLS together.
const CONNECT: Duration = Duration::from_secs(5);
/// One attempt: connect, send and read the whole response.
const ATTEMPT: Duration = Duration::from_secs(10);
/// Largest response body read, in bytes.
const MAX_BODY: usize = 64_000;
/// Instance metadata on AWS (IPv6).
const METADATA_V6: Ipv6Addr = Ipv6Addr::new(0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x0254);
/// Instance metadata on Alibaba Cloud.
const METADATA_V4: Ipv4Addr = Ipv4Addr::new(100, 100, 100, 200);

const NOT_HTTPS: &str = "The URL must use https.";
const HTTP_NEEDS_PRIVATE: &str = "Plain http is only allowed to private or loopback addresses, and only when private addresses are allowed.";
const USERINFO: &str = "The URL must not contain a user name or password.";
const FRAGMENT: &str = "The URL must not contain a fragment.";
const NO_HOST: &str = "The URL has no host.";
const NEVER: &str = "The destination is a link-local, cloud-metadata or reserved address.";
const PRIVATE: &str =
    "The destination is a private or loopback address, and private addresses are not allowed.";
const TIMED_OUT: &str = "The request timed out.";
const NOT_BUILT: &str = "The request is not valid.";
const DNS: &str = "The host name could not be resolved.";
const TLS: &str =
    "The secure connection failed, for example because the certificate is not trusted.";
const CONNECT_FAILED: &str = "Could not connect to the server.";
const CUT_SHORT: &str = "The connection closed before the response was complete.";
const FAILED: &str = "The request failed before a response arrived.";

/// Why an attempt failed. `reason` is a fixed sentence fit for history and logs: it never
/// carries the URL, a header or an error text from the server or the network stack.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Failure {
    pub(crate) reason: &'static str,
    /// The same request may succeed later: a timeout, a refused connection, a failed
    /// lookup or a connection cut mid-response. Policy, TLS and invalid requests never do.
    pub(crate) retry: bool,
}

impl Failure {
    const fn permanent(reason: &'static str) -> Self {
        Self {
            reason,
            retry: false,
        }
    }

    const fn transient(reason: &'static str) -> Self {
        Self {
            reason,
            retry: true,
        }
    }
}

/// Where an address can be reached from a destination's point of view.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Reach {
    /// Link-local, cloud metadata, multicast, broadcast, unspecified or reserved.
    Never,
    /// Loopback, private, shared (CGNAT) and other ranges not routed on the internet.
    Private,
    Public,
}

fn reach(ip: IpAddr) -> Reach {
    match ip {
        IpAddr::V4(v4) => reach_v4(v4),
        IpAddr::V6(v6) => reach_v6(v6),
    }
}

fn reach_v4(ip: Ipv4Addr) -> Reach {
    let [a, b, c, _] = ip.octets();
    if ip.is_link_local()
        || ip == METADATA_V4
        || ip.is_unspecified()
        || ip.is_broadcast()
        || ip.is_multicast()
        || a == 0
        || a >= 240
    {
        Reach::Never
    } else if ip.is_loopback()
        || ip.is_private()
        || ip.is_documentation()
        // Shared address space (CGNAT), 100.64.0.0/10.
        || (a == 100 && b & 0xc0 == 64)
        // Benchmarking, 198.18.0.0/15.
        || (a == 198 && b & 0xfe == 18)
        // IETF protocol assignments, 192.0.0.0/24.
        || (a == 192 && b == 0 && c == 0)
    {
        Reach::Private
    } else {
        Reach::Public
    }
}

fn reach_v6(ip: Ipv6Addr) -> Reach {
    let s = ip.segments();
    if ip.is_loopback() {
        Reach::Private
    } else if ip.is_unspecified()
        || ip.is_multicast()
        || ip.is_unicast_link_local()
        || ip == METADATA_V6
    {
        Reach::Never
    } else if let Some(v4) = embedded_v4(ip) {
        reach_v4(v4)
    } else if ip.is_unique_local()
        // Deprecated site-local, fec0::/10.
        || s[0] & 0xffc0 == 0xfec0
        // Documentation, 2001:db8::/32.
        || (s[0] == 0x2001 && s[1] == 0x0db8)
    {
        Reach::Private
    } else {
        Reach::Public
    }
}

/// The IPv4 address an IPv6 address stands for: IPv4-mapped (`::ffff:0:0/96`),
/// IPv4-compatible (`::/96`), NAT64 (`64:ff9b::/96`) or 6to4 (`2002::/16`).
fn embedded_v4(ip: Ipv6Addr) -> Option<Ipv4Addr> {
    let s = ip.segments();
    let o = ip.octets();
    if let Some(v4) = ip.to_ipv4_mapped() {
        Some(v4)
    } else if s[..6] == [0; 6] || s[..6] == [0x64, 0xff9b, 0, 0, 0, 0] {
        Some(Ipv4Addr::new(o[12], o[13], o[14], o[15]))
    } else if s[0] == 0x2002 {
        Some(Ipv4Addr::new(o[2], o[3], o[4], o[5]))
    } else {
        None
    }
}

/// Which addresses a request may connect to. Each policy has its own client, so a pooled
/// connection is never reused under a looser policy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Policy {
    /// HTTPS without the private opt-in.
    Public,
    /// HTTPS with the private opt-in.
    PublicOrPrivate,
    /// Plain HTTP, which needs the private opt-in.
    Private,
}

impl Policy {
    fn check(self, ip: IpAddr) -> Result<(), &'static str> {
        match (self, reach(ip)) {
            (_, Reach::Never) => Err(NEVER),
            (Self::Public, Reach::Private) => Err(PRIVATE),
            (Self::Private, Reach::Public) => Err(HTTP_NEEDS_PRIVATE),
            _ => Ok(()),
        }
    }

    /// The whole answer must pass: one bad address in a mixed answer refuses the name.
    fn screen(self, addrs: &[SocketAddr]) -> Result<(), &'static str> {
        addrs.iter().try_for_each(|a| self.check(a.ip()))
    }
}

fn policy(url: &Url, allow_private: bool) -> Result<Policy, &'static str> {
    let policy = match (url.scheme(), allow_private) {
        ("https", false) => Policy::Public,
        ("https", true) => Policy::PublicOrPrivate,
        ("http", true) => Policy::Private,
        ("http", false) => return Err(HTTP_NEEDS_PRIVATE),
        _ => return Err(NOT_HTTPS),
    };
    if !url.username().is_empty() || url.password().is_some() {
        return Err(USERINFO);
    }
    if url.fragment().is_some() {
        return Err(FRAGMENT);
    }
    let host = url.host_str().ok_or(NO_HOST)?;
    // `Url` normalizes every IP form to a literal; anything else is a name, checked by
    // the client's `Guard` when it resolves.
    if let Ok(ip) = host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .parse::<IpAddr>()
    {
        policy.check(ip)?;
    }
    Ok(policy)
}

/// Checks the scheme, the URL parts and a literal host address. Host names pass here and
/// are checked again on every resolution by [`Transport::send`].
pub(crate) fn validate_url(url: &Url, allow_private: bool) -> Result<(), &'static str> {
    policy(url, allow_private).map(drop)
}

/// The policy refused a resolved address.
#[derive(Debug)]
struct Refused(&'static str);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for Refused {}

/// Resolves names and refuses the whole answer unless every address passes the policy,
/// so the connection only ever uses addresses checked here.
struct Guard(Policy);

impl Resolve for Guard {
    fn resolve(&self, name: Name) -> Resolving {
        let policy = self.0;
        let host = name.as_str().to_owned();
        Box::pin(async move {
            let addrs: Vec<SocketAddr> =
                tokio::net::lookup_host((host.as_str(), 0)).await?.collect();
            policy.screen(&addrs).map_err(Refused)?;
            Ok(Box::new(addrs.into_iter()) as Addrs)
        })
    }
}

/// Reusable HTTP clients for notification delivery, one connection pool per address
/// policy.
pub(crate) struct Transport {
    public: Client,
    public_or_private: Client,
    private: Client,
    attempt: Duration,
}

impl Transport {
    pub(crate) fn new() -> Result<Self, reqwest::Error> {
        Ok(Self {
            public: client(Policy::Public)?,
            public_or_private: client(Policy::PublicOrPrivate)?,
            private: client(Policy::Private)?,
            attempt: ATTEMPT,
        })
    }

    /// Sends `request` once and reads the response within 10 seconds. Bodies larger than
    /// 64 KB and incomplete bodies are discarded and come back as `None`. Once received,
    /// the status and headers always reach the adapter, even when the body stalls or
    /// breaks off. Redirects come back as their 3xx status.
    pub(crate) async fn send(
        &self,
        request: Request,
        allow_private: bool,
    ) -> Result<(StatusCode, HeaderMap, Option<Vec<u8>>), Failure> {
        let client = match policy(request.url(), allow_private).map_err(Failure::permanent)? {
            Policy::Public => &self.public,
            Policy::PublicOrPrivate => &self.public_or_private,
            Policy::Private => &self.private,
        };
        attempt(client, request, Instant::now() + self.attempt).await
    }
}

fn client(policy: Policy) -> Result<Client, reqwest::Error> {
    Client::builder()
        // The S3 client turns on reqwest's HTTP/2; this one stays on HTTP/1.1.
        .http1_only()
        .user_agent(format!("infinidysk/{}", crate::update::VERSION))
        .redirect(redirect::Policy::none())
        .retry(retry::never())
        .no_proxy()
        .referer(false)
        .connect_timeout(CONNECT)
        .https_only(policy != Policy::Private)
        .dns_resolver(Guard(policy))
        .build()
}

/// Connects, sends and reads the response, all before `deadline`.
async fn attempt(
    client: &Client,
    request: Request,
    deadline: Instant,
) -> Result<(StatusCode, HeaderMap, Option<Vec<u8>>), Failure> {
    let mut response = timeout_at(deadline, client.execute(request))
        .await
        .map_err(|_| Failure::transient(TIMED_OUT))?
        .map_err(|e| failure(&e))?;
    let status = response.status();
    let headers = std::mem::take(response.headers_mut());
    if response
        .content_length()
        .is_some_and(|n| n > MAX_BODY as u64)
    {
        return Ok((status, headers, None));
    }
    // A broken body must not erase an acceptance, rejection or rate limit. Keep a
    // complete JSON receipt if only the framing was cut short. Otherwise the adapter
    // learns the body was not read and decides from the status and headers alone.
    let mut body = Vec::new();
    let read = timeout_at(deadline, read_capped(&mut response, &mut body)).await;
    let body = match read {
        Ok(Ok(true)) => Some(body),
        Ok(Ok(false)) => None,
        Err(_) | Ok(Err(_)) => serde_json::from_slice::<serde::de::IgnoredAny>(&body)
            .is_ok()
            .then_some(body),
    };
    Ok((status, headers, body))
}

/// Reads the body into `body`. Returns `false` for a body over 64 KB, which is
/// discarded.
async fn read_capped(response: &mut Response, body: &mut Vec<u8>) -> Result<bool, reqwest::Error> {
    while let Some(chunk) = response.chunk().await? {
        if body.len() + chunk.len() > MAX_BODY {
            body.clear();
            return Ok(false);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(true)
}

/// A fixed reason for a reqwest error; nothing from the error itself is kept.
fn failure(error: &reqwest::Error) -> Failure {
    let mut tls = false;
    let mut source = std::error::Error::source(error);
    while let Some(cause) = source {
        if let Some(Refused(reason)) = cause.downcast_ref::<Refused>() {
            return Failure::permanent(reason);
        }
        // rustls errors reach us as an `InvalidData` I/O error wrapping them, itself
        // wrapped in another I/O error. `io::Error::source` skips the wrapped error, so
        // step into it directly.
        source = match cause.downcast_ref::<std::io::Error>() {
            Some(io) => {
                tls |= io.kind() == std::io::ErrorKind::InvalidData && io.get_ref().is_some();
                io.get_ref()
                    .map(|inner| inner as &(dyn std::error::Error + 'static))
            }
            None => cause.source(),
        };
    }
    if error.is_timeout() {
        Failure::transient(TIMED_OUT)
    } else if error.is_builder() {
        Failure::permanent(NOT_BUILT)
    } else if error.is_dns() {
        Failure::transient(DNS)
    } else if tls {
        Failure::permanent(TLS)
    } else if error.is_connect() {
        Failure::transient(CONNECT_FAILED)
    } else if error.is_body() || error.is_decode() {
        Failure::transient(CUT_SHORT)
    } else {
        Failure::transient(FAILED)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::notifications::adapters::{Destination, Outcome, Resume};
    use crate::notifications::delivery::outcome;
    use reqwest::Method;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    fn ip(s: &str) -> IpAddr {
        s.parse().expect("valid address literal")
    }

    fn url(s: &str) -> Url {
        Url::parse(s).expect("valid url literal")
    }

    #[test]
    fn addresses_are_classified() {
        for never in [
            "169.254.169.254",
            "100.100.100.200",
            "0.0.0.0",
            "0.1.2.3",
            "255.255.255.255",
            "224.0.0.1",
            "240.0.0.1",
            "::",
            "fe80::1",
            "febf::1",
            "fd00:ec2::254",
            "ff02::1",
            "::ffff:169.254.169.254",
            "::169.254.169.254",
            "64:ff9b::a9fe:a9fe",
            "2002:a9fe:a9fe::1",
        ] {
            assert_eq!(reach(ip(never)), Reach::Never, "{never}");
        }
        for private in [
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.1",
            "192.168.1.10",
            "100.64.0.1",
            "198.18.0.1",
            "::1",
            "fd00::254",
            "fec0::1",
            "::ffff:127.0.0.1",
            "::ffff:10.0.0.1",
            "64:ff9b::a00:1",
            "2002:c0a8:101::1",
        ] {
            assert_eq!(reach(ip(private)), Reach::Private, "{private}");
        }
        for public in [
            "1.1.1.1",
            "100.128.0.1",
            "2606:4700::1111",
            "::ffff:1.1.1.1",
            "64:ff9b::101:101",
        ] {
            assert_eq!(reach(ip(public)), Reach::Public, "{public}");
        }
    }

    #[test]
    fn urls_need_https_and_no_credentials_or_fragment() {
        assert_eq!(
            validate_url(&url("https://example.com/hook"), false),
            Ok(())
        );
        assert_eq!(validate_url(&url("https://1.1.1.1/"), false), Ok(()));
        assert_eq!(
            validate_url(&url("http://example.com/"), false),
            Err(HTTP_NEEDS_PRIVATE)
        );
        // A name passes here; on plain http its addresses must be private when resolved.
        assert_eq!(validate_url(&url("http://nas.lan/"), true), Ok(()));
        assert_eq!(
            validate_url(&url("http://1.1.1.1/"), true),
            Err(HTTP_NEEDS_PRIVATE)
        );
        assert_eq!(
            validate_url(&url("ftp://example.com/"), true),
            Err(NOT_HTTPS)
        );
        assert_eq!(
            validate_url(&url("https://u:p@example.com/"), false),
            Err(USERINFO)
        );
        assert_eq!(
            validate_url(&url("https://u@example.com/"), false),
            Err(USERINFO)
        );
        assert_eq!(
            validate_url(&url("https://example.com/#x"), false),
            Err(FRAGMENT)
        );
    }

    #[test]
    fn literal_addresses_follow_the_private_opt_in() {
        for (u, strict, opted_in) in [
            ("https://127.0.0.1/", Err(PRIVATE), Ok(())),
            ("https://[::1]/", Err(PRIVATE), Ok(())),
            ("https://[::ffff:192.168.1.1]/", Err(PRIVATE), Ok(())),
            // `Url` turns these spellings into 127.0.0.1.
            ("https://2130706433/", Err(PRIVATE), Ok(())),
            ("https://0x7f.1/", Err(PRIVATE), Ok(())),
            ("http://192.168.1.10:8080/", Err(HTTP_NEEDS_PRIVATE), Ok(())),
            ("https://169.254.169.254/", Err(NEVER), Err(NEVER)),
            ("https://[::ffff:169.254.169.254]/", Err(NEVER), Err(NEVER)),
            ("https://[fd00:ec2::254]/", Err(NEVER), Err(NEVER)),
            ("http://[fe80::1]/", Err(HTTP_NEEDS_PRIVATE), Err(NEVER)),
        ] {
            assert_eq!(validate_url(&url(u), false), strict, "{u}");
            assert_eq!(validate_url(&url(u), true), opted_in, "{u}");
        }
    }

    #[test]
    fn mixed_answers_are_refused_whole() {
        let at = |s: &str| SocketAddr::new(ip(s), 0);
        let public = at("1.1.1.1");
        let private = at("192.168.1.1");
        let metadata = at("169.254.169.254");
        assert_eq!(Policy::Public.screen(&[public]), Ok(()));
        assert_eq!(Policy::Public.screen(&[public, private]), Err(PRIVATE));
        assert_eq!(Policy::PublicOrPrivate.screen(&[public, private]), Ok(()));
        assert_eq!(
            Policy::PublicOrPrivate.screen(&[public, metadata]),
            Err(NEVER)
        );
        assert_eq!(Policy::Private.screen(&[private, at("::1")]), Ok(()));
        assert_eq!(
            Policy::Private.screen(&[private, public]),
            Err(HTTP_NEEDS_PRIVATE)
        );
        assert_eq!(Policy::Private.screen(&[private, metadata]), Err(NEVER));
    }

    /// Serves one connection: reads the request head and body, then writes `response`
    /// and closes. Returns the raw request.
    async fn serve(response: Vec<u8>) -> (SocketAddr, tokio::task::JoinHandle<Vec<u8>>) {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback");
        let addr = listener
            .local_addr()
            .expect("bound listener has an address");
        let task = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accept");
            let mut request = Vec::new();
            let mut buf = [0; 4096];
            loop {
                let n = stream.read(&mut buf).await.expect("read request");
                request.extend_from_slice(&buf[..n]);
                let text = String::from_utf8_lossy(&request).to_ascii_lowercase();
                if let Some(end) = text.find("\r\n\r\n") {
                    let length = text
                        .lines()
                        .find_map(|l| l.strip_prefix("content-length: "))
                        .map_or(0, |v| v.trim().parse().expect("numeric content length"));
                    if request.len() >= end + 4 + length {
                        break;
                    }
                }
                if n == 0 {
                    break;
                }
            }
            let _ = stream.write_all(&response).await;
            let _ = stream.shutdown().await;
            request
        });
        (addr, task)
    }

    fn post(u: &str) -> Request {
        let mut request = Request::new(Method::POST, url(u));
        *request.body_mut() = Some(r#"{"text":"hi"}"#.into());
        request
    }

    fn ok_with_body(len: usize) -> Vec<u8> {
        let mut out =
            format!("HTTP/1.1 200 OK\r\ncontent-length: {len}\r\nx-a: b\r\n\r\n").into_bytes();
        out.resize(out.len() + len, b'x');
        out
    }

    #[tokio::test]
    async fn loopback_post_returns_status_headers_and_body() {
        let transport = Transport::new().expect("client builds");
        let (addr, server) = serve(b"HTTP/1.1 204 No Content\r\nx-a: b\r\n\r\n".to_vec()).await;
        let (status, headers, body) = transport
            .send(post(&format!("http://{addr}/hook")), true)
            .await
            .expect("loopback send succeeds");
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert_eq!(
            headers
                .get("x-a")
                .map(reqwest::header::HeaderValue::as_bytes),
            Some(&b"b"[..])
        );
        assert_eq!(
            body.as_deref(),
            Some(&b""[..]),
            "an empty body is a complete body"
        );
        let request = String::from_utf8(server.await.expect("server task")).expect("utf-8");
        assert!(request.starts_with("POST /hook HTTP/1.1\r\n"), "{request}");
        assert!(request.ends_with(r#"{"text":"hi"}"#), "{request}");

        // A request-level User-Agent overrides the client default on the wire.
        let (addr, server) = serve(ok_with_body(0)).await;
        let mut custom = post(&format!("http://{addr}/hook"));
        custom.headers_mut().insert(
            reqwest::header::USER_AGENT,
            reqwest::header::HeaderValue::from_static("DiscordBot (https://example.com, 1.0)"),
        );
        transport
            .send(custom, true)
            .await
            .expect("custom user-agent send succeeds");
        let raw = String::from_utf8(server.await.expect("server task")).expect("utf-8");
        assert!(
            raw.to_ascii_lowercase()
                .contains("user-agent: discordbot (https://example.com, 1.0)\r\n"),
            "{raw}"
        );
    }

    #[tokio::test]
    async fn loopback_needs_the_opt_in_and_a_name_is_checked_when_resolved() {
        let transport = Transport::new().expect("client builds");
        let literal = transport
            .send(post("http://127.0.0.1:9/"), false)
            .await
            .expect_err("loopback refused without opt-in");
        assert_eq!(literal, Failure::permanent(HTTP_NEEDS_PRIVATE));

        // `localhost` passes validation as a name, so only the resolver can refuse it.
        let (addr, _server) = serve(ok_with_body(0)).await;
        let named = transport
            .send(post(&format!("https://localhost:{}/", addr.port())), false)
            .await
            .expect_err("loopback name refused without opt-in");
        assert_eq!(named, Failure::permanent(PRIVATE));

        let (status, ..) = transport
            .send(post(&format!("http://localhost:{}/", addr.port())), true)
            .await
            .expect("loopback name allowed with opt-in");
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn bodies_are_capped_at_64_kb() {
        let transport = Transport::new().expect("client builds");
        let (addr, _server) = serve(ok_with_body(MAX_BODY)).await;
        let (_, _, body) = transport
            .send(post(&format!("http://{addr}/")), true)
            .await
            .expect("a body at the limit is read");
        assert_eq!(body.map(|body| body.len()), Some(MAX_BODY));

        let (addr, _server) = serve(ok_with_body(MAX_BODY + 1)).await;
        let (status, _, declared) = transport
            .send(post(&format!("http://{addr}/")), true)
            .await
            .expect("declared length over the limit still returns status");
        assert_eq!(status, StatusCode::OK);
        assert_eq!(declared, None);

        // No length: the cap applies while reading, discarding the body.
        let mut unsized_body = b"HTTP/1.1 200 OK\r\nconnection: close\r\n\r\n".to_vec();
        unsized_body.resize(unsized_body.len() + MAX_BODY + 1, b'x');
        let (addr, _server) = serve(unsized_body).await;
        let (status, _, streamed) = transport
            .send(post(&format!("http://{addr}/")), true)
            .await
            .expect("streamed body over the limit still returns status");
        assert_eq!(status, StatusCode::OK);
        assert_eq!(streamed, None);
    }

    #[tokio::test]
    async fn redirects_are_returned_not_followed() {
        let transport = Transport::new().expect("client builds");
        let target = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback");
        let location = target.local_addr().expect("bound listener has an address");
        let (addr, _server) = serve(
            format!("HTTP/1.1 307 Temporary Redirect\r\nlocation: http://{location}/\r\ncontent-length: 0\r\n\r\n")
                .into_bytes(),
        )
        .await;
        let (status, headers, _) = transport
            .send(post(&format!("http://{addr}/")), true)
            .await
            .expect("redirect response comes back");
        assert_eq!(status, StatusCode::TEMPORARY_REDIRECT);
        assert!(headers.contains_key("location"));
        let followed = tokio::time::timeout(Duration::from_millis(200), target.accept()).await;
        assert!(followed.is_err(), "the redirect target was contacted");
    }

    /// Serves one connection: reads the request, writes `response` and then stalls
    /// without closing, so the client sees a body that never finishes.
    async fn serve_and_stall(response: &'static [u8]) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback");
        let addr = listener
            .local_addr()
            .expect("bound listener has an address");
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accept");
            let mut buf = [0; 4096];
            let _ = stream.read(&mut buf).await;
            let _ = stream.write_all(response).await;
            tokio::time::sleep(Duration::from_secs(30)).await;
        });
        addr
    }

    #[tokio::test]
    async fn timeouts_cover_the_response_body() {
        let mut transport = Transport::new().expect("client builds");
        transport.attempt = Duration::from_millis(300);
        // Headers promise ten bytes, then the body stalls.
        let addr = serve_and_stall(b"HTTP/1.1 200 OK\r\ncontent-length: 10\r\n\r\nabc").await;
        let (status, _, body) = tokio::time::timeout(
            Duration::from_secs(5),
            transport.send(post(&format!("http://{addr}/")), true),
        )
        .await
        .expect("stalled body respects the attempt deadline")
        .expect("the received status survives the stall");
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, None);

        // A complete JSON document is kept even when the connection then stalls.
        let addr = serve_and_stall(
            b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\nb\r\n{\"ok\":true}\r\n",
        )
        .await;
        let (status, _, body) = transport
            .send(post(&format!("http://{addr}/")), true)
            .await
            .expect("complete JSON before the stall comes back");
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body.as_deref(), Some(&br#"{"ok":true}"#[..]));
    }

    #[tokio::test]
    async fn stalled_refusals_keep_their_status_and_cooldown() {
        let mut transport = Transport::new().expect("client builds");
        transport.attempt = Duration::from_millis(300);
        let addr = serve_and_stall(
            b"HTTP/1.1 429 Too Many Requests\r\nretry-after: 600\r\ncontent-length: 64\r\n\r\n{\"message\":",
        )
        .await;
        let started = Instant::now();
        let (status, headers, body) = transport
            .send(post(&format!("http://{addr}/")), true)
            .await
            .expect("a stalled 429 still comes back");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "the deadline held"
        );
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(body, None, "a partial body is not passed on");
        let webhook = Destination::Webhook {
            url: format!("http://{addr}/"),
            secret: String::new(),
        };
        assert_eq!(
            outcome(&webhook, status, &headers, body),
            Outcome::Retry {
                after: Some(Duration::from_secs(600)),
                reason: "the service is rate limiting notifications",
            }
        );
    }

    #[tokio::test]
    async fn cut_short_refusals_keep_their_status_and_cooldown() {
        let transport = Transport::new().expect("client builds");
        let send = async |response: &str| {
            let (addr, _server) = serve(response.as_bytes().to_vec()).await;
            transport.send(post(&format!("http://{addr}/")), true).await
        };

        // The cooldown in `Retry-After` survives a body cut short.
        let (status, headers, body) = send(
            "HTTP/1.1 429 Too Many Requests\r\nretry-after: 600\r\ncontent-length: 64\r\n\r\n{\"message\":",
        )
        .await
        .expect("a cut-short 429 still comes back");
        assert_eq!(body, None);
        let webhook = Destination::Webhook {
            url: "http://127.0.0.1/".into(),
            secret: String::new(),
        };
        assert_eq!(
            outcome(&webhook, status, &headers, body.clone()),
            Outcome::Retry {
                after: Some(Duration::from_secs(600)),
                reason: "the service is rate limiting notifications",
            }
        );

        // A permanent refusal stays permanent: Pushover forbids repeating a 400.
        let (status, headers, body) = send(
            "HTTP/1.1 400 Bad Request\r\ncontent-length: 64\r\n\r\n{\"status\":0,\"errors\":[\"user",
        )
        .await
        .expect("a cut-short 400 still comes back");
        let pushover = Destination::Pushover {
            token: "a".repeat(30),
            user_key: "u".repeat(30),
        };
        assert_eq!(
            outcome(&pushover, status, &headers, body.clone()),
            Outcome::Paused {
                resume: Resume::OnChange,
                reason: "pushover rejected the application token or user key",
            }
        );

        // A complete JSON body is kept when only the declared length was wrong.
        let (status, _, body) = send(
            "HTTP/1.1 429 Too Many Requests\r\ncontent-length: 64\r\n\r\n{\"retry_after\":12.5}",
        )
        .await
        .expect("a 429 with complete JSON comes back");
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(body.as_deref(), Some(&br#"{"retry_after":12.5}"#[..]));
        let (status, _, body) = send("HTTP/1.1 200 OK\r\ncontent-length: 64\r\n\r\n{\"ok\":true}")
            .await
            .expect("a 200 with complete JSON comes back");
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body.as_deref(), Some(&br#"{"ok":true}"#[..]));

        // A webhook has already accepted this POST. Pushover's receipt is unread, so
        // the notice may have been delivered.
        let (status, headers, body) =
            send("HTTP/1.1 200 OK\r\ncontent-length: 64\r\n\r\n{\"ok\":tr")
                .await
                .expect("a cut-short 200 still carries its status");
        assert_eq!(body, None);
        assert_eq!(
            outcome(&webhook, status, &headers, body.clone()),
            Outcome::Accepted
        );
        assert_eq!(
            outcome(&pushover, status, &headers, body),
            Outcome::Unconfirmed {
                after: None,
                reason: "the service accepted the request, but its reply could not be read; \
                         the notification may have been delivered",
            }
        );
    }

    #[tokio::test]
    async fn refused_connections_retry_and_tls_failures_do_not() {
        let transport = Transport::new().expect("client builds");
        let refused = transport
            // No server can listen on port 0.
            .send(post("http://127.0.0.1:0/"), true)
            .await
            .expect_err("nothing listens");
        assert_eq!(refused, Failure::transient(CONNECT_FAILED));

        // Plain HTTP where TLS is expected fails the handshake.
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback");
        let addr = listener
            .local_addr()
            .expect("bound listener has an address");
        let _server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accept");
            let mut buf = [0; 4096];
            let _ = stream.read(&mut buf).await;
            let _ = stream.write_all(&ok_with_body(0)).await;
            let _ = stream.shutdown().await;
        });
        let tls = transport
            .send(post(&format!("https://{addr}/")), true)
            .await
            .expect_err("handshake fails");
        assert_eq!(tls, Failure::permanent(TLS));
    }
}
