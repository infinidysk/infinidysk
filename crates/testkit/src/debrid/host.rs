//! The server that generated links point at. Neither service documents its file host, so
//! everything here is an assumption that needs a live check.

use std::collections::HashMap;
use std::io;
use std::ops::Range;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, UNIX_EPOCH};

use axum::Router;
use axum::body::Body;
use axum::extract::{ConnectInfo, Request, State};
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::response::Response;
use bytes::Bytes;
use futures_util::stream;
use rustls::ServerConfig;
use serde::Serialize;
use tokio::time::{sleep, sleep_until};
use url::form_urlencoded;

use super::clock::{Clock, seconds};
use super::content::{Content, Pack, media_type};
use super::faults::{HostFault, Script, Target, When};
use super::pace::{Pace, Speed};
use super::serve::{Gauge, Inside, Server, Wire};
use crate::corpus::mix;
use crate::net::TcpListener;

/// The most a response sends in one piece.
const BLOCK: u64 = 64 * 1024;

/// How the file host behaves. A test may change it at any time with
/// [`FileHost::configure`].
#[derive(Clone, Debug)]
pub struct HostOptions {
    /// Host names or addresses for the links, used in turn. All of them must lead to this
    /// server. The port is added.
    pub names: Vec<String>,
    // MODEL: a strong ETag that is the same for the same bytes on every host and link.
    pub etag: ETag,
    // MODEL: whether there is a Last-Modified.
    pub last_modified: bool,
    /// How long a new link can start downloads.
    pub link_life: Duration,
    // MODEL: what an expired link answers.
    pub expired_status: u16,
    /// Whether a response ends when its link expires. `TorBox` documents that a started
    /// download may go on.
    pub cuts_expired: bool,
    // MODEL: how many redirects stand between a link and its file.
    pub redirects: u8,
    // MODEL: how many responses may run at once, and that one more answers 429.
    pub max_transfers: Option<usize>,
    pub speed: Speed,
}

/// The `ETag` of a file host response.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ETag {
    /// Strong, and the same for the same bytes everywhere.
    Strong,
    /// The same value, marked weak.
    Weak,
    /// Strong, but each host name has its own.
    PerHost,
    Missing,
}

/// One request to the file host.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct HostRequest {
    /// Time on the service's clock since it started. Seconds in JSON.
    #[serde(serialize_with = "seconds")]
    pub at: Duration,
    pub method: String,
    /// The `Host` header.
    pub host: String,
    /// The pack's info hash and the file index. `None` for an unknown link or an archive.
    pub file: Option<(String, u32)>,
    /// The bytes asked for, cut to the file's size. `None` without a usable range.
    pub range: Option<Range<u64>>,
    /// `None` when the connection closed without an answer.
    pub status: Option<u16>,
    /// Body bytes that left for the client so far.
    pub sent: u64,
    /// Whether the client gave the file host its API token, an `Authorization` header or a
    /// cookie. It never should.
    pub credentials: bool,
}

/// What a link leads to.
#[derive(Clone, Debug)]
pub(super) struct Served {
    pub(super) hash: String,
    /// The file in the pack. `None` for an archive.
    pub(super) index: Option<u32>,
    pub(super) name: String,
    pub(super) size: u64,
    pub(super) content: Content,
}

impl Served {
    fn key(&self) -> Option<(String, u32)> {
        Some((self.hash.clone(), self.index?))
    }
}

struct Link {
    served: Served,
    born: Duration,
    dead: bool,
}

/// How often a test changed a file.
#[derive(Clone, Copy, Debug, Default)]
struct Version {
    bytes: u64,
    etag: u64,
}

struct Record {
    request: HostRequest,
    status: OnceLock<u16>,
    sent: AtomicU64,
}

