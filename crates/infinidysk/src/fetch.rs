//! Fetches NZBs for `mode=addurl`: http(s) only, bounded in time, redirects and size, and
//! never from link-local or cloud-metadata addresses. LAN and loopback stay allowed, since
//! indexer proxies live there.

use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use infinidysk_queue::{names::has_password_marker, nzb::MAX_NZB, service::SubmissionName};
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::header::{CONTENT_DISPOSITION, HeaderMap, HeaderValue, LOCATION, USER_AGENT};
use reqwest::{Client, Url, redirect};

use crate::config::NzbUserAgent;

/// Covers DNS, every redirect and the whole body.
const TOTAL: Duration = Duration::from_mins(1);
const MAX_REDIRECTS: usize = 10;
/// Instance metadata on some clouds.
const METADATA_V6: Ipv6Addr = Ipv6Addr::new(0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x0254);
/// The job name newznab indexers send.
const DNZB_NAME: &str = "x-dnzb-name";

pub(crate) fn nzb_get(
    http: &Client,
    url: impl reqwest::IntoUrl,
    agent: NzbUserAgent,
) -> reqwest::RequestBuilder {
    let request = http.get(url);
    match agent {
        NzbUserAgent::Sabnzbd => request.header(USER_AGENT, "SABnzbd/5.2.0"),
        NzbUserAgent::Infinidysk => request.header(
            USER_AGENT,
            format!("infinidysk/{}", crate::update::running()),
        ),
    }
}

pub struct Fetched {
    /// Job names the response suggests, best first; see [`names`].
    pub names: Vec<String>,
    /// A response header can repeat part of any URL in the redirect chain.
    pub name_source: SubmissionName,
    pub body: Vec<u8>,
}

pub struct Fetcher {
    http: Client,
}

impl Fetcher {
    pub fn new() -> Result<Self, reqwest::Error> {
        let http = Client::builder()
            // The S3 client turns on reqwest's HTTP/2; this one stays on HTTP/1.1.
            .http1_only()
            .redirect(redirect::Policy::none())
            .no_proxy()
            .dns_resolver(Guard)
            .build()?;
        Ok(Self { http })
    }

    /// Downloads `url`. The error is a reason fit for history: it never contains the URL,
    /// which may carry an indexer API key.
    pub async fn fetch(&self, url: &str, agent: NzbUserAgent) -> Result<Fetched, String> {
        tokio::time::timeout(TOTAL, self.follow(url, agent))
            .await
            .unwrap_or_else(|_| Err("Fetching the NZB timed out after 60 seconds.".to_owned()))
    }

    async fn follow(&self, requested: &str, agent: NzbUserAgent) -> Result<Fetched, String> {
        let mut name_source = url_name_source(requested);
        let asked = Url::parse(requested).map_err(|_| "The URL is not valid.".to_owned())?;
        let mut url = asked.clone();
        for _ in 0..=MAX_REDIRECTS {
            allowed(&url)?;
            let mut response = nzb_get(&self.http, url.clone(), agent)
                .send()
                .await
                .map_err(|e| reason(&e))?;
            let status = response.status();
            if status.is_redirection() {
                let location = response
                    .headers()
                    .get(LOCATION)
                    .and_then(|l| l.to_str().ok())
                    .ok_or_else(|| format!("The indexer answered {status} without a location."))?;
                if name_source == SubmissionName::Original {
                    name_source = url_name_source(location);
                }
                url = url
                    .join(location)
                    .map_err(|_| "The indexer redirected to an invalid URL.".to_owned())?;
                continue;
            }
            if !status.is_success() {
                return Err(format!("The indexer answered {status}."));
            }
            let names = names(response.headers(), &asked, &url);
            let mut body = Vec::new();
            while let Some(chunk) = response.chunk().await.map_err(|e| reason(&e))? {
                if (body.len() + chunk.len()) as u64 > MAX_NZB {
                    return Err("The NZB is larger than 256 MB.".to_owned());
                }
                body.extend_from_slice(&chunk);
            }
            return Ok(Fetched {
                names,
                name_source,
                body,
            });
        }
        Err(format!(
            "The indexer redirected more than {MAX_REDIRECTS} times."
        ))
    }
}

/// Refuses other schemes and literal addresses we never fetch from; names are checked
/// when they resolve.
fn allowed(url: &Url) -> Result<(), String> {
    if !matches!(url.scheme(), "http" | "https") {
        return Err("Only http and https URLs can be fetched.".to_owned());
    }
    let Some(host) = url.host_str() else {
        return Err("The URL has no host.".to_owned());
    };
    let literal = host.trim_start_matches('[').trim_end_matches(']').parse();
    if literal.is_ok_and(denied) {
        return Err(REFUSED.to_owned());
    }
    Ok(())
}

const REFUSED: &str = "The URL points to a link-local or cloud-metadata address.";

/// Link-local and cloud-metadata addresses, IPv4-mapped ones included.
fn denied(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_link_local(),
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => v4.is_link_local(),
            None => v6.segments()[0] & 0xffc0 == 0xfe80 || v6 == METADATA_V6,
        },
    }
}

