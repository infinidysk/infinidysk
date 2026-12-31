//! The server that generated links point at. Neither service documents its file host.
//! `Measured:` marks what others saw on real accounts, `MODEL:` what is still a guess.

use std::collections::HashMap;
use std::io;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, UNIX_EPOCH};

use axum::Router;
use axum::body::Body;
use axum::extract::{ConnectInfo, Request, State};
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::response::Response;
use bytes::Bytes;
use futures_util::stream;
use serde::Serialize;
use tokio::time::sleep;
use url::form_urlencoded;

use super::bencode::sha1_hex;
use super::clock::{Clock, seconds};
use super::content::{Content, Pack, media_type};
use super::faults::{HostFault, Script, Target, When};
use super::pace::{MIB, Pace, Speed, Window};
use super::serve::{Gauge, Inside, Server, Wire};
use super::{Options, Service};
use crate::corpus::mix;
use crate::net::TcpListener;

/// The most a response sends in one piece.
const BLOCK: u64 = 64 * 1024;

/// How the file host behaves. A test may change it at any time with
/// [`FileHost::configure`].
#[derive(Clone, Debug)]
#[allow(clippy::struct_excessive_bools)] // Independent open questions, not a state machine.
pub struct HostOptions {
    /// Host names or addresses for the links, used in turn. All of them must lead to this
    /// server. The port is added.
    pub names: Vec<String>,
    /// Nobody has reported an `ETag` or a `Last-Modified` from either file host, so the
    /// default has neither.
    pub etag: ETag,
    pub last_modified: bool,
    /// How long a new link can start downloads.
    pub link_life: Duration,
    /// Whether a response ends when its link expires. `TorBox` documents that a started
    /// download may go on.
    pub cuts_expired: bool,
    /// Whether generated links work on after their item is deleted, and new ones can still
    /// be made. Measured: yes, at both services.
    // MODEL: they also work on when the item has lost its files.
    pub links_outlive_item: bool,
    // MODEL: generated links work on after the token is revoked.
    pub links_outlive_token: bool,
    // MODEL: how many redirects stand between a link and its file.
    pub redirects: u8,
    /// Requests a minute to one host name. One more closes that name for `lockout`: it
    /// falls silent, and after a minute it refuses connections.
    pub requests_per_minute: Option<usize>,
    pub lockout: Duration,
    /// Responses with a body at once from one host name. `TorBox` answers one more with 429,
    /// Real-Debrid closes its connection.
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

impl ETag {
    fn of(self, served: &Served, version: Version, host: &str) -> Option<String> {
        let digest = served.content.changed(version.tag).digest();
        match self {
            Self::Strong => Some(format!("\"{digest}\"")),
            Self::Weak => Some(format!("W/\"{digest}\"")),
            Self::PerHost => {
                let host = sha1_hex(host.as_bytes());
                Some(format!("\"{digest}-{}\"", &host[..8]))
            }
            Self::Missing => None,
        }
    }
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
    /// Bytes of the file that left for the client so far.
    pub sent: u64,
    /// Whether the client gave away more than the link itself does: an `Authorization`
    /// header, a cookie, or its API token in a header or to a host the link did not name.
    pub credentials: bool,
    /// The fault that happened. One that waits for a position is not here before it.
    pub fault: Option<HostFault>,
}

/// What a link leads to.
#[derive(Clone, Debug, PartialEq, Eq)]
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
    item: String,
    served: Served,
    url: String,
    born: Duration,
    dead: bool,
    /// The service hands this link out until then, even when it is dead.
    repeats_until: Duration,
}

/// How often a test changed a file.
#[derive(Clone, Copy, Debug, Default)]
struct Version {
    bytes: u64,
    tag: u64,
}

/// What one host name has seen lately.
struct Door {
    transfers: Arc<Gauge>,
    requests: Window,
    /// When it closed, if it is closed.
    closed: Option<Duration>,
}

struct Record {
    request: HostRequest,
    /// The first byte asked for. `None` when the file has no such byte.
    start: Option<u64>,
    status: OnceLock<u16>,
    fault: OnceLock<HostFault>,
    /// The body: what its connection has written so far, how much of that came before the
    /// body, and how long the body is.
    body: OnceLock<(Arc<AtomicU64>, u64, u64)>,
}