pub(super) struct Host {
    clock: Clock,
    /// Scheme and port of every link.
    scheme: &'static str,
    port: u16,
    options: Mutex<HostOptions>,
    links: Mutex<HashMap<String, Link>>,
    made: AtomicUsize,
    refuse_new: AtomicUsize,
    versions: Mutex<HashMap<(String, u32), Version>>,
    faults: Script<Target, HostFault>,
    log: Mutex<Vec<Arc<Record>>>,
    transfers: Arc<Gauge>,
    /// The pace of all connections together.
    pace: Pace,
    /// The API token, to notice when a client sends it here.
    pub(super) token: Mutex<String>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The file host of a [`FakeDebrid`](super::FakeDebrid): what tests change and check.
pub struct FileHost {
    pub(super) shared: Arc<Host>,
    server: Server,
}

impl FileHost {
    pub(super) fn start(
        listener: TcpListener,
        tls: Option<Arc<ServerConfig>>,
        options: HostOptions,
        clock: Clock,
        token: String,
    ) -> io::Result<Self> {
        let shared = Arc::new(Host {
            clock,
            scheme: if tls.is_some() { "https" } else { "http" },
            port: listener.local_addr()?.port(),
            options: Mutex::new(options),
            links: Mutex::default(),
            made: AtomicUsize::new(0),
            refuse_new: AtomicUsize::new(0),
            versions: Mutex::default(),
            faults: Script::default(),
            log: Mutex::default(),
            transfers: Arc::default(),
            pace: Pace::new(),
            token: Mutex::new(token),
        });
        let app = Router::new()
            .fallback(answer)
            .with_state(Arc::clone(&shared));
        let server = Server::start(listener, tls, app)?;
        Ok(Self { shared, server })
    }

    /// Where the file host listens.
    #[must_use]
    pub const fn addr(&self) -> std::net::SocketAddr {
        self.server.addr
    }

    /// Changes how the host behaves from the next request on.
    pub fn configure(&self, change: impl FnOnce(&mut HostOptions)) {
        change(&mut lock(&self.shared.options));
    }

    /// Changes the speed from the next response on.
    pub fn set_speed(&self, speed: Speed) {
        self.configure(|options| options.speed = speed);
    }

    /// Breaks the requests `target` covers for as long as `when` says.
    pub fn fault(&self, target: Target, when: When, fault: HostFault) {
        self.shared
            .faults
            .add(target, when, fault, self.shared.clock.now());
    }

    pub fn clear_faults(&self) {
        self.shared.faults.clear();
    }

    /// Expires every link made so far. Responses already running go on, unless
    /// [`HostOptions::cuts_expired`] is set.
    pub fn expire_links(&self) {
        for link in lock(&self.shared.links).values_mut() {
            link.dead = true;
        }
    }

    /// Makes the next `count` links expired from the start.
    pub fn refuse_new_links(&self, count: usize) {
        self.shared.refuse_new.store(count, Ordering::SeqCst);
    }

    /// Gives a file other bytes of the same length, on every link and from the next
    /// response on. With `new_etag` the `ETag` and `Last-Modified` change as well.
    pub fn change_bytes(&self, pack: &Pack, index: u32, new_etag: bool) {
        self.change(pack, index, |version| {
            version.bytes += 1;
            version.etag += u64::from(new_etag);
        });
    }

    /// Changes a file's `ETag` and `Last-Modified` although its bytes stay the same.
    pub fn change_etag(&self, pack: &Pack, index: u32) {
        self.change(pack, index, |version| version.etag += 1);
    }

    fn change(&self, pack: &Pack, index: u32, change: impl FnOnce(&mut Version)) {
        let key = (pack.hash().to_owned(), index);
        change(lock(&self.shared.versions).entry(key).or_default());
    }

    /// Closes every open connection.
    pub fn drop_connections(&self) {
        self.server.cut_all();
    }

    /// Every request so far, in the order they arrived.
    #[must_use]
    pub fn requests(&self) -> Vec<HostRequest> {
        lock(&self.shared.log)
            .iter()
            .map(|record| HostRequest {
                status: record.status.get().copied(),
                sent: record.sent.load(Ordering::SeqCst),
                ..record.request.clone()
            })
            .collect()
    }

    /// The ranges asked for of one file, in order. A request without a range is left out.
    #[must_use]
    pub fn ranges(&self, pack: &Pack, index: u32) -> Vec<Range<u64>> {
        self.requests_for(pack, index)
            .filter_map(|request| request.range)
            .collect()
    }