/// Resolves names and refuses the whole answer if any address is denied, so the
/// connection only ever uses addresses checked here.
struct Guard;

impl Resolve for Guard {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().to_owned();
        Box::pin(async move {
            let addrs: Vec<SocketAddr> =
                tokio::net::lookup_host((host.as_str(), 0)).await?.collect();
            if addrs.iter().any(|a| denied(a.ip())) {
                return Err(REFUSED.into());
            }
            Ok(Box::new(addrs.into_iter()) as Addrs)
        })
    }
}

/// The error and its causes, without the URL.
fn reason(error: &reqwest::Error) -> String {
    if error.is_timeout() {
        return "Fetching the NZB timed out.".to_owned();
    }
    let mut out = "Could not fetch the NZB".to_owned();
    let mut source = std::error::Error::source(error);
    while let Some(cause) = source {
        out.push_str(": ");
        out.push_str(&cause.to_string());
        source = cause.source();
    }
    out.push('.');
    out
}

/// Check the raw URL because parsing a request or resolving a redirect can
/// remove a marked segment followed by `..`. Match the URL parser's handling
/// of ASCII tabs and newlines.
fn url_name_source(raw: &str) -> SubmissionName {
    let path = raw.split(['?', '#']).next().unwrap_or(raw);
    let path = path.replace(['\t', '\r', '\n'], "");
    if has_password_marker(&percent_encoding::percent_decode_str(&path).decode_utf8_lossy()) {
        SubmissionName::Unverified
    } else {
        SubmissionName::Original
    }
}

/// Job names the response suggests, best first: `X-DNZB-Name`, the `Content-Disposition`
/// file name, then an NZB file name in the last path segment of the URL asked for and
/// of the URL redirected to. Names stay raw: the caller runs each through
/// `sab::nzb_file_name`, which drops a `.gz` or `.bz2` suffix once, as for uploads, and
/// takes the first valid one.
///
/// Two departures from SABnzbd, both on purpose: a last path segment that does not name
/// an NZB file is never used (an opaque `/api` or an id would give many jobs one name),
/// and nothing comes from the query string, which can carry an indexer API key.
fn names(headers: &HeaderMap, asked: &Url, served: &Url) -> Vec<String> {
    let header = |name: &str| headers.get(name).map(header_text);
    let dnzb = header(DNZB_NAME);
    let disposition = header(CONTENT_DISPOSITION.as_str()).and_then(|v| disposition_name(&v));
    [dnzb, disposition, path_name(asked), path_name(served)]
        .into_iter()
        .flatten()
        .filter(|name| !name.trim().is_empty())
        .collect()
}

/// A header value as UTF-8, else as Latin-1. Some indexers send Latin-1 names, and
/// SABnzbd's Python HTTP client reads every header byte as Latin-1, so it keeps them.
fn header_text(value: &HeaderValue) -> String {
    let bytes = value.as_bytes();
    std::str::from_utf8(bytes).map_or_else(
        |_| bytes.iter().copied().map(char::from).collect(),
        str::to_owned,
    )
}

/// `s` without `suffix`, compared ignoring ASCII case.
fn strip_suffix<'a>(s: &'a str, suffix: &str) -> Option<&'a str> {
    let cut = s.len().checked_sub(suffix.len())?;
    if s.get(cut..)?.eq_ignore_ascii_case(suffix) {
        s.get(..cut)
    } else {
        None
    }
}

/// `filename*=UTF-8''…` or `filename="…"`.
fn disposition_name(value: &str) -> Option<String> {
    let mut plain = None;
    for part in value.split(';').map(str::trim) {
        let Some((key, v)) = part.split_once('=') else {
            continue;
        };
        match key.trim().to_ascii_lowercase().as_str() {
            "filename*" => {
                let encoded = v.trim().split_once("''").map_or(v, |(_, e)| e);
                let decoded = percent_encoding::percent_decode_str(encoded)
                    .decode_utf8()
                    .ok()?;
                return Some(decoded.into_owned()).filter(|n| !n.is_empty());
            }
            "filename" => plain = Some(v.trim().trim_matches('"').to_owned()),
            _ => {}
        }
    }
    plain.filter(|n| !n.is_empty())
}

