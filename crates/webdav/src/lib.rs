//! `WebDAV` over the virtual tree, plus `/view/<path>` downloads keyed by query string.
//!
//! At `/nzbs/<category>/<file>`, `PUT` queues an NZB and `DELETE` drops a queued one.
//! Links under `/completed-symlinks` appear as `<name>.rclonelink` files whose body is
//! the link target. Deleting a link hides it. Authenticated clients can also delete
//! eligible downloads under `/content` when file manager deletes are enabled.

mod body;
mod decypharr;
pub use decypharr::DecypharrStreams;

use std::fmt::Write as _;
use std::future::Future as _;
use std::io::SeekFrom;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, PoisonError, RwLock, RwLockReadGuard};
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::{ConnectInfo, Query, Request, State};
use axum::http::{Extensions, HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use futures_util::{Stream, stream};
use hmac::{Hmac, KeyInit as _, Mac as _};
use infinidysk_queue::{Queue, Submission, service};
use infinidysk_vfs::{Delivery, Kind, Node, Origin, Removal, Vfs};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};
use quick_xml::escape::escape;
use serde::Deserialize;
use sha2::{Digest as _, Sha256};
use tokio::io::AsyncSeekExt;

pub use ipnet::IpNet;

const LINK_SUFFIX: &str = ".rclonelink";
const LINKS: &str = "/completed-symlinks";
/// Largest body accepted by `PUT`; the NZB inside is capped by the parser.
const MAX_NZB: usize = infinidysk_queue::nzb::MAX_UPLOAD;
/// Bytes per body chunk streamed to the client.
const CHUNK: usize = 256 * 1024;
const ALLOW: &str = "OPTIONS, GET, HEAD, PROPFIND, PUT, DELETE";
/// Longer `X-Forwarded-For` headers are ignored as malformed.
const MAX_FORWARDED_BYTES: usize = 4096;
const MAX_FORWARDED_HOPS: usize = 32;
/// Characters of a user agent kept in read history.
const MAX_USER_AGENT: usize = 200;
/// Unreserved characters (RFC 3986) and `/` stay literal in hrefs.
const PATH: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

pub enum Auth {
    /// HTTP Basic with these credentials.
    Basic {
        user: String,
        password: String,
    },
    Disabled,
}

pub struct WebDav {
    pub vfs: Arc<Vfs>,
    pub queue: Arc<Queue>,
    /// Swapped when settings change.
    pub access: RwLock<Access>,
}

/// High bit set on an altmount compatibility use counter while retirement is committing
/// or finished; hit admission refuses when set so no request can slip past retirement.
pub const ALTMOUNT_RETIRED_BIT: u64 = 1 << 63;

/// Flagged compatibility access for altmount's `/api/files/stream` STRM URLs.
/// Holds lowercase SHA-256 hex verifiers of altmount's `download_key`
/// (`sha256(sha256(api_key))`) so the stored row cannot be replayed directly, and
/// counts each served request so the route can retire once unused.
#[derive(Clone, Debug)]
pub struct AltmountStrm {
    pub decypharr: Option<Arc<DecypharrStreams>>,
    pub key_hashes: Vec<String>,
    pub uses: Arc<AtomicU64>,
}

pub struct Access {
    pub auth: Auth,
    /// `downloadKey` that `/view` requires; `/view` refuses everything when `None`.
    pub download_key: Option<String>,
    /// Key of [`sign_view`] tokens, which `/view` also accepts for their one path.
    pub link_key: Option<String>,
    /// Key of STRM URLs, which `/view/.ids/…` accepts per item ([`strm_key`]).
    pub strm_key: Option<String>,
    /// Keys `strm_key` replaced, still accepted during their grace period, counting uses.
    pub previous_strm: Vec<(String, Arc<AtomicU64>)>,
    /// Also accept C#'s earlier STRM key form, counting each use.
    pub legacy_strm: Option<Arc<AtomicU64>>,
    /// Also serve altmount's `/api/files/stream` STRM URLs, counting each use.
    pub altmount_strm: Option<AltmountStrm>,
    /// Peers whose `X-Forwarded-For` names the client in read history.
    pub trusted_proxies: Vec<IpNet>,
}

/// A trusted proxy entry: a CIDR range or a single address.
pub fn parse_proxy(entry: &str) -> Option<IpNet> {
    let entry = entry.trim();
    entry
        .parse::<IpNet>()
        .map(|net| net.trunc())
        .ok()
        .or_else(|| entry.parse::<IpAddr>().ok().map(IpNet::from))
}

/// A `token` for `/view/<path>` alone, valid until `expires` (Unix seconds).
pub fn sign_view(key: &str, path: &str, expires: u64) -> String {
    let mac = view_mac(key, path, expires).finalize().into_bytes();
    format!("{expires}.{}", URL_SAFE_NO_PAD.encode(mac))
}

fn verify_view(key: &str, path: &str, token: &str, now: u64) -> bool {
    let Some((expires, mac)) = token.split_once('.') else {
        return false;
    };
    let (Ok(expires), Ok(mac)) = (expires.parse::<u64>(), URL_SAFE_NO_PAD.decode(mac)) else {
        return false;
    };
    now < expires && view_mac(key, path, expires).verify_slice(&mac).is_ok()
}

fn view_mac(key: &str, path: &str, expires: u64) -> Hmac<Sha256> {
    #[allow(clippy::expect_used)] // HMAC takes keys of any length.
    let mut mac =
        Hmac::<Sha256>::new_from_slice(key.as_bytes()).expect("HMAC accepts keys of any length");
    mac.update(format!("view\0{expires}\0{}", normalize(path)).as_bytes());
    mac
}

/// The `downloadKey` of a STRM URL for `path` (`.ids/…`, no leading slash):
/// `hex(HMAC-SHA256(key, path))`, as C# wrote it.
pub fn strm_key(key: &str, path: &str) -> String {
    #[allow(clippy::expect_used)] // HMAC takes keys of any length.
    let mut mac =
        Hmac::<Sha256>::new_from_slice(key.as_bytes()).expect("HMAC accepts keys of any length");
    mac.update(path.as_bytes());
    hex(&mac.finalize().into_bytes())
}

/// C#'s earlier STRM key form: `hex(SHA-256(path + "_" + key))`.
pub fn legacy_strm_key(key: &str, path: &str) -> String {
    hex(&Sha256::digest(format!("{path}_{key}")))
}

fn hex(bytes: &[u8]) -> String {
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut s, b| {
            let _ = write!(s, "{b:02x}");
            s
        })
}

/// When a refused request last logged C#'s retired STRM key form, Unix seconds.
static LEGACY_WARNED: AtomicU64 = AtomicU64::new(0);