    /// The body bytes sent of one file, repeats included.
    #[must_use]
    pub fn bytes_sent(&self, pack: &Pack, index: u32) -> u64 {
        self.requests_for(pack, index)
            .map(|request| request.sent)
            .sum()
    }

    fn requests_for(&self, pack: &Pack, index: u32) -> impl Iterator<Item = HostRequest> {
        let file = Some((pack.hash().to_owned(), index));
        self.requests().into_iter().filter(move |r| r.file == file)
    }

    /// Links handed out so far.
    #[must_use]
    pub fn links_made(&self) -> usize {
        self.shared.made.load(Ordering::SeqCst)
    }

    /// TCP connections open now.
    #[must_use]
    pub fn open_connections(&self) -> usize {
        self.server.connections.now()
    }

    /// The most TCP connections open at once.
    #[must_use]
    pub fn peak_connections(&self) -> usize {
        self.server.connections.peak()
    }

    /// Response bodies running now.
    #[must_use]
    pub fn open_transfers(&self) -> usize {
        self.shared.transfers.now()
    }

    /// The most response bodies running at once.
    #[must_use]
    pub fn peak_transfers(&self) -> usize {
        self.shared.transfers.peak()
    }
}

impl Host {
    /// A new link to `served`.
    pub(super) fn link(&self, served: Served) -> String {
        let number = self.made.fetch_add(1, Ordering::SeqCst);
        let dead = self
            .refuse_new
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            .is_ok();
        let id = format!("{:016x}", mix(number as u64 + 1));
        let url = self.url(number, &id, &served.name, 0);
        lock(&self.links).insert(
            id,
            Link {
                served,
                born: self.clock.now(),
                dead,
            },
        );
        url
    }

    /// Ends the links to a pack, for a service that ends them with the item.
    pub(super) fn end_links(&self, hash: &str) {
        for link in lock(&self.links).values_mut() {
            link.dead |= link.served.hash == hash;
        }
    }

    // MODEL: the shape of a link.
    fn url(&self, turn: usize, id: &str, name: &str, hop: u8) -> String {
        let names = lock(&self.options).names.clone();
        let host = &names[turn % names.len()];
        let name: String = form_urlencoded::byte_serialize(name.as_bytes()).collect();
        let hop = if hop == 0 {
            String::new()
        } else {
            format!("?hop={hop}")
        };
        format!("{}://{host}:{}/dl/{id}/{name}{hop}", self.scheme, self.port)
    }

    fn etag(&self, served: &Served, host: &str, kind: ETag) -> Option<String> {
        let version = self.version(served);
        let digest = served.content.changed(version.etag).digest();
        match kind {
            ETag::Strong => Some(format!("\"{digest}\"")),
            ETag::Weak => Some(format!("W/\"{digest}\"")),
            ETag::PerHost => {
                let host = super::bencode::sha1_hex(host.as_bytes());
                Some(format!("\"{digest}-{}\"", &host[..8]))
            }
            ETag::Missing => None,
        }
    }

    fn version(&self, served: &Served) -> Version {
        served
            .key()
            .and_then(|key| lock(&self.versions).get(&key).copied())
            .unwrap_or_default()
    }

    fn leaks(&self, request: &Request) -> bool {
        let token = lock(&self.token).clone();
        let headers = request.headers();
        headers.contains_key(header::AUTHORIZATION)
            || headers.contains_key(header::COOKIE)
            || request.uri().to_string().contains(&token)
            || headers
                .values()
                .any(|v| String::from_utf8_lossy(v.as_bytes()).contains(&token))
    }

    /// The link's file, and whether the link still works.
    fn find(&self, id: &str, life: Duration) -> Option<(Served, bool)> {
        let now = self.clock.now();
        lock(&self.links).get(id).map(|link| {
            let alive = !link.dead && now.saturating_sub(link.born) < life;
            (link.served.clone(), alive)
        })
    }
}

/// A `Range` header with one byte range.
#[derive(Clone, Copy)]
enum Wanted {
    From(u64, Option<u64>),
    Last(u64),
}

impl Wanted {
    /// `None` for anything but one byte range, which a server may ignore.
    fn read(headers: &HeaderMap) -> Option<Self> {
        let value = headers.get(header::RANGE)?.to_str().ok()?;
        let (first, last) = value.strip_prefix("bytes=")?.split_once('-')?;
        if first.is_empty() {
            return Some(Self::Last(last.parse().ok()?));
        }
        let end = match last {
            "" => None,
            last => Some(last.parse::<u64>().ok()?),
        };
        let first = first.parse().ok()?;
        end.is_none_or(|end| first <= end)
            .then_some(Self::From(first, end))
    }

