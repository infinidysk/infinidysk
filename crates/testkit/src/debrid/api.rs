//! What both APIs share: reading a request, applying faults and writing the log. The
//! services themselves are plain functions from a request and the account to a reply.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::extract::{ConnectInfo, FromRequest, Multipart, Request, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderValue, header};
use axum::response::Response;
use bytes::Bytes;
use serde::Serialize;
use serde_json::Value;
use tokio::time::sleep;
use url::form_urlencoded;

use super::account::Account;
use super::clock::{Clock, seconds};
use super::faults::{ApiFault, Call, Script};
use super::host::Host;
use super::serve::{Gauge, Wire};
use super::{Options, Service, content, real_debrid, torbox};

/// Parameters the log keeps. Everything else could be a secret.
const LOGGED: &[&str] = &[
    "add_only_if_cached",
    "allow_zip",
    "bypass_cache",
    "file_id",
    "files",
    "filter",
    "format",
    "id",
    "limit",
    "list_files",
    "offset",
    "operation",
    "page",
    "redirect",
    "seed",
    "torrent_id",
    "type",
];

/// One API request, without secrets.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ApiRequest {
    /// Time on the service's clock since it started. Seconds in JSON.
    #[serde(serialize_with = "seconds")]
    pub at: Duration,
    pub call: Call,
    pub method: String,
    pub path: String,
    /// The harmless parameters from the query, the form and the JSON body, and as `hash`
    /// the info hash of a magnet. A torrent file is only in the [`Submission`]s.
    pub params: BTreeMap<String, String>,
    /// `None` when the client got no answer.
    pub status: Option<u16>,
}

/// What a client sent to add a torrent. Kept to check that nothing private went along.
#[derive(Clone, PartialEq, Eq)]
pub struct Submission {
    pub hash: String,
    /// The magnet link or the torrent file, as sent.
    pub sent: Vec<u8>,
}

impl Submission {
    /// Whether `text` is anywhere in what the client sent.
    #[must_use]
    pub fn contains(&self, text: &str) -> bool {
        self.sent
            .windows(text.len().max(1))
            .any(|window| window == text.as_bytes())
    }
}

impl std::fmt::Debug for Submission {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Submission")
            .field("hash", &self.hash)
            .field("bytes", &self.sent.len())
            .finish()
    }
}

/// The server side of one API.
pub(super) struct Api {
    pub(super) options: Options,
    pub(super) clock: Clock,
    pub(super) account: Mutex<Account>,
    pub(super) faults: Script<Call, ApiFault>,
    pub(super) log: Mutex<Vec<ApiRequest>>,
    pub(super) submissions: Mutex<Vec<Submission>>,
    /// Calls that wait for their reply.
    pub(super) calls: Arc<Gauge>,
    pub(super) host: Arc<Host>,
}

impl Api {
    /// The account as it is now.
    pub(super) fn account(&self) -> MutexGuard<'_, Account> {
        let mut account = self.account.lock().unwrap_or_else(PoisonError::into_inner);
        account.settle(self.clock.now(), self.options.active_limit);
        account
    }

    /// Remembers what a client asked the service to add.
    pub(super) fn submitted(&self, hash: &str, sent: &[u8]) {
        self.submissions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(Submission {
                hash: hash.to_owned(),
                sent: sent.to_vec(),
            });
    }
}

/// A request as the services read it.
#[derive(Default)]
pub(super) struct Ask {
    pub(super) method: String,
    pub(super) path: String,
    pub(super) query: Vec<(String, String)>,
    pub(super) headers: HeaderMap,
    pub(super) body: Bytes,
    /// Fields of a multipart or URL-encoded form.
    pub(super) form: HashMap<String, Bytes>,
    /// Whether the body claims to be a form and is not.
    pub(super) broken_form: bool,
    pub(super) json: Option<Value>,
    /// Where the service says it is reached, for links back to it.
    pub(super) origin: String,
}