/// Whether `got` is the STRM key of `path` (`/.ids/…`).
fn strm_allowed(access: &Access, path: &str, got: &str) -> bool {
    let (Some(path), Some(key)) = (
        path.strip_prefix('/').filter(|p| p.starts_with(".ids/")),
        &access.strm_key,
    ) else {
        return false;
    };
    if same(strm_key(key, path).as_bytes(), got.as_bytes()) {
        return true;
    }
    if let Some((_, uses)) = access
        .previous_strm
        .iter()
        .find(|(old, _)| same(strm_key(old, path).as_bytes(), got.as_bytes()))
    {
        uses.fetch_add(1, Ordering::Relaxed);
        return true;
    }
    let legacy = std::iter::once(key)
        .chain(access.previous_strm.iter().map(|(old, _)| old))
        .any(|k| same(legacy_strm_key(k, path).as_bytes(), got.as_bytes()));
    if !legacy {
        return false;
    }
    if let Some(uses) = &access.legacy_strm {
        uses.fetch_add(1, Ordering::Relaxed);
        return true;
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let last = LEGACY_WARNED.load(Ordering::Relaxed);
    if now >= last + 3600
        && LEGACY_WARNED
            .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
    {
        tracing::warn!(
            reason = "STRM link in a pre-migration format; rescan the media server library",
            "refused a STRM playback link"
        );
    }
    false
}

/// Lock-free shutdown signal for `WebDAV`, `/view` and legacy STRM playback streams.
///
/// Hot-path checks read a single atomic boolean with no mutex contention; pending opens,
/// seeks, fence waits and chunk reads wake asynchronously via [`tokio::sync::Notify`].
#[derive(Clone, Default)]
pub struct Shutdown {
    stopped: Arc<AtomicBool>,
    notify: Arc<tokio::sync::Notify>,
}

impl Shutdown {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Marks shutdown active and wakes every pending open, read or stream wait.
    pub fn trigger(&self) {
        self.stopped.store(true, Ordering::Release);
        self.notify.notify_waiters();
    }

    /// Whether shutdown has been triggered (single atomic load, no lock).
    #[must_use]
    pub fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }

    /// Resolves once [`trigger`](Self::trigger) has been called.
    pub async fn wait(&self) {
        if self.is_stopped() {
            return;
        }
        let notified = self.notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if self.is_stopped() {
            return;
        }
        notified.await;
    }
}

/// Response extension set on a `GET` whose body streams a tracked playback read (an item
/// file under `/content`, `/.ids` or an imported legacy path). Layers use it to tell playback
/// apart from small fixed bodies such as a queued NZB or a shutdown `503`.
#[derive(Clone, Copy, Debug)]
pub struct PlaybackBody;

/// Runs a `GET` path lookup, or gives up with `None` once shutdown starts, so a pending
/// database lookup cannot hold a playback request past the drain. `HEAD` always finishes.
async fn unless_stopped<T>(
    shutdown: &Shutdown,
    head: bool,
    lookup: impl std::future::Future<Output = T>,
) -> Option<T> {
    if head {
        return Some(lookup.await);
    }
    tokio::select! {
        biased;
        () = shutdown.wait() => None,
        found = lookup => Some(found),
    }
}

#[derive(Clone)]
struct RouterState {
    dav: Arc<WebDav>,
    shutdown: Shutdown,
}

impl WebDav {
    fn signed_stream(&self, uri: &Uri) -> Option<(AltmountStrm, ImportedTarget)> {
        if !uri.path().contains("/stream/") {
            return None;
        }
        let strm = self.access().altmount_strm.clone()?;
        let item = strm.decypharr.as_ref()?.resolve(uri)?;
        Some((strm, ImportedTarget::Item(item)))
    }

    fn access(&self) -> RwLockReadGuard<'_, Access> {
        self.access.read().unwrap_or_else(PoisonError::into_inner)
    }
}

pub fn router(state: Arc<WebDav>) -> Router {
    router_with_shutdown(state, Shutdown::new())
}

/// Like [`router`], ending active playback streams and refusing new ones once `shutdown`
/// is triggered.
pub fn router_with_shutdown(state: Arc<WebDav>, shutdown: Shutdown) -> Router {
    Router::new()
        .route("/view/{*path}", axum::routing::get(view).head(view))
        .route(
            "/api/files/stream",
            axum::routing::get(altmount_stream).head(altmount_stream),
        )
        .fallback(dav)
        .with_state(RouterState {
            dav: state,
            shutdown,
        })
}

#[derive(Deserialize)]
struct ViewQuery {
    #[serde(rename = "downloadKey")]
    download_key: Option<String>,
    /// From [`sign_view`].
    token: Option<String>,
    /// Tags the read so a player can find its own session.
    player: Option<String>,
}