    /// The bytes meant in a file of `size` bytes. `None` when it has none of them.
    fn within(self, size: u64) -> Option<Range<u64>> {
        let range = match self {
            Self::From(start, last) => {
                start..last.map_or(size, |last| last.saturating_add(1).min(size))
            }
            Self::Last(count) => size.saturating_sub(count)..size,
        };
        (range.start < range.end).then_some(range)
    }
}

/// A file response before the faults, and what they made of it.
struct Answer {
    /// The whole file with 200, instead of a range with 206.
    whole: bool,
    /// What `Content-Range` says.
    claim: Range<u64>,
    total: u64,
    /// Where the bytes really come from.
    from: u64,
    /// `Content-Length`, and the bytes sent.
    len: u64,
    encoded: bool,
    cut_after: Option<u64>,
    expires: bool,
    stall: Option<(u64, Option<Duration>)>,
}

impl Answer {
    fn new(range: Option<Range<u64>>, size: u64) -> Self {
        let whole = range.is_none();
        let claim = range.unwrap_or(0..size);
        Self {
            whole,
            total: size,
            from: claim.start,
            len: claim.end - claim.start,
            claim,
            encoded: false,
            cut_after: None,
            expires: false,
            stall: None,
        }
    }

    fn apply(&mut self, fault: &HostFault, size: u64) {
        match *fault {
            HostFault::IgnoreRange => *self = Self::new(None, size),
            HostFault::ShiftedRange(by) => {
                let start = (self.claim.start + by).min(size.saturating_sub(1));
                let end = (self.claim.end + by).min(size);
                *self = Self::new(Some(start..end), size);
            }
            HostFault::WrongBytes(by) => self.from += by,
            HostFault::WrongTotal(total) => self.total = total,
            HostFault::ShortBody(by) => self.len = self.len.saturating_sub(by),
            HostFault::Truncate(after) => self.cut_after = Some(after),
            HostFault::ExpireAfter(after) => {
                self.cut_after = Some(after);
                self.expires = true;
            }
            HostFault::Stall { after, millis } => {
                self.stall = Some((after, millis.map(Duration::from_millis)));
            }
            HostFault::Encoded => self.encoded = true,
            // The others answer without the file.
            _ => {}
        }
    }
}

fn plain(status: u16, kind: &str, body: &'static str) -> Response {
    let mut response = Response::new(Body::from(body));
    *response.status_mut() = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY);
    if let Ok(kind) = kind.parse() {
        response.headers_mut().insert(header::CONTENT_TYPE, kind);
    }
    response
}

async fn answer(
    State(host): State<Arc<Host>>,
    ConnectInfo(wire): ConnectInfo<Wire>,
    request: Request,
) -> Response {
    let options = lock(&host.options).clone();
    let id = request.uri().path().split('/').nth(2).unwrap_or_default();
    let found = host.find(id, options.link_life);
    let wanted = Wanted::read(request.headers());
    let name = request
        .headers()
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    let key = found.as_ref().and_then(|(served, _)| served.key());
    let range = found
        .as_ref()
        .and_then(|(served, _)| wanted?.within(served.size));
    let record = Arc::new(Record {
        request: HostRequest {
            at: host.clock.now(),
            method: request.method().to_string(),
            host: name.to_owned(),
            file: key.clone(),
            range: range.clone(),
            status: None,
            sent: 0,
            credentials: host.leaks(&request),
        },
        status: OnceLock::new(),
        sent: AtomicU64::new(0),
    });
    lock(&host.log).push(Arc::clone(&record));

    let start = range.as_ref().map_or(0, |range| range.start);
    let fault = host.faults.take(host.clock.now(), |target| {
        target.covers(key.as_ref(), start)
    });
    match fault {
        Some(HostFault::Hang) => std::future::pending::<()>().await,
        Some(HostFault::Drop) => {
            wire.cut.cancel();
            return plain(500, "text/plain", "");
        }
        _ => {}
    }

    let jitter = match options.speed.jitter_ms {
        0 => 0,
        most => mix(lock(&host.log).len() as u64) % (most + 1),
    };
    let wait = options.speed.first_byte_ms + jitter;
    if wait > 0 {
        sleep(Duration::from_millis(wait)).await;
    }

    let response = respond(
        &host,
        &wire,
        &request,
        &record,
        options,
        found,
        fault.as_ref(),
    );
    let _ = record.status.set(response.status().as_u16());
    response
}