/// The last path segment when it names an NZB file (`.nzb`, `.nzb.gz` or `.nzb.bz2`);
/// other segments are often ids.
fn path_name(url: &Url) -> Option<String> {
    let last = url.path_segments()?.next_back()?;
    let last = percent_encoding::percent_decode_str(last)
        .decode_utf8()
        .ok()?;
    let plain = strip_suffix(&last, ".gz")
        .or_else(|| strip_suffix(&last, ".bz2"))
        .unwrap_or(&last);
    let is_nzb = strip_suffix(plain, ".nzb").is_some_and(|stem| !stem.is_empty());
    is_nzb.then(|| last.into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn link_local_and_metadata_addresses_are_denied() {
        let denied = |s: &str| denied(s.parse().expect("valid address literal"));
        assert!(denied("169.254.169.254"));
        assert!(denied("::ffff:169.254.169.254"));
        assert!(denied("fe80::1"));
        assert!(denied("febf::1"));
        assert!(denied("fd00:ec2::254"));
        assert!(!denied("127.0.0.1"));
        assert!(!denied("192.168.1.10"));
        assert!(!denied("::1"));
        assert!(!denied("fd00::254"));
    }

    #[test]
    fn names_come_from_the_header_or_an_nzb_path() {
        assert_eq!(
            disposition_name(r#"attachment; filename="a b.nzb""#).as_deref(),
            Some("a b.nzb")
        );
        assert_eq!(
            disposition_name("attachment; filename=x; filename*=UTF-8''a%20b.nzb").as_deref(),
            Some("a b.nzb")
        );
        let url = |s: &str| Url::parse(s).expect("valid url literal");
        assert_eq!(
            path_name(&url("http://h/get/a%20b.nzb?apikey=k")).as_deref(),
            Some("a b.nzb")
        );
        assert_eq!(path_name(&url("http://h/api?t=get&id=abc")), None);
        assert_eq!(
            path_name(&url("http://h/a.NZB.GZ")).as_deref(),
            Some("a.NZB.GZ")
        );
        assert_eq!(path_name(&url("http://h/.nzb")), None);
        assert_eq!(path_name(&url("http://h/a.gz")), None);
    }

    #[test]
    fn names_are_ranked_and_left_raw() {
        let url = |s: &str| Url::parse(s).expect("valid url literal");
        let mut headers = HeaderMap::new();
        headers.insert(
            CONTENT_DISPOSITION,
            r#"attachment; filename="b.nzb.gz""#.parse().expect("valid header"),
        );
        headers.insert(DNZB_NAME, " a ".parse().expect("valid header"));
        assert_eq!(
            names(&headers, &url("http://h/c.nzb.bz2"), &url("http://h/d.nzb")),
            [" a ", "b.nzb.gz", "c.nzb.bz2", "d.nzb"]
        );
        assert_eq!(
            names(
                &HeaderMap::new(),
                &url("http://h/api?n=x.nzb"),
                &url("http://h/1")
            ),
            Vec::<String>::new()
        );
        headers.insert(DNZB_NAME, " ".parse().expect("valid header"));
        assert_eq!(
            names(&headers, &url("http://h/1"), &url("http://h/1")),
            ["b.nzb.gz"]
        );
    }

    #[tokio::test]
    async fn marked_urls_withhold_even_header_names_across_redirects() {
        use axum::{Router, response::Redirect, routing::get};

        let indexer = Router::new()
            .route(
                "/start",
                get(|| async { Redirect::to("%7B%7Bplaceholder-prefix/../next") }),
            )
            .route("/next", get(|| async { Redirect::to("/job.nzb") }))
            .route(
                "/job.nzb",
                get(|| async { ([(DNZB_NAME, "header")], "data") }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, indexer).await });

        let fetcher = Fetcher::new().unwrap();
        for (path, source) in [
            (
                "/job.nzb?password=placeholder-query",
                SubmissionName::Original,
            ),
            (
                "/download%20Password%3Dplaceholder-prefix/../job.nzb",
                SubmissionName::Unverified,
            ),
            ("/start", SubmissionName::Unverified),
        ] {
            let fetched = fetcher
                .fetch(&format!("{base}{path}"), NzbUserAgent::default())
                .await
                .unwrap();
            assert_eq!(fetched.names[0], "header");
            assert_eq!(fetched.name_source, source, "{path}");
        }
    }

    #[test]
    fn header_text_falls_back_to_latin1() {
        let latin1 = HeaderValue::from_bytes(b"caf\xe9").expect("obs-text is a valid header byte");
        assert_eq!(header_text(&latin1), "caf\u{e9}");
        let utf8 = HeaderValue::from_bytes("caf\u{e9}".as_bytes()).expect("valid header");
        assert_eq!(header_text(&utf8), "caf\u{e9}");
    }
}

#[cfg(test)]
mod proptests {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        #[test]
        fn disposition_name_never_returns_empty(
            raw in prop_oneof![
                "\\PC{0,128}",
                (
                    prop_oneof![Just("filename"), Just("filename*"), Just("FILENAME*")],
                    "\\PC{0,64}",
                )
                    .prop_map(|(k, v)| format!("attachment; {k}={v}")),
            ]
        ) {
            if let Some(name) = disposition_name(&raw) {
                prop_assert!(!name.is_empty());
            }
        }

        #[test]
        fn path_name_only_accepts_non_empty_nzb_stems(
            segment in "[a-zA-Z0-9._%+-]{0,64}(.nzb|.NZB|.nzb.gz|.nzb.bz2|.txt)?",
        ) {
            if let Ok(url) = Url::parse(&format!("https://example.invalid/downloads/{segment}"))
                && let Some(name) = path_name(&url)
            {
                let plain = strip_suffix(&name, ".gz")
                    .or_else(|| strip_suffix(&name, ".bz2"))
                    .unwrap_or(&name);
                let stem = strip_suffix(plain, ".nzb");
                prop_assert!(stem.is_some_and(|s| !s.is_empty()));
            }
        }
    }
}