async fn view(
    State(state): State<RouterState>,
    Query(query): Query<ViewQuery>,
    method: Method,
    headers: HeaderMap,
    extensions: Extensions,
    uri: Uri,
) -> Response {
    let dav = &state.dav;
    if let Some((strm, target)) = dav.signed_stream(&uri) {
        return serve_imported(state, method, &headers, &extensions, strm, target).await;
    }
    let Some(path) = decode(uri.path()) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let path = path.trim_prefix("/view");
    let allowed = {
        let access = dav.access();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        matches!(
            (&access.download_key, &query.download_key),
            (Some(want), Some(got)) if same(want.as_bytes(), got.as_bytes())
        ) || matches!(
            (&access.link_key, &query.token),
            (Some(key), Some(token)) if verify_view(key, path, token, now)
        ) || query
            .download_key
            .as_deref()
            .is_some_and(|got| strm_allowed(&access, path, got))
    };
    if !allowed {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let player = query
        .player
        .filter(|p| p.len() <= 64 && p.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'));
    let client = client(&headers, peer(&extensions), &dav.access().trusted_proxies);
    let head = method == Method::HEAD;
    let Some(resolved) = unless_stopped(&state.shutdown, head, resolve(&dav.vfs, path)).await
    else {
        return shutting_down_response();
    };
    match resolved {
        Ok(Some(node)) => {
            get(
                &dav.vfs,
                &node,
                &headers,
                head,
                player,
                client,
                &state.shutdown,
            )
            .await
        }
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Err(error) => failed(&error),
    }
}

/// SHA-256 hex verifier stored for an altmount STRM `download_key`
/// (`sha256(download_key) = sha256(sha256(api_key))`).
#[must_use]
pub fn altmount_download_key_verifier(download_key: &str) -> String {
    hex(&Sha256::digest(download_key.as_bytes()))
}

/// Whether `download_key` matches any stored altmount STRM verifier in constant time.
#[must_use]
pub fn verify_altmount_download_key(key_hashes: &[String], download_key: &str) -> bool {
    let hashed = altmount_download_key_verifier(download_key);
    key_hashes.iter().fold(false, |ok, want| {
        ok | same(want.as_bytes(), hashed.as_bytes())
    })
}

/// Serves altmount's `/api/files/stream?path=<path>&download_key=<sha256>` STRM URLs
/// while `upgrade.altmount_strm` is active; returns 404 when the flag is off.
async fn altmount_stream(
    State(state): State<RouterState>,
    method: Method,
    headers: HeaderMap,
    extensions: Extensions,
    uri: Uri,
) -> Response {
    let dav = &state.dav;
    let Some(strm) = dav.access().altmount_strm.clone() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if strm.decypharr.is_some() {
        return StatusCode::NOT_FOUND.into_response();
    }
    let params = parse_altmount_stream_query(uri.query().unwrap_or(""));
    let allowed = params
        .download_key
        .as_deref()
        .is_some_and(|got| verify_altmount_download_key(&strm.key_hashes, got));
    if !allowed {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    if params.paths.is_empty() {
        return StatusCode::BAD_REQUEST.into_response();
    }
    serve_imported(
        state,
        method,
        &headers,
        &extensions,
        strm,
        ImportedTarget::Paths(params.paths),
    )
    .await
}

enum ImportedTarget {
    Paths(Vec<String>),
    Item(infinidysk_core::ItemId),
}

async fn serve_imported(
    state: RouterState,
    method: Method,
    headers: &HeaderMap,
    extensions: &Extensions,
    strm: AltmountStrm,
    target: ImportedTarget,
) -> Response {
    let dav = &state.dav;
    let head = method == Method::HEAD;
    let lookup = async {
        match target {
            ImportedTarget::Item(item) => resolve(&dav.vfs, &format!("/{}", item.ids_path())).await,
            ImportedTarget::Paths(paths) => {
                for candidate in &paths {
                    if let Some(node) = dav.vfs.lookup_legacy_stream(candidate).await? {
                        return Ok(Some(node));
                    }
                }
                Ok(None)
            }
        }
    };
    let Some(resolved) = unless_stopped(&state.shutdown, head, lookup).await else {
        return shutting_down_response();
    };
    let node = match resolved {
        Ok(Some(node)) => node,
        Ok(None) => return StatusCode::NOT_FOUND.into_response(),
        Err(error) => return failed(&error),
    };
    let admitted = strm
        .uses
        .try_update(Ordering::AcqRel, Ordering::Acquire, |v| {
            (v & ALTMOUNT_RETIRED_BIT == 0 && v < ALTMOUNT_RETIRED_BIT - 1).then_some(v + 1)
        })
        .is_ok();
    if !admitted {
        return StatusCode::NOT_FOUND.into_response();
    }
    let client = client(headers, peer(extensions), &dav.access().trusted_proxies);
    get(
        &dav.vfs,
        &node,
        headers,
        head,
        None,
        client,
        &state.shutdown,
    )
    .await
}

/// Parsed query parameters from an altmount `/api/files/stream` STRM URL.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AltmountStreamQuery {
    pub download_key: Option<String>,
    /// Candidate decoded `path` values in preference order: full literal percent-decoded
    /// path first (preserving `+` and `&` from altmount's `ReplaceAll(" ", "%20")` writer),
    /// then form-decoded (`+` -> `' '`), then `&`-split fallbacks for extra query params.
    pub paths: Vec<String>,
}

/// Parses the query string of an altmount `/api/files/stream` URL.
#[must_use]
pub fn parse_altmount_stream_query(query: &str) -> AltmountStreamQuery {
    let mut paths = Vec::new();
    let push_path = |out: &mut Vec<String>, candidate: String| {
        if !candidate.trim_matches('/').is_empty() && !out.contains(&candidate) {
            out.push(candidate);
        }
    };
    let mut download_key = None;
    let (before_path, after_path) = if let Some(rest) = query.strip_prefix("path=") {
        ("", Some(rest))
    } else if let Some((before, rest)) = query.split_once("&path=") {
        (before, Some(rest))
    } else {
        (query, None)
    };
    // First look for `download_key` outside `path=` (before `&path=`, if present).
    for pair in before_path.split('&') {
        if let Some(("download_key", value)) = pair.split_once('=') {
            download_key = decode_form(value);
        }
    }
    if let Some(after_path) = after_path {
        // When `download_key` was not before `path=`, extract the terminal `&download_key=`
        // after `path=` so a filename containing `&download_key=` stays part of the path.
        let raw_slice = if download_key.is_none()
            && let Some((prefix, after_dk)) = after_path.rsplit_once("&download_key=")
        {
            let key_raw = after_dk.split('&').next().unwrap_or("");
            download_key = decode_form(key_raw);
            prefix
        } else {
            after_path
        };
        if let Some(raw) = decode(raw_slice) {
            push_path(&mut paths, raw);
        }
        if let Some(form) = decode_form(raw_slice) {
            push_path(&mut paths, form);
        }
        // Fallback if extra unrelated query parameters follow `path=` (e.g. `&foo=bar`).
        if let Some((first_seg, _)) = raw_slice.split_once('&') {
            if let Some(raw) = decode(first_seg) {
                push_path(&mut paths, raw);
            }
            if let Some(form) = decode_form(first_seg) {
                push_path(&mut paths, form);
            }
        }
    }
    AltmountStreamQuery {
        download_key,
        paths,
    }
}

fn decode_form(value: &str) -> Option<String> {
    if value.contains('+') {
        decode(&value.replace('+', " "))
    } else {
        decode(value)
    }
}

async fn dav(State(state): State<RouterState>, request: Request) -> Response {
    let dav = &state.dav;
    if matches!(*request.method(), Method::GET | Method::HEAD)
        && let Some((strm, target)) = dav.signed_stream(request.uri())
    {
        return serve_imported(
            state,
            request.method().clone(),
            request.headers(),
            request.extensions(),
            strm,
            target,
        )
        .await;
    }
    if !authorized(&dav.access().auth, request.headers()) {
        return (
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, "Basic realm=\"infinidysk\"")],
        )
            .into_response();
    }
    let Some(path) = decode(request.uri().path()) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let path = normalize(&path);
    let method = request.method().clone();
    let result = match method.as_str() {
        "OPTIONS" => Ok(([
            (HeaderName::from_static("dav"), "1"),
            (header::ALLOW, ALLOW),
            (HeaderName::from_static("ms-author-via"), "DAV"),
        ],)
            .into_response()),
        "PROPFIND" => propfind(dav, &path, request.headers()).await,
        "GET" | "HEAD" => {
            let head = method == Method::HEAD;
            let headers = request.headers();
            let peer = peer(request.extensions());
            let client = client(headers, peer, &dav.access().trusted_proxies);
            let Some(resolved) =
                unless_stopped(&state.shutdown, head, resolve(&dav.vfs, &path)).await
            else {
                return shutting_down_response();
            };
            match resolved {
                Ok(Some(node)) => Ok(get(
                    &dav.vfs,
                    &node,
                    headers,
                    head,
                    None,
                    client,
                    &state.shutdown,
                )
                .await),
                Ok(None) => Ok(StatusCode::NOT_FOUND.into_response()),
                Err(error) => Err(error),
            }
        }
        "PUT" => put(&dav.queue, &path, request.into_body()).await,
        "DELETE" => {
            let client = client(
                request.headers(),
                peer(request.extensions()),
                &dav.access().trusted_proxies,
            );
            delete(dav, &path, &client).await
        }
        "MKCOL" => match resolve(&dav.vfs, &path).await {
            Ok(Some(_)) => Ok(StatusCode::METHOD_NOT_ALLOWED.into_response()),
            Ok(None) => Ok(StatusCode::FORBIDDEN.into_response()),
            Err(error) => Err(error),
        },
        _ => Ok(StatusCode::FORBIDDEN.into_response()),
    };
    result.unwrap_or_else(|error| failed(&error))
}