/// The response once its first byte is due.
fn respond(
    host: &Arc<Host>,
    wire: &Wire,
    request: &Request,
    record: &Arc<Record>,
    options: HostOptions,
    found: Option<(Served, bool)>,
    fault: Option<&HostFault>,
) -> Response {
    let method = request.method();
    if method != Method::GET && method != Method::HEAD {
        return plain(405, "text/plain", "method not allowed");
    }
    let id = request.uri().path().split('/').nth(2).unwrap_or_default();
    match fault {
        Some(HostFault::Status { code, retry_after }) => {
            let mut response = plain(*code, "text/plain", "refused");
            if let Some(seconds) = retry_after {
                response
                    .headers_mut()
                    .insert(header::RETRY_AFTER, (*seconds).into());
            }
            return response;
        }
        Some(HostFault::Page) => {
            return plain(200, "text/html", "<html><body>Please log in</body></html>");
        }
        Some(HostFault::Redirect(to)) => return redirect(to),
        Some(HostFault::Expired) => {
            if let Some(link) = lock(&host.links).get_mut(id) {
                link.dead = true;
            }
            return plain(options.expired_status, "text/plain", "link expired");
        }
        _ => {}
    }
    let Some((served, alive)) = found else {
        return plain(404, "text/plain", "no such link");
    };
    if !alive {
        return plain(options.expired_status, "text/plain", "link expired");
    }
    let hop: u8 = request
        .uri()
        .query()
        .and_then(|query| query.strip_prefix("hop=")?.parse().ok())
        .unwrap_or_default();
    if hop < options.redirects {
        return redirect(&host.url(usize::from(hop) + 1, id, &served.name, hop + 1));
    }
    let headers = request.headers();
    let name = record.request.host.as_str();
    let etag = host.etag(&served, name, options.etag);
    // An If-Range that does not match asks for the whole file (RFC 9110, 13.1.5).
    let same = headers
        .get(header::IF_RANGE)
        .is_none_or(|known| Some(known.as_bytes()) == etag.as_deref().map(str::as_bytes));
    let wanted = Wanted::read(headers).filter(|_| same && method == Method::GET);
    let range = wanted.map(|wanted| wanted.within(served.size));
    if range == Some(None) {
        let mut response = plain(416, "text/plain", "range not satisfiable");
        if let Ok(value) = format!("bytes */{}", served.size).parse() {
            response.headers_mut().insert(header::CONTENT_RANGE, value);
        }
        return response;
    }
    let mut answer = Answer::new(range.flatten(), served.size);
    if let Some(fault) = fault {
        answer.apply(fault, served.size);
    }

    let mut response = Response::builder()
        .status(if answer.whole { 200 } else { 206 })
        .header(header::CONTENT_TYPE, media_type(&served.name))
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CONTENT_LENGTH, answer.len);
    if !answer.whole {
        let last = answer.claim.end.saturating_sub(1);
        let claim = format!("bytes {}-{last}/{}", answer.claim.start, answer.total);
        response = response.header(header::CONTENT_RANGE, claim);
    }
    if let Some(etag) = etag {
        response = response.header(header::ETAG, etag);
    }
    let version = host.version(&served);
    if options.last_modified {
        let changed = UNIX_EPOCH + Duration::from_hours(480_000 + version.etag);
        response = response.header(header::LAST_MODIFIED, httpdate::fmt_http_date(changed));
    }
    if answer.encoded {
        response = response.header(header::CONTENT_ENCODING, "gzip");
    }
    let body = if method == Method::HEAD {
        Body::empty()
    } else {
        let most = options.max_transfers.unwrap_or(usize::MAX);
        let Some(inside) = host.transfers.try_enter(most) else {
            return plain(429, "text/plain", "too many connections");
        };
        Transfer {
            content: served.content.changed(version.bytes),
            id: id.to_owned(),
            done: 0,
            answer,
            options,
            pace: Pace::new(),
            host: Arc::clone(host),
            wire: wire.clone(),
            record: Arc::clone(record),
            _inside: inside,
        }
        .into_body()
    };
    response
        .body(body)
        .unwrap_or_else(|_| plain(500, "text/plain", "the simulation made a bad response"))
}