impl Ask {
    async fn read(request: Request, scheme: &str) -> Self {
        let (parts, body) = request.into_parts();
        let body = to_bytes(body, 200 << 20).await.unwrap_or_default();
        let kind = parts
            .headers
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_owned();
        let host = parts
            .headers
            .get(header::HOST)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("localhost");
        let mut ask = Self {
            method: parts.method.to_string(),
            path: parts.uri.path().to_owned(),
            query: pairs(parts.uri.query().unwrap_or_default().as_bytes()),
            headers: parts.headers.clone(),
            origin: format!("{scheme}://{host}"),
            ..Self::default()
        };
        if kind.starts_with("multipart/form-data") {
            match multipart(parts, body.clone()).await {
                Some(form) => ask.form = form,
                None => ask.broken_form = true,
            }
        } else if kind.starts_with("application/x-www-form-urlencoded") {
            ask.form = pairs(&body)
                .into_iter()
                .map(|(key, value)| (key, value.into()))
                .collect();
        } else if kind.starts_with("application/json") {
            ask.json = serde_json::from_slice(&body).ok();
        }
        ask.body = body;
        ask
    }

    /// The last value of a query parameter.
    pub(super) fn param(&self, name: &str) -> Option<&str> {
        self.query
            .iter()
            .rev()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }

    /// A form field as text.
    pub(super) fn field(&self, name: &str) -> Option<&str> {
        std::str::from_utf8(self.form.get(name)?).ok()
    }

    pub(super) fn bearer(&self) -> Option<&str> {
        self.headers
            .get(header::AUTHORIZATION)?
            .to_str()
            .ok()?
            .strip_prefix("Bearer ")
    }

    /// The harmless parameters.
    fn logged(&self) -> BTreeMap<String, String> {
        let mut params = BTreeMap::new();
        let mut keep = |key: &str, value: String| {
            if LOGGED.contains(&key) {
                params.insert(key.to_owned(), value);
            }
        };
        for (key, value) in &self.query {
            keep(key, value.clone());
        }
        for key in self.form.keys() {
            if let Some(value) = self.field(key) {
                keep(key, value.to_owned());
            }
        }
        for (key, value) in self.json.iter().filter_map(Value::as_object).flatten() {
            keep(key, value.to_string().trim_matches('"').to_owned());
        }
        if let Some((hash, _)) = self.field("magnet").and_then(content::parse_magnet) {
            params.insert("hash".to_owned(), hash);
        }
        params
    }
}

fn pairs(encoded: &[u8]) -> Vec<(String, String)> {
    form_urlencoded::parse(encoded).into_owned().collect()
}

async fn multipart(parts: Parts, body: Bytes) -> Option<HashMap<String, Bytes>> {
    let request = Request::from_parts(parts, Body::from(body));
    let mut multipart = Multipart::from_request(request, &()).await.ok()?;
    let mut form = HashMap::new();
    while let Some(field) = multipart.next_field().await.ok()? {
        let name = field.name()?.to_owned();
        // TorBox takes no file whose type is not named (seen on 2 January 2027).
        let untyped = field.file_name().is_some() && field.content_type().is_none();
        let bytes = field.bytes().await.ok()?;
        form.insert(name, if untyped { Bytes::new() } else { bytes });
    }
    Some(form)
}

/// A reply before it becomes HTTP.
pub(super) struct Reply {
    pub(super) status: u16,
    pub(super) headers: Vec<(&'static str, String)>,
    pub(super) body: Option<Value>,
}

impl Reply {
    pub(super) const fn new(status: u16, body: Option<Value>) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body,
        }
    }

    pub(super) fn json(status: u16, body: Value) -> Self {
        Self::new(status, Some(body))
    }

    /// Fills the `data` of a `TorBox` reply.
    pub(super) fn with_data(mut self, data: Value) -> Self {
        if let Some(body) = &mut self.body {
            body["data"] = data;
        }
        self
    }

    pub(super) fn with(mut self, name: &'static str, value: &impl ToString) -> Self {
        self.headers.push((name, value.to_string()));
        self
    }

    fn into_response(self) -> Response {
        let body = self.body.map(|body| body.to_string());
        let mut response = raw(self.status, "application/json", body);
        for (name, value) in self.headers {
            if let Ok(value) = HeaderValue::from_str(&value) {
                response.headers_mut().insert(name, value);
            }
        }
        response
    }
}