fn peer(extensions: &Extensions) -> Option<IpAddr> {
    extensions
        .get::<ConnectInfo<SocketAddr>>()
        .map(|info| info.0.ip())
}

/// Who a read is for in read history: the user agent and the peer address, or the
/// forwarded client when the peer is a trusted proxy.
fn client(headers: &HeaderMap, peer: Option<IpAddr>, trusted: &[IpNet]) -> String {
    let agent: String = headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(MAX_USER_AGENT)
        .collect();
    let address = peer.map(|peer| {
        let peer = peer.to_canonical();
        match forwarded(headers, peer, trusted) {
            Some(client) => format!("{client} via {peer}"),
            None => peer.to_string(),
        }
    });
    match address {
        Some(address) if agent.is_empty() => address,
        Some(address) => format!("{agent} · {address}"),
        None => agent,
    }
}

/// The client's address, or `None` when it cannot be trusted: an untrusted peer sent
/// proxy headers, or a trusted proxy sent them without a valid `X-Forwarded-For`.
pub fn client_ip(headers: &HeaderMap, peer: IpAddr, trusted: &[IpNet]) -> Option<IpAddr> {
    let peer = peer.to_canonical();
    let proxied = ["x-forwarded-for", "forwarded", "x-real-ip"]
        .iter()
        .any(|h| headers.contains_key(*h));
    if !proxied {
        return Some(peer);
    }
    if trusted.iter().any(|net| net.contains(&peer)) {
        return forwarded(headers, peer, trusted);
    }
    None
}

/// The client a trusted `peer` forwarded for: the rightmost `X-Forwarded-For` hop that is
/// not itself a trusted proxy. `None` when the peer is untrusted or the header is missing
/// or malformed.
fn forwarded(headers: &HeaderMap, peer: IpAddr, trusted: &[IpNet]) -> Option<IpAddr> {
    let is_trusted = |ip: &IpAddr| trusted.iter().any(|net| net.contains(ip));
    if !is_trusted(&peer) {
        return None;
    }
    let mut hops = Vec::new();
    let mut bytes = 0;
    for value in &headers.get_all("x-forwarded-for") {
        let value = value.to_str().ok()?;
        bytes += value.len();
        if bytes > MAX_FORWARDED_BYTES {
            return None;
        }
        for hop in value.split(',') {
            hops.push(hop.trim().parse::<IpAddr>().ok()?.to_canonical());
            if hops.len() > MAX_FORWARDED_HOPS {
                return None;
            }
        }
    }
    let mut client = None;
    for hop in hops.into_iter().rev() {
        client = Some(hop);
        if !is_trusted(&hop) {
            break;
        }
    }
    client
}

fn shutting_down_response() -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        [(header::RETRY_AFTER, HeaderValue::from_static("5"))],
    )
        .into_response()
}

fn failed(error: &infinidysk_vfs::Error) -> Response {
    if matches!(error, infinidysk_vfs::Error::ShuttingDown) {
        return shutting_down_response();
    }
    if error.is_account_suspended() {
        // The account's status says so once, for all of its files.
        tracing::debug!(reason = %error, "webdav request refused");
    } else {
        tracing::warn!(reason = %error, "webdav request failed");
    }
    if matches!(error, infinidysk_vfs::Error::Hosted(_)) {
        return hosted_unavailable(error);
    }
    StatusCode::INTERNAL_SERVER_ERROR.into_response()
}

/// A hosted file that cannot be served now. The file stays, so this is never a 404. The
/// body says why, which the player of the UI shows. A time is named only when asking again
/// then can help.
fn hosted_unavailable(error: &infinidysk_vfs::Error) -> Response {
    let mut response = (StatusCode::SERVICE_UNAVAILABLE, error.to_string()).into_response();
    if let Some(after) = error.retry_after() {
        // Whole seconds, and never too early.
        let seconds = (after.as_secs() + u64::from(after.subsec_nanos() > 0)).max(1);
        let headers = response.headers_mut();
        headers.insert(header::RETRY_AFTER, HeaderValue::from(seconds));
    }
    response
}

/// Whether `headers` carry the credentials `auth` asks for.
pub fn authorized(auth: &Auth, headers: &HeaderMap) -> bool {
    let Auth::Basic { user, password } = auth else {
        return true;
    };
    let Some(encoded) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split_once(' '))
        .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("basic"))
        .map(|(_, rest)| rest.trim())
    else {
        return false;
    };
    let Ok(decoded) = STANDARD.decode(encoded) else {
        return false;
    };
    let Some(colon) = decoded.iter().position(|&b| b == b':') else {
        return false;
    };
    // Both compared in full so timing does not reveal which one was wrong.
    let user_ok = same(&decoded[..colon], user.as_bytes());
    let password_ok = same(&decoded[colon + 1..], password.as_bytes());
    user_ok & password_ok
}

/// Constant-time for equal lengths.
fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn decode(path: &str) -> Option<String> {
    percent_decode_str(path)
        .decode_utf8()
        .ok()
        .map(std::borrow::Cow::into_owned)
}

/// `/a/b` without empty components; `/` for the root.
fn normalize(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for part in path.split('/').filter(|p| !p.is_empty()) {
        out.push('/');
        out.push_str(part);
    }
    if out.is_empty() {
        out.push('/');
    }
    out
}