// MODEL: 302 for a redirect on the file host.
fn redirect(to: &str) -> Response {
    let mut response = plain(302, "text/plain", "");
    if let Ok(to) = to.parse() {
        response.headers_mut().insert(header::LOCATION, to);
    }
    response
}

/// A response body on its way.
struct Transfer {
    content: Content,
    /// The link it came from.
    id: String,
    done: u64,
    answer: Answer,
    options: HostOptions,
    /// The pace of this connection.
    pace: Pace,
    host: Arc<Host>,
    wire: Wire,
    record: Arc<Record>,
    _inside: Inside,
}

impl Transfer {
    fn into_body(self) -> Body {
        Body::from_stream(stream::unfold(self, |mut transfer| async move {
            let block = transfer.next().await?;
            Some((block, transfer))
        }))
    }

    /// The next block when it is due, or the error that closes the connection.
    async fn next(&mut self) -> Option<io::Result<Bytes>> {
        // The last block must have left before this one counts, or before the cut.
        if self.done > 0 {
            self.wire.flushed().await;
        }
        if let Some((_, pause)) = self.answer.stall.take_if(|(after, _)| *after <= self.done) {
            match pause {
                Some(pause) => self.pause(pause).await,
                None => self.wire.cut.cancelled().await,
            }
        }
        if self.answer.cut_after.is_some_and(|cut| cut <= self.done) {
            if self.answer.expires
                && let Some(link) = lock(&self.host.links).get_mut(&self.id)
            {
                link.dead = true;
            }
            return Some(Err(io::ErrorKind::ConnectionReset.into()));
        }
        let alive = |(_, alive)| alive;
        let life = self.options.link_life;
        if self.options.cuts_expired && !self.host.find(&self.id, life).is_some_and(alive) {
            return Some(Err(io::ErrorKind::ConnectionReset.into()));
        }
        let left = self.answer.len - self.done.min(self.answer.len);
        if left == 0 {
            return None;
        }

        let speed = self.options.speed;
        let until = |event: u64| event - self.done;
        let rate = speed.per_connection.into_iter().chain(speed.total).min();
        let size = left
            .min(rate.map_or(BLOCK, |rate| (rate / 100).clamp(1024, BLOCK)))
            .min(self.answer.cut_after.map_or(u64::MAX, until))
            .min(
                self.answer
                    .stall
                    .map_or(u64::MAX, |(after, _)| until(after)),
            );
        if let Some(rate) = speed.per_connection {
            sleep_until(self.pace.book(size, rate)).await;
        }
        if let Some(rate) = speed.total {
            sleep_until(self.host.pace.book(size, rate)).await;
        }
        if let Some(stall) = speed.stall {
            let count = |done: u64| done / stall.every_bytes.max(1);
            if count(self.done + size) > count(self.done) {
                self.pause(Duration::from_millis(stall.millis)).await;
            }
        }

        let mut block = vec![0; usize::try_from(size).unwrap_or(0)];
        self.content.fill(self.answer.from + self.done, &mut block);
        self.done += size;
        self.record.sent.fetch_add(size, Ordering::SeqCst);
        Some(Ok(block.into()))
    }

    async fn pause(&self, pause: Duration) {
        tokio::select! {
            () = sleep(pause) => {}
            () = self.wire.cut.cancelled() => {}
        }
    }
}