impl Record {
    fn sent(&self) -> u64 {
        self.body.get().map_or(0, |(written, before, len)| {
            (written.load(Ordering::SeqCst) - before).min(*len)
        })
    }
}

pub(super) struct Host {
    clock: Clock,
    service: Service,
    /// Scheme and port of every link.
    scheme: &'static str,
    port: u16,
    options: Mutex<HostOptions>,
    links: Mutex<HashMap<String, Link>>,
    made: AtomicUsize,
    refuse_new: AtomicUsize,
    versions: Mutex<HashMap<(String, u32), Version>>,
    doors: Mutex<HashMap<String, Door>>,
    /// Real-Debrid: the user's traffic is used up.
    spent: AtomicBool,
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
        options: &Options,
        clock: Clock,
    ) -> io::Result<Self> {
        let tls = options.tls.clone();
        let shared = Arc::new(Host {
            clock,
            service: options.service,
            scheme: if tls.is_some() { "https" } else { "http" },
            port: listener.local_addr()?.port(),
            options: Mutex::new(options.host.clone()),
            links: Mutex::default(),
            made: AtomicUsize::new(0),
            refuse_new: AtomicUsize::new(0),
            versions: Mutex::default(),
            doors: Mutex::default(),
            spent: AtomicBool::new(false),
            faults: Script::default(),
            log: Mutex::default(),
            transfers: Arc::default(),
            pace: Pace::new(),
            token: Mutex::new(options.token.clone()),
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

    /// Ends every link made so far. Responses already running go on, unless
    /// [`HostOptions::cuts_expired`] is set. At Real-Debrid this is what deleting the list
    /// of downloads does. Measured: it hands out the same dead links for 80 seconds more.
    pub fn expire_links(&self) {
        let (host, now) = (&self.shared, self.shared.clock.now());
        let life = lock(&host.options).link_life;
        let real_debrid = host.service == Service::RealDebrid;
        let mut links = lock(&host.links);
        for link in links.values_mut().filter(|link| link.works(now, life)) {
            link.dead = true;
            if real_debrid {
                link.repeats_until = now + Duration::from_secs(80);
            }
        }
    }

    /// Makes the next `count` new links expired from the start.
    pub fn refuse_new_links(&self, count: usize) {
        self.shared.refuse_new.store(count, Ordering::SeqCst);
    }

    /// Gives a file other bytes of the same length, on every link and from the next
    /// response on. With `new_etag` the `ETag` and `Last-Modified` change as well.
    pub fn change_bytes(&self, pack: &Pack, index: u32, new_etag: bool) {
        self.change(pack, index, |version| {
            version.bytes += 1;
            version.tag += u64::from(new_etag);
        });
    }

    /// Changes a file's `ETag` and `Last-Modified` although its bytes stay the same.
    pub fn change_etag(&self, pack: &Pack, index: u32) {
        self.change(pack, index, |version| version.tag += 1);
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
                sent: record.sent(),
                fault: record.fault.get().cloned(),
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

    /// The bytes sent of one file, repeats included.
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
    /// A link to a file of `item`.
    pub(super) fn link(&self, item: &str, served: Served) -> String {
        let (names, life) = {
            let options = lock(&self.options);
            (options.names.clone(), options.link_life)
        };
        let now = self.clock.now();
        // Measured: `TorBox` puts the API token in its links.
        let torbox = self.service == Service::TorBox;
        let query = torbox.then(|| format!("?token={}", lock(&self.token)));
        let query = query.unwrap_or_default();
        let mut links = lock(&self.links);
        // Measured: both services give the same link for the same file for a while.
        let same = |link: &&Link| link.item == item && link.served == served;
        let known = links.values().filter(same).find(|link| {
            // A new token comes with new links.
            link.url.ends_with(&query) && link.is_given(now, life)
        });
        if let Some(link) = known {
            return link.url.clone();
        }
        let number = self.made.fetch_add(1, Ordering::SeqCst);
        let dead = self
            .refuse_new
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            .is_ok();
        let digest = sha1_hex(&number.to_le_bytes());
        let origin = format!(
            "{}://{}:{}",
            self.scheme,
            names[number % names.len()],
            self.port
        );
        // Measured: the shape of both links.
        let (id, url) = if torbox {
            let id = &digest[..36];
            (id, format!("{origin}/dl/{id}{query}"))
        } else {
            let id = &digest[..13];
            let name = form_urlencoded::byte_serialize(served.name.as_bytes());
            (id, format!("{origin}/d/{id}/{}", name.collect::<String>()))
        };
        let link = Link {
            item: item.to_owned(),
            served,
            url: url.clone(),
            born: now,
            dead,
            repeats_until: now,
        };
        links.insert(id.to_owned(), link);
        url
    }

    fn end_link(&self, id: &str) {
        if let Some(link) = lock(&self.links).get_mut(id) {
            link.dead = true;
        }
    }

    fn has_ended(&self, id: &str, options: &HostOptions) -> bool {
        let now = self.clock.now();
        let links = lock(&self.links);
        links
            .get(id)
            .is_none_or(|link| !link.works(now, options.link_life))
    }

    fn end_links(&self, which: impl Fn(&Link) -> bool) {
        let mut links = lock(&self.links);
        for link in links.values_mut().filter(|link| which(link)) {
            link.dead = true;
            link.repeats_until = Duration::ZERO;
        }
    }

    /// Call when an item is deleted or its files are gone. Tells whether links to it stay.
    pub(super) fn item_ended(&self, item: &str) -> bool {
        let outlive = lock(&self.options).links_outlive_item;
        if !outlive {
            self.end_links(|link| link.item == item);
        }
        outlive
    }

    /// Whether the user's traffic is used up. Measured: at Real-Debrid the file host says so.
    pub(super) fn set_spent(&self, spent: bool) {
        let spent = spent && self.service == Service::RealDebrid;
        self.spent.store(spent, Ordering::SeqCst);
    }

    pub(super) fn token_ended(&self) {
        if !lock(&self.options).links_outlive_token {
            self.end_links(|_| true);
        }
    }

    fn version(&self, served: &Served) -> Version {
        served
            .key()
            .and_then(|key| lock(&self.versions).get(&key).copied())
            .unwrap_or_default()
    }

    /// The file a request means, and whether its link still works.
    fn find(&self, request: &Request, life: Duration) -> Option<(Served, bool)> {
        let (id, now) = (link_id(request), self.clock.now());
        let links = lock(&self.links);
        let link = links.get(id)?;
        // A link is worth nothing without its token. A redirect target goes without one.
        let token = link.url.split_once('?').map_or("", |(_, query)| query);
        let query = request.uri().query().unwrap_or_default();
        let whole = hop(request) > 0 || query.starts_with(token);
        let found = (link.served.clone(), whole && link.works(now, life));
        drop(links);
        Some(found)
    }

    /// Whether the request gives away more than the link does.
    fn leaks(&self, request: &Request, host: &str) -> bool {
        let token = lock(&self.token).clone();
        let headers = request.headers();
        let asked = format!("{}://{host}{}", self.scheme, request.uri());
        let as_given = || {
            let links = lock(&self.links);
            links
                .get(link_id(request))
                .is_some_and(|link| asked.starts_with(&link.url))
        };
        headers.contains_key(header::AUTHORIZATION)
            || headers.contains_key(header::COOKIE)
            || headers
                .values()
                .any(|v| String::from_utf8_lossy(v.as_bytes()).contains(&token))
            || (asked.contains(&token) && !as_given())
    }

    /// Counts a request to a host name. When the name is closed, says for how long already.
    fn closed_for(&self, host: &str, options: &HostOptions) -> Option<Duration> {
        let now = self.clock.now();
        let limit = options.requests_per_minute.unwrap_or(usize::MAX);
        let mut doors = lock(&self.doors);
        let door = doors.entry(host.to_owned()).or_insert_with(|| Door {
            transfers: Arc::default(),
            requests: Window::new(limit, Duration::from_mins(1), false),
            closed: None,
        });
        door.requests.limit = limit;
        door.closed = door
            .closed
            .filter(|closed| now < closed.saturating_add(options.lockout));
        if door.closed.is_none() && !door.requests.hit(now) {
            door.closed = Some(now);
        }
        let closed = door.closed;
        drop(doors);
        closed.map(|closed| now.saturating_sub(closed))
    }

    /// A place for one more response with a body.
    fn seat(&self, host: &str, options: &HostOptions) -> Option<[Inside; 2]> {
        let most = options.max_transfers.unwrap_or(usize::MAX);
        let seat = lock(&self.doors).get(host)?.transfers.try_enter(most)?;
        Some([seat, self.transfers.enter()])
    }

    /// The oldest fault that covers a request and can happen in its response.
    fn fault(&self, record: &Record, file: Option<&File>) -> Option<HostFault> {
        let request = &record.request;
        let body = file.filter(|file| file.seat.is_some());
        self.faults.take(self.clock.now(), |target, fault| {
            target.covers(&request.host, request.file.as_ref(), record.start)
                && match *fault {
                    HostFault::Status { .. }
                    | HostFault::Expired
                    | HostFault::Page
                    | HostFault::Redirect(_)
                    | HostFault::Hang
                    | HostFault::Drop => true,
                    HostFault::Truncate(after) | HostFault::Stall { after, .. } => {
                        body.is_some_and(|file| after < file.answer.len)
                    }
                    HostFault::IgnoreRange
                    | HostFault::ShiftedRange(_)
                    | HostFault::WrongTotal(_) => body.is_some_and(|file| !file.answer.whole),
                    _ => body.is_some(),
                }
        })
    }

    /// Measured: what an ended link answers.
    fn ended(&self) -> Response {
        match self.service {
            Service::TorBox => plain(400, "text/html", "<h1>Invalid Presigned Token</h1>"),
            Service::RealDebrid => x_error(404, "invalid_download_code"),
        }
    }
}

/// How Real-Debrid's file host refuses.
fn x_error(status: u16, code: &'static str) -> Response {
    let mut response = plain(status, "text/plain", "");
    let code = header::HeaderValue::from_static(code);
    response.headers_mut().insert("x-error", code);
    response
}

impl Link {
    fn works(&self, now: Duration, life: Duration) -> bool {
        !self.dead && now.saturating_sub(self.born) < life
    }

    /// Whether the service still hands it out.
    fn is_given(&self, now: Duration, life: Duration) -> bool {
        self.works(now, life) || now < self.repeats_until
    }
}

/// The link id in a request's path, which follows the first folder.
fn link_id(request: &Request) -> &str {
    request.uri().path().split('/').nth(2).unwrap_or_default()
}

/// How many redirects a request has behind it.
fn hop(request: &Request) -> u8 {
    let query = request.uri().query().unwrap_or_default();
    query
        .strip_prefix("hop=")
        .and_then(|hop| hop.parse().ok())
        .unwrap_or_default()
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

/// The file as a request gets it when nothing goes wrong.
struct File {
    served: Served,
    version: Version,
    etag: Option<String>,
    answer: Answer,
    /// The place of the body among the others. `None` for a HEAD.
    seat: Option<[Inside; 2]>,
}

/// The numbers of a file response, before a fault and after it.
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
    let header = request.headers().get(header::HOST);
    let name = header.and_then(|name| name.to_str().ok()).unwrap_or("");
    let found = host.find(&request, options.link_life);
    let served = found.as_ref().map(|(served, _)| served);
    let wanted = Wanted::read(request.headers());
    let range = served.and_then(|file| wanted?.within(file.size));
    let record = Arc::new(Record {
        start: wanted.map_or(Some(0), |_| range.as_ref().map(|range| range.start)),
        request: HostRequest {
            at: host.clock.now(),
            method: request.method().to_string(),
            host: name.to_owned(),
            file: served.and_then(Served::key),
            range,
            status: None,
            sent: 0,
            credentials: host.leaks(&request, name),
            fault: None,
        },
        status: OnceLock::new(),
        fault: OnceLock::new(),
        body: OnceLock::new(),
    });
    lock(&host.log).push(Arc::clone(&record));

    // Measured: a closed host name does not answer at first. Then it refuses connections.
    let closed = host.closed_for(name, &options);
    if closed.is_some_and(|since| since < Duration::from_mins(1)) {
        std::future::pending::<()>().await;
    }
    // The answer and the place for its body are settled now. The first byte takes longer.
    let response = match closed {
        Some(_) => None,
        None => respond(&host, &wire, &request, &record, &options, found),
    };
    // A request that hangs keeps the place it has.
    if record.fault.get() == Some(&HostFault::Hang) {
        std::future::pending::<()>().await;
    }
    let speed = options.speed;
    let jitter = match speed.jitter_ms {
        0 => 0,
        most => mix(lock(&host.log).len() as u64) % (most + 1),
    };
    let connect = if wire.is_new() { speed.connect_ms } else { 0 };
    let wait = connect + speed.first_byte_ms + jitter;
    if wait > 0 && response.is_some() {
        sleep(Duration::from_millis(wait)).await;
    }
    let Some(response) = response else {
        wire.cut.cancel();
        return plain(500, "text/plain", "");
    };
    let _ = record.status.set(response.status().as_u16());
    response
}

/// The file a request asks for, or what else it gets. `None` closes the connection.
#[allow(clippy::result_large_err)] // One at a time, and it goes straight to the client.
fn find_file(
    host: &Host,
    request: &Request,
    record: &Record,
    options: &HostOptions,
    found: Option<(Served, bool)>,
) -> Result<File, Option<Response>> {
    let get = request.method() == Method::GET;
    if !get && request.method() != Method::HEAD {
        return Err(Some(plain(405, "text/plain", "method not allowed")));
    }
    let Some((served, true)) = found else {
        return Err(Some(host.ended()));
    };
    if host.spent.load(Ordering::SeqCst) {
        return Err(Some(x_error(503, "bytes_limit_reached")));
    }
    let hop = hop(request);
    if hop < options.redirects {
        let turn = usize::from(hop) + 1;
        let next = &options.names[turn % options.names.len()];
        let (scheme, port, path) = (host.scheme, host.port, request.uri().path());
        let to = format!("{scheme}://{next}:{port}{path}?hop={turn}");
        return Err(Some(redirect(&to)));
    }
    // Tag, date and bytes come from one look at the file, even while a test changes it.
    let version = host.version(&served);
    let etag = options.etag.of(&served, version, &record.request.host);
    // An If-Range that does not match asks for the whole file (RFC 9110, 13.1.5).
    let known = request.headers().get(header::IF_RANGE);
    let same =
        known.is_none_or(|known| etag.as_deref().map(str::as_bytes) == Some(known.as_bytes()));
    let wanted = Wanted::read(request.headers()).filter(|_| same && get);
    let range = wanted.map(|wanted| wanted.within(served.size));
    if range == Some(None) {
        let mut response = plain(416, "text/plain", "range not satisfiable");
        if let Ok(value) = format!("bytes */{}", served.size).parse() {
            response.headers_mut().insert(header::CONTENT_RANGE, value);
        }
        return Err(Some(response));
    }
    let seat = if get {
        // Measured: 429 from `TorBox`, a closed connection from Real-Debrid.
        let busy = || plain(429, "text/plain", "too many connections");
        let seat = host.seat(&record.request.host, options);
        Some(seat.ok_or_else(|| (host.service == Service::TorBox).then(busy))?)
    } else {
        None
    };
    Ok(File {
        answer: Answer::new(range.flatten(), served.size),
        served,
        version,
        etag,
        seat,
    })
}

/// The answer to a request, faults included. `None` closes the connection.
fn respond(
    host: &Arc<Host>,
    wire: &Wire,
    request: &Request,
    record: &Arc<Record>,
    options: &HostOptions,
    found: Option<(Served, bool)>,
) -> Option<Response> {
    let file = find_file(host, request, record, options, found);
    let fault = host.fault(record, file.as_ref().ok());
    let strikes = fault.as_ref().and_then(HostFault::position);
    if let Some(fault) = fault.as_ref().filter(|_| strikes.is_none()) {
        let _ = record.fault.set(fault.clone());
    }
    match &fault {
        Some(HostFault::Status { code, retry_after }) => {
            let mut response = plain(*code, "text/plain", "refused");
            if let Some(seconds) = retry_after {
                let headers = response.headers_mut();
                headers.insert(header::RETRY_AFTER, (*seconds).into());
            }
            return Some(response);
        }
        Some(HostFault::Page) => {
            let page = "<html><body>Please log in</body></html>";
            return Some(plain(200, "text/html", page));
        }
        Some(HostFault::Redirect(to)) => return Some(redirect(to)),
        Some(HostFault::Expired) => {
            host.end_link(link_id(request));
            return Some(host.ended());
        }
        Some(HostFault::Drop) => return None,
        _ => {}
    }
    let mut file = match file {
        Ok(file) => file,
        Err(other) => return other,
    };
    if let Some(fault) = &fault {
        file.answer.apply(fault, file.served.size);
    }
    let File {
        served,
        version,
        etag,
        answer,
        seat,
    } = file;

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
    if options.last_modified {
        let changed = UNIX_EPOCH + Duration::from_hours(480_000 + version.tag);
        response = response.header(header::LAST_MODIFIED, httpdate::fmt_http_date(changed));
    }
    if fault == Some(HostFault::Encoded) {
        response = response.header(header::CONTENT_ENCODING, "gzip");
    }
    let body = seat.map_or_else(Body::empty, |seat| {
        let transfer = Transfer {
            content: served.content.changed(version.bytes),
            id: link_id(request).to_owned(),
            done: 0,
            answer,
            strikes,
            fault,
            options: options.clone(),
            pace: Pace::new(),
            host: Arc::clone(host),
            wire: wire.clone(),
            record: Arc::clone(record),
            _seat: seat,
        };
        transfer.into_body()
    });
    let broken = |_| plain(500, "text/plain", "the simulation made a bad response");
    Some(response.body(body).unwrap_or_else(broken))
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
    /// Bytes handed to the HTTP server.
    done: u64,
    answer: Answer,
    fault: Option<HostFault>,
    /// The position the fault waits for, if it is of that kind.
    strikes: Option<u64>,
    options: HostOptions,
    /// The pace of this connection.
    pace: Pace,
    host: Arc<Host>,
    wire: Wire,
    record: Arc<Record>,
    _seat: [Inside; 2],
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
        // The response head or the last block must have left first. Then a cut is exact,
        // and what the connection wrote from here on is the body.
        self.wire.flushed().await;
        self.record.body.get_or_init(|| {
            let written = Arc::clone(&self.wire.written);
            let before = written.load(Ordering::SeqCst);
            (written, before, self.answer.len)
        });
        if self.strikes.take_if(|at| *at <= self.done).is_some() {
            let _ = self.record.fault.set(self.fault.clone()?);
            match self.fault {
                Some(HostFault::Stall { millis, .. }) => {
                    let forever = 1000 * 60 * 60 * 24;
                    self.pause(Duration::from_millis(millis.unwrap_or(forever)))
                        .await;
                }
                _ => return Some(Err(io::ErrorKind::ConnectionReset.into())),
            }
        }
        if self.options.cuts_expired && self.host.has_ended(&self.id, &self.options) {
            return Some(Err(io::ErrorKind::ConnectionReset.into()));
        }
        let left = self.answer.len - self.done;
        if left == 0 {
            return None;
        }

        let speed = self.options.speed;
        let until = |event: u64| event - self.done;
        let own = speed.of_connection(self.done);
        let rate = own.into_iter().chain(speed.total).min();
        let size = left
            .min(rate.map_or(BLOCK, |rate| (rate / 100).clamp(1024, BLOCK)))
            .min(if self.done < MIB { until(MIB) } else { BLOCK })
            .min(self.strikes.map_or(u64::MAX, until));
        if let Some(rate) = own {
            self.pace.book(size, rate).wait().await;
        }
        if let Some(rate) = speed.total {
            self.host.pace.book(size, rate).wait().await;
        }
        if let Some(stall) = speed.stall {
            let position = self.answer.claim.start + self.done;
            let count = |position: u64| position / stall.every_bytes.max(1);
            if count(position + size) > count(position) {
                self.pause(Duration::from_millis(stall.millis)).await;
            }
        }

        let mut block = vec![0; usize::try_from(size).unwrap_or(0)];
        self.content.fill(self.answer.from + self.done, &mut block);
        self.done += size;
        Some(Ok(block.into()))
    }

    async fn pause(&self, pause: Duration) {
        tokio::select! {
            () = sleep(pause) => {}
            () = self.wire.cut.cancelled() => {}
        }
    }
}

impl Drop for Transfer {
    fn drop(&mut self) {
        if let Some(fault @ HostFault::ExpireAfter(_)) = self.fault.take() {
            let _ = self.record.fault.set(fault);
            self.host.end_link(&self.id);
        }
    }
}