/// The node at a `WebDAV` path, where links carry [`LINK_SUFFIX`].
async fn resolve(vfs: &Vfs, path: &str) -> Result<Option<Node>, infinidysk_vfs::Error> {
    let path = normalize(path);
    if path.starts_with(LINKS)
        && let Some(stripped) = path.strip_suffix(LINK_SUFFIX)
        && let Some(node @ Node::Link { .. }) = vfs.lookup(stripped).await?
    {
        return Ok(Some(node));
    }
    Ok(vfs
        .lookup(&path)
        .await?
        .filter(|n| !matches!(n, Node::Link { .. })))
}

fn display_name(node: &Node) -> String {
    match node {
        Node::Link { .. } => format!("{}{LINK_SUFFIX}", node.name()),
        _ => node.name(),
    }
}

async fn propfind(
    dav: &WebDav,
    path: &str,
    headers: &HeaderMap,
) -> Result<Response, infinidysk_vfs::Error> {
    let vfs = &dav.vfs;
    // RFC 4918 depth tokens match without regard to case.
    let depth = match headers.get("depth").map(HeaderValue::as_bytes) {
        Some(b"0") => Depth::Zero,
        // Missing means infinity (RFC 4918), but clients that omit it expect a listing.
        Some(b"1") | None => Depth::One,
        Some(v) if v.eq_ignore_ascii_case(b"infinity") => Depth::Infinity,
        Some(_) => return Ok(finite_depth_required()),
    };
    // Infinity lists one download folder, `/content/<category>/<job>`, and nothing wider.
    if depth == Depth::Infinity && !(path.starts_with("/content/") && path.split('/').count() == 4)
    {
        return Ok(finite_depth_required());
    }
    let Some(node) = resolve(vfs, path).await? else {
        return Ok(StatusCode::NOT_FOUND.into_response());
    };
    if depth == Depth::Infinity {
        // A download folder keeps its job after the history row is pruned or cleared.
        let download = match &node {
            Node::Item(item) if node.kind() == Kind::Dir => {
                dav.queue.db().job_at(&item.path).await?.is_some()
            }
            _ => false,
        };
        if !download {
            return Ok(finite_depth_required());
        }
    }
    let recursive = depth == Depth::Infinity;
    let children = depth != Depth::Zero;
    let mut xml = String::from(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<D:multistatus xmlns:D=\"DAV:\">",
    );
    let href = encode(path);
    response(&mut xml, &href, &node);
    if children {
        let mut pending = vec![(href, node)];
        while let Some((base, parent)) = pending.pop() {
            let base = base.trim_end_matches('/');
            for child in vfs.list(&parent).await? {
                let name = display_name(&child);
                let href = format!("{base}/{}", utf8_percent_encode(&name, PATH));
                response(&mut xml, &href, &child);
                if recursive && child.kind() == Kind::Dir {
                    pending.push((href, child));
                }
            }
        }
    }
    xml.push_str("</D:multistatus>");
    Ok((
        StatusCode::MULTI_STATUS,
        [(header::CONTENT_TYPE, "application/xml; charset=utf-8")],
        xml,
    )
        .into_response())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Depth {
    Zero,
    One,
    Infinity,
}

fn finite_depth_required() -> Response {
    (
        StatusCode::FORBIDDEN,
        [(header::CONTENT_TYPE, "application/xml; charset=utf-8")],
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
         <D:error xmlns:D=\"DAV:\"><D:propfind-finite-depth/></D:error>",
    )
        .into_response()
}

fn encode(path: &str) -> String {
    if path == "/" {
        return "/".to_owned();
    }
    let mut out = String::with_capacity(path.len());
    for part in path.split('/').filter(|p| !p.is_empty()) {
        out.push('/');
        out.extend(utf8_percent_encode(part, PATH));
    }
    out
}

fn response(xml: &mut String, href: &str, node: &Node) {
    let name = display_name(node);
    let modified = http_date(node.modified());
    let _ = write!(
        xml,
        "<D:response><D:href>{}</D:href><D:propstat><D:prop>\
         <D:displayname>{}</D:displayname><D:getlastmodified>{modified}</D:getlastmodified>",
        escape(href),
        escape(&name),
    );
    if node.kind() == Kind::Dir {
        xml.push_str(
            "<D:resourcetype><D:collection/></D:resourcetype>\
             <D:getcontentlength>0</D:getcontentlength><D:iscollection>1</D:iscollection>",
        );
    } else {
        let _ = write!(
            xml,
            "<D:resourcetype/><D:getcontentlength>{}</D:getcontentlength>\
             <D:getcontenttype>{}</D:getcontenttype><D:iscollection>0</D:iscollection>",
            node.size(),
            content_type(&name),
        );
    }
    xml.push_str("</D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response>");
}

fn http_date(ms: i64) -> String {
    let at = UNIX_EPOCH + Duration::from_millis(u64::try_from(ms).unwrap_or(0));
    httpdate::fmt_http_date(at)
}

/// One satisfiable `bytes` range as `start..end`; `Err` when unsatisfiable. Anything
/// else (missing, malformed, several ranges) serves the whole file.
///
/// # Errors
///
/// The range starts at or past the end of the file.
#[allow(
    clippy::result_unit_err,
    reason = "the only error is 416, which needs no detail"
)]
pub fn range(headers: &HeaderMap, size: u64) -> Result<Option<(u64, u64)>, ()> {
    let Some(spec) = headers
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().strip_prefix("bytes="))
        .filter(|v| !v.contains(','))
    else {
        return Ok(None);
    };
    let Some((first, last)) = spec.trim().split_once('-') else {
        return Ok(None);
    };
    let (first, last) = (first.trim(), last.trim());
    let parsed = if first.is_empty() {
        let Ok(suffix) = last.parse::<u64>() else {
            return Ok(None);
        };
        if suffix == 0 || size == 0 {
            return Err(());
        }
        (size.saturating_sub(suffix), size)
    } else {
        let Ok(start) = first.parse::<u64>() else {
            return Ok(None);
        };
        let end = if last.is_empty() {
            size
        } else {
            match last.parse::<u64>() {
                Ok(last) if last >= start => last.saturating_add(1).min(size),
                _ => return Ok(None),
            }
        };
        if start >= size {
            return Err(());
        }
        (start, end)
    };
    Ok(Some(parsed))
}

/// Wraps a streaming response body so shutdown interrupts it promptly without rebuilding
/// a cancellation future on every chunk.
struct ShutdownStream<S> {
    inner: Option<Pin<Box<S>>>,
    shutdown: Shutdown,
    /// Armed lazily on the first `Poll::Pending` chunk and reused for the stream lifetime.
    wait: Option<Pin<Box<tokio::sync::futures::OwnedNotified>>>,
}