fn raw(status: u16, kind: &'static str, body: Option<String>) -> Response {
    let builder = Response::builder().status(status);
    match body {
        Some(body) => builder
            .header(header::CONTENT_TYPE, kind)
            .body(Body::from(body)),
        None => builder.body(Body::empty()),
    }
    .unwrap_or_default()
}

/// Something a client asked for that a document describes and this simulation does not.
/// It fails loudly, so nobody mistakes silence for support.
pub(super) fn not_modelled(what: &str) -> Reply {
    let detail = format!("the simulation does not model {what}");
    Reply::json(
        501,
        serde_json::json!({ "error": detail, "detail": detail }),
    )
}

pub(super) async fn serve(
    State(api): State<Arc<Api>>,
    ConnectInfo(wire): ConnectInfo<Wire>,
    request: Request,
) -> Response {
    let scheme = if api.options.tls.is_some() {
        "https"
    } else {
        "http"
    };
    let _inside = api.calls.enter();
    let ask = Ask::read(request, scheme).await;
    let call = match api.options.service {
        Service::TorBox => torbox::call(&ask),
        Service::RealDebrid => real_debrid::call(&ask),
    };
    let now = api.clock.now();
    let entry = {
        let mut log = api.log.lock().unwrap_or_else(PoisonError::into_inner);
        log.push(ApiRequest {
            at: now,
            call,
            method: ask.method.clone(),
            path: ask.path.clone(),
            params: ask.logged(),
            status: None,
        });
        log.len() - 1
    };

    let fault = api.faults.take(now, |wanted, _| *wanted == call);
    let work = |ask: &Ask| match api.options.service {
        Service::TorBox => torbox::answer(&api, ask),
        Service::RealDebrid => real_debrid::answer(&api, ask),
    };
    let response = match fault {
        None => work(&ask).into_response(),
        Some(ApiFault::Error(which)) => match api.options.service {
            Service::TorBox => torbox::fault(&api, &which),
            Service::RealDebrid => real_debrid::numbered_error(&which),
        }
        .into_response(),
        Some(ApiFault::Status(status)) => {
            let page = "<html><body>The service is not available</body></html>";
            raw(status, "text/html", Some(page.to_owned()))
        }
        Some(ApiFault::Throttled { retry_after }) => {
            let reply = match api.options.service {
                Service::TorBox => torbox::fault(&api, "RATE_LIMIT_EXCEEDED"),
                Service::RealDebrid => real_debrid::numbered_error("34"),
            };
            match retry_after {
                Some(seconds) => reply.with("retry-after", &seconds),
                None => reply,
            }
            .into_response()
        }
        Some(ApiFault::Slow(millis)) => {
            let reply = work(&ask);
            sleep(Duration::from_millis(millis)).await;
            reply.into_response()
        }
        Some(ApiFault::Malformed) => {
            let reply = work(&ask);
            let text = reply.body.unwrap_or(Value::Array(Vec::new())).to_string();
            let half = text.chars().take(text.chars().count() / 2).collect();
            raw(200, "application/json", Some(half))
        }
        Some(ApiFault::Empty) => {
            work(&ask);
            raw(200, "application/json", Some("{}".to_owned()))
        }
        Some(ApiFault::Hang) => std::future::pending().await,
        Some(ApiFault::NoWork) => {
            wire.cut.cancel();
            return raw(500, "text/plain", None);
        }
        Some(ApiFault::LostReply) => {
            work(&ask);
            wire.cut.cancel();
            return raw(500, "text/plain", None);
        }
    };
    if let Some(entry) = api
        .log
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get_mut(entry)
    {
        entry.status = Some(response.status().as_u16());
    }
    response
}