impl<S> ShutdownStream<S> {
    fn new(stream: S, shutdown: Shutdown) -> Self {
        Self {
            inner: Some(Box::pin(stream)),
            shutdown,
            wait: None,
        }
    }

    fn abort(&mut self) -> Poll<Option<std::io::Result<bytes::Bytes>>> {
        // Release the reader, session guard, read lease and read-ahead budget immediately,
        // even before hyper drops the Body.
        self.inner = None;
        self.wait = None;
        Poll::Ready(Some(Err(std::io::Error::new(
            std::io::ErrorKind::ConnectionAborted,
            "server shutting down",
        ))))
    }
}

impl<S> Stream for ShutdownStream<S>
where
    S: Stream<Item = std::io::Result<bytes::Bytes>>,
{
    type Item = std::io::Result<bytes::Bytes>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        let Some(inner) = this.inner.as_mut() else {
            return Poll::Ready(None);
        };
        if this.shutdown.is_stopped() {
            return this.abort();
        }
        match inner.as_mut().poll_next(cx) {
            Poll::Ready(Some(Ok(data))) => Poll::Ready(Some(Ok(data))),
            Poll::Ready(Some(Err(error))) => {
                if infinidysk_vfs::Error::is_suspended_read(&error) {
                    tracing::debug!(reason = %error, "webdav read refused mid-stream");
                } else {
                    tracing::warn!(reason = %error, "webdav read failed mid-stream");
                }
                this.inner = None;
                this.wait = None;
                Poll::Ready(Some(Err(error)))
            }
            Poll::Ready(None) => {
                this.inner = None;
                this.wait = None;
                Poll::Ready(None)
            }
            Poll::Pending => {
                let wait = this.wait.get_or_insert_with(|| {
                    Box::pin(Arc::clone(&this.shutdown.notify).notified_owned())
                });
                wait.as_mut().enable();
                if this.shutdown.is_stopped() || wait.as_mut().poll(cx).is_ready() {
                    return this.abort();
                }
                Poll::Pending
            }
        }
    }
}

#[allow(clippy::significant_drop_tightening)] // False positive: the reader moves into the body.
async fn get(
    vfs: &Vfs,
    node: &Node,
    headers: &HeaderMap,
    head: bool,
    player: Option<String>,
    client: String,
    shutdown: &Shutdown,
) -> Response {
    if node.kind() == Kind::Dir {
        return (StatusCode::METHOD_NOT_ALLOWED, [(header::ALLOW, ALLOW)]).into_response();
    }
    // Only item files open a tracked read. Other files (a queued NZB, the readme, a
    // completed symlink target) are small memory bodies that keep the normal HTTP drain,
    // so shutdown neither refuses nor ends them.
    let playback = matches!(node, Node::Item(_) | Node::IdFile(_) | Node::LegacyFile(_));
    let never = Shutdown::new();
    let shutdown = if playback { shutdown } else { &never };
    let size = node.size();
    let mut out = HeaderMap::new();
    let name = display_name(node);
    out.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(content_type(&name)),
    );
    out.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    if let Ok(modified) = HeaderValue::try_from(http_date(node.modified())) {
        out.insert(header::LAST_MODIFIED, modified);
    }
    if head {
        out.insert(header::CONTENT_LENGTH, HeaderValue::from(size));
        return (StatusCode::OK, out).into_response();
    }
    let (status, start, end) = match range(headers, size) {
        Ok(None) => (StatusCode::OK, 0, size),
        Ok(Some((start, end))) => {
            if let Ok(value) = HeaderValue::try_from(format!("bytes {start}-{}/{size}", end - 1)) {
                out.insert(header::CONTENT_RANGE, value);
            }
            (StatusCode::PARTIAL_CONTENT, start, end)
        }
        Err(()) => {
            if let Ok(value) = HeaderValue::try_from(format!("bytes */{size}")) {
                out.insert(header::CONTENT_RANGE, value);
            }
            return (StatusCode::RANGE_NOT_SATISFIABLE, out).into_response();
        }
    };
    if shutdown.is_stopped() {
        return shutting_down_response();
    }
    let origin = Origin {
        delivery: Delivery::WebDav,
        client,
        player,
    };
    let mut reader = tokio::select! {
        biased;
        () = shutdown.wait() => return shutting_down_response(),
        opened = vfs.open(node, origin) => match opened {
            Ok(Some(reader)) => reader,
            Ok(None) => return StatusCode::NOT_FOUND.into_response(),
            Err(error) => return failed(&error),
        },
    };
    reader.set_end(end);
    if start > 0 {
        tokio::select! {
            biased;
            () = shutdown.wait() => return shutting_down_response(),
            seeked = reader.seek(SeekFrom::Start(start)) => {
                if let Err(error) = seeked {
                    tracing::warn!(reason = %error, "webdav seek failed");
                    return StatusCode::INTERNAL_SERVER_ERROR.into_response();
                }
            }
        }
    }
    out.insert(header::CONTENT_LENGTH, HeaderValue::from(end - start));
    // The first chunk is read before the status line, so providers that cannot serve it
    // yield a retryable 503 instead of a body cut short. Missing articles never fail
    // here: they are zero-filled and reported to health.
    let fence = match node {
        Node::Item(item) | Node::IdFile(item) | Node::LegacyFile(item) => {
            vfs.coordinated_fence(item)
        }
        _ => None,
    };
    let mut remaining = end - start;
    let first = tokio::select! {
        biased;
        () = shutdown.wait() => return shutting_down_response(),
        chunk = body::chunk(&mut reader, &mut remaining, fence.as_ref()) => match chunk {
            Ok(first) => first,
            Err(error) => {
                if infinidysk_vfs::Error::is_suspended_read(&error) {
                    tracing::debug!(reason = %error, "webdav read refused");
                } else {
                    tracing::warn!(reason = %error, "webdav read failed before the response started");
                }
                return match infinidysk_vfs::Error::of_read(error) {
                    error @ infinidysk_vfs::Error::Hosted(_) => hosted_unavailable(&error),
                    _ => shutting_down_response(),
                };
            }
        },
    };
    let chunks = stream::try_unfold(
        (reader, remaining, fence, first),
        |(mut reader, mut remaining, fence, first)| async move {
            let next = match first {
                Some(data) => Some(data),
                None => body::chunk(&mut reader, &mut remaining, fence.as_ref()).await?,
            };
            Ok::<_, std::io::Error>(next.map(|data| (data, (reader, remaining, fence, None))))
        },
    );
    let body = Body::from_stream(ShutdownStream::new(chunks, shutdown.clone()));
    let mut response = (status, out, body).into_response();
    if playback {
        response.extensions_mut().insert(PlaybackBody);
    }
    response
}

/// `/nzbs/<category>/<file>` as `(category, file)`.
fn nzb_target(path: &str) -> Option<(&str, &str)> {
    let mut parts = path.split('/').filter(|p| !p.is_empty());
    match (parts.next(), parts.next(), parts.next(), parts.next()) {
        (Some("nzbs"), Some(category), Some(file), None) => Some((category, file)),
        _ => None,
    }
}

async fn put(queue: &Queue, path: &str, body: Body) -> Result<Response, infinidysk_vfs::Error> {
    let Some((category, file_name)) = nzb_target(path) else {
        return Ok(StatusCode::FORBIDDEN.into_response());
    };
    let Ok(raw) = to_bytes(body, MAX_NZB).await else {
        return Ok(StatusCode::PAYLOAD_TOO_LARGE.into_response());
    };
    let job = Submission {
        file_name,
        category,
        priority: 0,
        post_processing: 3,
    };
    Ok(match queue.enqueue_owned(&job, Vec::from(raw)).await {
        Ok(_) => StatusCode::CREATED.into_response(),
        Err(error @ (service::Error::Nzb(_) | service::Error::Invalid { .. })) => {
            (StatusCode::BAD_REQUEST, error.to_string()).into_response()
        }
        Err(error) => {
            tracing::warn!(reason = %error, "could not queue an NZB put over webdav");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    })
}

async fn delete(dav: &WebDav, path: &str, client: &str) -> Result<Response, infinidysk_vfs::Error> {
    let (vfs, queue) = (&dav.vfs, &dav.queue);
    if nzb_target(path).is_some() {
        let Some(Node::Nzb(entry)) = vfs.lookup(path).await? else {
            return Ok(StatusCode::NOT_FOUND.into_response());
        };
        return Ok(if queue.remove_job(entry.id).await? {
            StatusCode::NO_CONTENT
        } else {
            StatusCode::NOT_FOUND
        }
        .into_response());
    }
    let Some(node) = resolve(vfs, path).await? else {
        return Ok(StatusCode::NOT_FOUND.into_response());
    };
    if !matches!(node, Node::Item(_)) {
        return Ok(if vfs.delete_link(&node).await {
            StatusCode::NO_CONTENT
        } else {
            StatusCode::FORBIDDEN
        }
        .into_response());
    }
    // Without a login anyone who reaches the port could delete.
    let removal = if matches!(dav.access().auth, Auth::Disabled) {
        Removal::Refused("WebDAV has no login")
    } else {
        vfs.remove(&node, true, Delivery::WebDav, client).await?
    };
    Ok(match removal {
        Removal::Removed => StatusCode::NO_CONTENT.into_response(),
        Removal::NotFound => StatusCode::NOT_FOUND.into_response(),
        Removal::ReadOnly => StatusCode::FORBIDDEN.into_response(),
        Removal::Refused(reason) => {
            tracing::debug!(path, client, reason, "refused a WebDAV delete");
            StatusCode::FORBIDDEN.into_response()
        }
        Removal::NotEmpty => {
            tracing::debug!(
                path,
                client,
                reason = "folder is not empty",
                "refused a WebDAV delete"
            );
            StatusCode::CONFLICT.into_response()
        }
        Removal::NotReady => {
            tracing::debug!(
                path,
                client,
                reason = "which categories the Arrs use is not known yet",
                "refused a WebDAV delete"
            );
            (
                StatusCode::SERVICE_UNAVAILABLE,
                [(header::RETRY_AFTER, "60")],
            )
                .into_response()
        }
        Removal::Busy => {
            tracing::debug!(
                path,
                client,
                reason = "the file is being read",
                "refused a WebDAV delete"
            );
            StatusCode::LOCKED.into_response()
        }
    })
}

/// By extension; unknown types are `application/octet-stream`.
fn content_type(name: &str) -> &'static str {
    let ext = name
        .rsplit_once('.')
        .map_or_default(|(_, ext)| ext.to_ascii_lowercase());
    match ext.as_str() {
        "mkv" => "video/x-matroska",
        "mp4" | "m4v" => "video/mp4",
        "avi" => "video/x-msvideo",
        "mov" => "video/quicktime",
        "wmv" => "video/x-ms-wmv",
        "webm" => "video/webm",
        "ts" | "m2ts" => "video/mp2t",
        "mpg" | "mpeg" => "video/mpeg",
        "mp3" => "audio/mpeg",
        "flac" => "audio/flac",
        "m4a" | "m4b" => "audio/mp4",
        "aac" => "audio/aac",
        "ogg" | "opus" => "audio/ogg",
        "wav" => "audio/wav",
        "srt" => "application/x-subrip",
        "ass" | "ssa" => "text/x-ssa",
        "vtt" => "text/vtt",
        "nfo" | "txt" => "text/plain",
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "nzb" => "application/x-nzb",
        "epub" => "application/epub+zip",
        "pdf" => "application/pdf",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges_follow_rfc_9110() {
        let with = |v: &'static str| {
            let mut h = HeaderMap::new();
            h.insert(header::RANGE, HeaderValue::from_static(v));
            range(&h, 100)
        };
        assert_eq!(range(&HeaderMap::new(), 100), Ok(None));
        assert_eq!(with("bytes=10-19"), Ok(Some((10, 20))));
        assert_eq!(with("bytes=90-"), Ok(Some((90, 100))));
        assert_eq!(with("bytes=95-500"), Ok(Some((95, 100))));
        assert_eq!(with("bytes=-5"), Ok(Some((95, 100))));
        assert_eq!(with("bytes=-500"), Ok(Some((0, 100))));
        assert_eq!(with("bytes=100-"), Err(()));
        assert_eq!(with("bytes=0-1,5-6"), Ok(None), "several ranges");
        assert_eq!(with("items=0-1"), Ok(None));
        assert_eq!(with("bytes=5-1"), Ok(None));
    }

    #[test]
    fn clients_name_the_peer_and_trust_only_configured_proxies() {
        let trusted: Vec<IpNet> = ["10.0.0.0/8", "fd00::1"]
            .iter()
            .filter_map(|p| parse_proxy(p))
            .collect();
        assert_eq!(parse_proxy("10.1.2.3/8"), parse_proxy("10.0.0.0/8"));
        assert_eq!(parse_proxy("nope"), None);
        let ip = |s: &str| Some(s.parse::<IpAddr>().unwrap());
        let label = |agent: &str, forwarded: &[&'static str], peer: Option<IpAddr>| {
            let mut h = HeaderMap::new();
            if !agent.is_empty() {
                h.insert(header::USER_AGENT, HeaderValue::from_str(agent).unwrap());
            }
            for value in forwarded {
                h.append("x-forwarded-for", HeaderValue::from_static(value));
            }
            client(&h, peer, &trusted)
        };
        assert_eq!(label("VLC/3", &[], None), "VLC/3");
        assert_eq!(label("", &[], ip("192.0.2.1")), "192.0.2.1");
        assert_eq!(
            label("VLC/3", &[], ip("::ffff:192.0.2.1")),
            "VLC/3 \u{b7} 192.0.2.1"
        );
        // An untrusted peer cannot claim to forward.
        assert_eq!(label("", &["198.51.100.7"], ip("192.0.2.1")), "192.0.2.1");
        assert_eq!(
            label("", &["198.51.100.7"], ip("10.0.0.2")),
            "198.51.100.7 via 10.0.0.2"
        );
        // The rightmost untrusted hop wins; anything left of it is client-supplied.
        assert_eq!(
            label(
                "",
                &["203.0.113.9, 198.51.100.7", "10.0.0.3"],
                ip("10.0.0.2")
            ),
            "198.51.100.7 via 10.0.0.2"
        );
        assert_eq!(
            label("", &["10.0.0.4, fd00::1"], ip("10.0.0.2")),
            "10.0.0.4 via 10.0.0.2",
            "all hops trusted"
        );
        for bad in ["", "198.51.100.7:80", "unknown, 198.51.100.7"] {
            assert_eq!(label("", &[bad], ip("10.0.0.2")), "10.0.0.2", "{bad:?}");
        }
        let long = "1.1.1.1,".repeat(MAX_FORWARDED_HOPS) + "1.1.1.1";
        let mut h = HeaderMap::new();
        h.insert("x-forwarded-for", HeaderValue::from_str(&long).unwrap());
        assert_eq!(forwarded(&h, "10.0.0.2".parse().unwrap(), &trusted), None);

        let peer: IpAddr = "127.0.0.1".parse().unwrap();
        assert_eq!(client_ip(&HeaderMap::new(), peer, &trusted), Some(peer));
        let mut h = HeaderMap::new();
        h.insert("x-real-ip", HeaderValue::from_static("127.0.0.1"));
        assert_eq!(client_ip(&h, peer, &trusted), None, "untrusted proxy");
        let proxy = "10.0.0.2".parse().unwrap();
        assert_eq!(client_ip(&HeaderMap::new(), proxy, &trusted), Some(proxy));
        assert_eq!(client_ip(&h, proxy, &trusted), None, "no X-Forwarded-For");
        h.insert("x-forwarded-for", HeaderValue::from_static("192.168.1.5"));
        assert_eq!(client_ip(&h, proxy, &trusted), ip("192.168.1.5"));
    }
}

#[cfg(test)]
mod proptests {
    use super::*;
    use proptest::prelude::*;
    use std::net::{Ipv4Addr, Ipv6Addr};

    fn range_header() -> impl Strategy<Value = String> {
        prop_oneof![
            "[ -~]{0,48}",
            (any::<u64>(), any::<u64>()).prop_map(|(a, b)| format!("bytes={a}-{b}")),
            any::<u64>().prop_map(|a| format!("bytes={a}-")),
            any::<u64>().prop_map(|b| format!("bytes=-{b}")),
        ]
    }

    proptest! {
        #[test]
        fn range_results_stay_within_file_bounds(
            spec in range_header(),
            size in any::<u64>(),
        ) {
            let mut headers = HeaderMap::new();
            if let Ok(val) = HeaderValue::from_str(&spec) {
                headers.insert(header::RANGE, val);
            }
            if let Ok(Some((start, end))) = range(&headers, size) {
                prop_assert!(start < end && end <= size);
            }
        }

        #[test]
        fn normalize_is_canonical_and_idempotent(path in "\\PC{0,128}") {
            let norm = normalize(&path);
            prop_assert!(norm.starts_with('/'));
            prop_assert!(!norm.contains("//"));
            if norm.len() > 1 {
                prop_assert!(!norm.ends_with('/'));
            }
            prop_assert_eq!(normalize(&norm), norm);
        }

        #[test]
        fn decode_round_trips_percent_encoded_paths(path in "\\PC{0,96}") {
            let norm = normalize(&path);
            let encoded = encode(&norm);
            prop_assert_eq!(decode(&encoded), Some(norm));
            let _ = decode(&path);
        }

        #[test]
        fn view_tokens_match_normalized_paths_and_expiry(
            key in "\\PC{1,32}",
            path in "[a-zA-Z0-9/_.-]{0,64}",
            expires in any::<u64>(),
            now in any::<u64>(),
            bogus in "\\PC{0,64}",
        ) {
            let token = sign_view(&key, &path, expires);
            prop_assert_eq!(verify_view(&key, &path, &token, now), now < expires);
            prop_assert_eq!(
                verify_view(&key, &format!("//{path}/"), &token, now),
                now < expires
            );
            let _ = verify_view(&key, &path, &bogus, now);
        }

        #[test]
        fn client_ip_rejects_untrusted_proxy_headers(
            octets in any::<[u8; 4]>(),
            header_name in prop_oneof![
                Just("x-forwarded-for"),
                Just("forwarded"),
                Just("x-real-ip"),
            ],
            raw in "[ -~]{0,128}",
        ) {
            let peer = IpAddr::V4(Ipv4Addr::from(octets));
            let mut headers = HeaderMap::new();
            if let Ok(val) = HeaderValue::from_str(&raw) {
                headers.insert(header_name, val);
                prop_assert_eq!(client_ip(&headers, peer, &[]), None);
                let trusted = [IpNet::from(peer)];
                let _ = forwarded(&headers, peer, &trusted);
            }
        }

        #[test]
        fn authorized_round_trips_basic_credentials(
            user in "[^:\\x00-\\x1f]{0,32}",
            password in "[^\\x00-\\x1f]{0,32}",
            raw_header in "[ -~]{0,96}",
            v6 in any::<[u8; 16]>(),
        ) {
            let auth = Auth::Basic {
                user: user.clone(),
                password: password.clone(),
            };
            let mut headers = HeaderMap::new();
            let encoded = STANDARD.encode(format!("{user}:{password}"));
            headers.insert(
                header::AUTHORIZATION,
                HeaderValue::from_str(&format!("Basic {encoded}")).unwrap(),
            );
            prop_assert!(authorized(&auth, &headers));

            let mut fuzz_headers = HeaderMap::new();
            if let Ok(val) = HeaderValue::from_str(&raw_header) {
                fuzz_headers.insert(header::AUTHORIZATION, val);
            }
            let _ = authorized(&auth, &fuzz_headers);
            let _ = client_ip(&HeaderMap::new(), IpAddr::V6(Ipv6Addr::from(v6)), &[]);
        }
    }
}
