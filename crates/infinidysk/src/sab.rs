//! The SABnzbd API at `/api?mode=…`, as Sonarr, Radarr and friends call it.
//!
//! Parameters come from the query string, then the form body; empty values count as absent.
//! Every response is JSON, whatever `output` asks for.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;

use axum::Router;
use axum::extract::{DefaultBodyLimit, FromRequest, Multipart, Query, Request, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::{Form, Json};
use infinidysk_core::{JobId, name::fold};
use infinidysk_db::{HistoryEntry, HistoryQuery, JobStatus, QueueEntry, now_ms};
use infinidysk_queue::import::Snapshot;
use infinidysk_queue::service::SubmissionName;
use infinidysk_queue::{Queue, Submission, service};
use jiff::tz::TimeZone;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::RwLock;
use uuid::Uuid;

use crate::arr::{Probe, Probes};
use crate::config::{
    ConfigStore, ImportStrategy, NzbUserAgent, Provider, Sab as SabSettings, Settings,
};
use crate::fetch::Fetcher;
use crate::metrics::{Metrics, ProviderServerStats};

/// The SABnzbd version we answer as. `assets/api-docs/sab.json` states it too.
pub(crate) const VERSION: &str = "4.5.1";
pub(crate) const MAX_NZB: usize = infinidysk_queue::nzb::MAX_UPLOAD;
const MAX_NAME: usize = 255;
const HISTORY_CAP: usize = 10_000;
const AUTH_WARN_EVERY_MS: i64 = 5 * 60 * 1000;
/// The modes answered, besides `config`, which is answered only with `name=speedlimit`.
/// `assets/api-docs/sab.json` documents each one.
pub(crate) const MODES: [&str; 14] = [
    "version",
    "get_config",
    "get_cats",
    "status",
    "fullstatus",
    "server_stats",
    "warnings",
    "addfile",
    "addurl",
    "queue",
    "history",
    "retry",
    "pause",
    "resume",
];
const FOLDER_GONE: &str = "Download folder no longer exists.";

pub struct Sab {
    pub queue: Arc<Queue>,
    pub config: Arc<RwLock<ConfigStore>>,
    /// Arr discovery probes our SAB calls answer.
    pub probes: Arc<Probes>,
    metrics: Option<Arc<Metrics>>,
    fetcher: Fetcher,
    last_auth_warning: AtomicI64,
}

impl Sab {
    pub fn new(
        queue: Arc<Queue>,
        config: Arc<RwLock<ConfigStore>>,
    ) -> Result<Self, reqwest::Error> {
        Ok(Self {
            queue,
            config,
            probes: Arc::default(),
            metrics: None,
            fetcher: Fetcher::new()?,
            last_auth_warning: AtomicI64::new(i64::MIN),
        })
    }

    /// Supplies the metrics store backing `mode=server_stats`.
    #[must_use]
    pub fn with_metrics(mut self, metrics: Arc<Metrics>) -> Self {
        self.metrics = Some(metrics);
        self
    }
}

/// `/sabnzbd/api` is the path under SABnzbd's default URL base, so an Arr set up for
/// SABnzbd works with its URL base left as it is.
pub fn router(state: Arc<Sab>) -> Router {
    Router::new()
        .route("/api", axum::routing::get(api).post(api))
        .route("/sabnzbd/api", axum::routing::get(api).post(api))
        .layer(DefaultBodyLimit::max(MAX_NZB))
        .with_state(state)
}

enum Fail {
    Bad(String),
    Auth(&'static str),
    Internal,
}

impl From<infinidysk_db::Error> for Fail {
    fn from(error: infinidysk_db::Error) -> Self {
        tracing::warn!(reason = %error, "SAB API request failed");
        Self::Internal
    }
}

impl IntoResponse for Fail {
    fn into_response(self) -> Response {
        let (code, error) = match self {
            Self::Bad(msg) => (StatusCode::BAD_REQUEST, msg),
            Self::Auth(msg) => (StatusCode::UNAUTHORIZED, msg.to_owned()),
            Self::Internal => (
                StatusCode::INTERNAL_SERVER_ERROR,
                "An internal server error occurred.".to_owned(),
            ),
        };
        (code, Json(json!({ "status": false, "error": error }))).into_response()
    }
}

fn bad(msg: &str) -> Fail {
    Fail::Bad(msg.to_owned())
}

#[derive(Default)]
struct Params {
    pairs: Vec<(String, String)>,
    nzb: Option<(String, Vec<u8>)>,
    /// `nzo_ids` from a JSON body.
    json_ids: Vec<String>,
}

#[derive(Deserialize)]
struct JsonIds {
    #[serde(default)]
    nzo_ids: Vec<String>,
}

impl Params {
    async fn read(req: Request) -> Result<Self, Fail> {
        let mut params = Self {
            pairs: Query::<Vec<(String, String)>>::try_from_uri(req.uri())
                .map_err(|_| bad("Invalid query string"))?
                .0,
            ..Self::default()
        };
        let kind = req
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_ascii_lowercase();
        if kind.starts_with("multipart/form-data") {
            let mut form = Multipart::from_request(req, &())
                .await
                .map_err(|_| bad("Invalid multipart body"))?;
            while let Some(field) = form
                .next_field()
                .await
                .map_err(|_| bad("Invalid multipart body"))?
            {
                let name = field.name().unwrap_or_default().to_owned();
                let file_name = field.file_name().map(str::to_owned);
                let is_nzb_file = name.eq_ignore_ascii_case("nzbFile");
                match file_name {
                    Some(file_name) if is_nzb_file || name.eq_ignore_ascii_case("name") => {
                        let data = field.bytes().await.map_err(|_| bad("Invalid nzbFile"))?;
                        if is_nzb_file || params.nzb.is_none() {
                            params.nzb = Some((file_name, Vec::from(data)));
                        }
                    }
                    _ => {
                        let value = field.text().await.map_err(|_| bad("Invalid form field"))?;
                        params.pairs.push((name, value));
                    }
                }
            }
        } else if kind.starts_with("application/x-www-form-urlencoded") {
            let Form(pairs) = Form::<Vec<(String, String)>>::from_request(req, &())
                .await
                .map_err(|_| bad("Invalid form body"))?;
            params.pairs.extend(pairs);
        } else if kind.starts_with("application/json") {
            let Json(body) = Json::<JsonIds>::from_request(req, &())
                .await
                .map_err(|_| bad("Invalid JSON body"))?;
            params.json_ids = body.nzo_ids;
        }
        Ok(params)
    }

    /// Keys match case-insensitively, like the original's request collections.
    fn get(&self, key: &str) -> Option<&str> {
        self.pairs
            .iter()
            .find(|(k, v)| k.eq_ignore_ascii_case(key) && !v.is_empty())
            .map(|(_, v)| v.as_str())
    }

    /// Every `value` token plus JSON `nzo_ids`, trimmed.
    fn values(&self) -> impl Iterator<Item = &str> {
        self.pairs
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case("value"))
            .flat_map(|(_, v)| v.split(','))
            .chain(self.json_ids.iter().map(String::as_str))
            .map(str::trim)
            .filter(|v| !v.is_empty())
    }

    fn category(&self, settings: &SabSettings) -> Option<String> {
        let cat = self.get("cat").or_else(|| self.get("category"))?;
        Some(if cat == "*" {
            settings.manual_category.clone()
        } else {
            cat.to_owned()
        })
    }

    fn search(&self) -> Option<String> {
        self.get("search")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(fold)
    }

    fn start(&self) -> Result<usize, Fail> {
        self.get("start").map_or(Ok(0), |s| {
            s.parse::<i64>()
                .map(|n| usize::try_from(n).unwrap_or(0))
                .map_err(|_| bad("Invalid start parameter"))
        })
    }

    /// `None` means unlimited.
    fn limit(&self, key: &str, msg: &str) -> Result<Option<usize>, Fail> {
        self.get(key).map_or(Ok(None), |s| {
            s.parse::<i64>()
                .map(|n| usize::try_from(n).ok().filter(|&n| n > 0))
                .map_err(|_| bad(msg))
        })
    }
}

struct Ctx {
    sab: SabSettings,
    nzb_user_agent: NzbUserAgent,
    /// Where the current import strategy hands jobs off.
    completed_dir: String,
    /// `/completed-symlinks` in the mount, where jobs without a stored path were handed off.
    links_dir: String,
}

impl Ctx {
    fn new(settings: &Settings) -> Self {
        let links_dir = format!(
            "{}/completed-symlinks",
            settings.mount.dir.trim_end_matches('/')
        );
        Self {
            sab: settings.sab.clone(),
            nzb_user_agent: settings.queue.nzb_user_agent,
            completed_dir: match settings.imports.strategy {
                ImportStrategy::Symlinks => links_dir.clone(),
                ImportStrategy::Strm => settings.imports.strm_dir.trim_end_matches('/').to_owned(),
            },
            links_dir,
        }
    }
}

async fn api(State(state): State<Arc<Sab>>, req: Request) -> Response {
    match handle(&state, req).await {
        Ok(body) => Json(body).into_response(),
        Err(fail) => fail.into_response(),
    }
}

async fn handle(state: &Sab, req: Request) -> Result<Value, Fail> {
    let header_key = req
        .headers()
        .get("x-api-key")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let probe = req.extensions().get::<Probe>().cloned();
    let p = Params::read(req).await?;
    let ctx = Ctx::new(state.config.read().await.settings());
    let mode = p.get("mode").unwrap_or_default();
    let name = p.get("name").unwrap_or_default();
    let known = MODES.contains(&mode) || (mode, name) == ("config", "speedlimit");
    if !known {
        return Err(bad("Invalid mode"));
    }
    let key = header_key.as_deref().or_else(|| p.get("apikey"));
    let unread_client = !ctx.sab.unread_api_key.0.is_empty()
        && ctx.sab.unread_api_key != ctx.sab.api_key
        && key.is_some_and(|k| same(k.as_bytes(), ctx.sab.unread_api_key.0.as_bytes()));
    if mode != "version" {
        if !(unread_client
            && (mode == "addurl" || (matches!(mode, "queue" | "history") && name.is_empty())))
        {
            authorize(state, &ctx.sab, key, mode)?;
        }
        // Arr discovery only counts a caller with the regular key.
        if !unread_client && let Some(Probe(nonce)) = probe {
            state.probes.arrived(&nonce);
        }
    }
    match (mode, name) {
        ("version", _) => Ok(json!({ "status": true, "error": null, "version": VERSION })),
        ("get_config", _) => Ok(get_config(&ctx)),
        ("get_cats", _) => {
            let cats: Vec<&str> = std::iter::once("*")
                .chain(ctx.sab.categories().filter(|c| *c != "*"))
                .collect();
            Ok(json!({ "categories": cats }))
        }
        ("status" | "fullstatus", _) => Ok(json!({ "status": {
            "completedir": ctx.completed_dir,
            "paused": state.queue.is_paused(),
            "speedlimit": "0",
            "speedlimit_abs": "0",
        }})),
        ("server_stats", _) => server_stats(state).await,
        // Application logs stay behind admin auth; keep 1.x's empty/non-destructive contract.
        ("warnings", "" | "show" | "clear") => Ok(json!({ "warnings": [] })),
        ("warnings", _) => Err(bad("Invalid name parameter; expected 'show' or 'clear'")),
        ("addfile", _) => add_file(state, &ctx, p).await,
        ("addurl", _) => add_url(state, &ctx, &p, unread_client).await,
        ("pause" | "resume", _) => {
            state
                .queue
                .set_paused(mode == "pause")
                .await
                .map_err(queue_failed)?;
            Ok(json!({ "status": true, "error": null }))
        }
        // Streaming has no download to throttle; accepted for clients that set it.
        ("config", _) => Ok(json!({ "status": true, "error": null })),
        ("queue", "delete") => delete_queue(state, &p).await,
        ("queue", "pause" | "resume") => {
            let db = state.queue.db();
            let ids = resolve_job_ids(db, p.get("value").unwrap_or_default().split(',')).await?;
            state
                .queue
                .pause_jobs(&ids, name == "pause")
                .await
                .map_err(queue_failed)?;
            let external = db.legacy_external_ids(&ids).await?;
            let ids: Vec<String> = ids
                .iter()
                .map(|id| external.get(id).cloned().unwrap_or_else(|| id.to_string()))
                .collect();
            Ok(json!({ "status": true, "error": null, "nzo_ids": ids }))
        }
        ("queue", _) => list_queue(state, &ctx, &p).await,
        ("history", "delete") => delete_history(state, &p).await,
        ("history", _) => list_history(state, &ctx, &p).await,
        ("retry", _) => retry(state, &p).await,
        _ => Err(bad("Invalid mode")),
    }
}

fn authorize(state: &Sab, sab: &SabSettings, given: Option<&str>, mode: &str) -> Result<(), Fail> {
    let fail = match given {
        None => "API Key Required",
        Some(key)
            if !sab.api_key.0.is_empty() && same(key.as_bytes(), sab.api_key.0.as_bytes()) =>
        {
            return Ok(());
        }
        Some(_) => "API Key Incorrect",
    };
    let now = now_ms();
    let last = state.last_auth_warning.load(Ordering::Relaxed);
    if now.saturating_sub(last) >= AUTH_WARN_EVERY_MS
        && state
            .last_auth_warning
            .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
    {
        tracing::warn!(
            mode,
            reason = fail,
            "SAB API request rejected; update the API key in the download client"
        );
    }
    Err(Fail::Auth(fail))
}

pub(crate) fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn get_config(ctx: &Ctx) -> Value {
    let mut categories = vec![json!({
        "name": "*", "order": 0, "pp": "3", "script": "None", "dir": "", "newzbin": "", "priority": 0,
    })];
    categories.extend(ctx.sab.categories().map(|c| {
        json!({
            "name": c, "order": 0, "pp": "", "script": "Default", "dir": c, "newzbin": "", "priority": -100,
        })
    }));
    json!({ "config": {
        "misc": {
            "complete_dir": ctx.completed_dir,
            "pre_check": 0,
            "history_retention": "",
            "history_retention_option": "all",
            "history_retention_number": 1,
        },
        "categories": categories,
        "servers": [],
    }})
}

/// SABnzbd's NZB naming: trimmed, no `.gz` or `.bz2`, ending in `.nzb`, one path segment.
pub(crate) fn nzb_file_name(raw: &str) -> Result<String, &'static str> {
    let name = raw.trim();
    let name = [".gz", ".bz2"]
        .into_iter()
        .find_map(|suffix| {
            let cut = name.len().checked_sub(suffix.len())?;
            name.get(cut..)?
                .eq_ignore_ascii_case(suffix)
                .then(|| &name[..cut])
        })
        .unwrap_or(name);
    let has_ext = name
        .len()
        .checked_sub(4)
        .and_then(|cut| name.get(cut..))
        .is_some_and(|e| e.eq_ignore_ascii_case(".nzb"));
    let name = if has_ext {
        name.to_owned()
    } else {
        format!("{name}.nzb")
    };
    if name.contains(['/', '\\', '\0']) || name == "." || name == ".." {
        return Err("NZB filename must be a single path segment.");
    }
    if name.len() > MAX_NAME {
        return Err("NZB filename exceeds the maximum name length.");
    }
    Ok(name)
}

async fn add_file(state: &Sab, ctx: &Ctx, mut p: Params) -> Result<Value, Fail> {
    let Some((form_name, raw)) = p.nzb.take() else {
        return Err(bad("Invalid nzbFile/name param"));
    };
    let name = p
        .get("nzbname")
        .filter(|n| !n.trim().is_empty())
        .unwrap_or(&form_name);
    if name.trim().is_empty() {
        return Err(bad("NZB filename could not be determined."));
    }
    let file_name = nzb_file_name(name).map_err(bad)?;
    let (priority, post_processing, category) = options(ctx, &p)?;
    let job = Submission {
        file_name: &file_name,
        category: &category,
        priority,
        post_processing,
    };
    let _writing = state.queue.db().write_permit().await;
    match state.queue.enqueue_owned(&job, raw).await {
        Ok(id) => Ok(json!({ "status": true, "error": null, "nzo_ids": [id.to_string()] })),
        Err(error) => Err(queue_failed(error)),
    }
}

/// Fetches the NZB at `name` and queues it. Like SABnzbd, it answers with a job id even
/// when the fetch or the NZB fails; that job is in history as failed with the reason.
async fn add_url(state: &Sab, ctx: &Ctx, p: &Params, unread_client: bool) -> Result<Value, Fail> {
    let Some(url) = p.get("name").map(str::trim) else {
        return Err(bad("Invalid URL"));
    };
    let (priority, post_processing, category) = options(ctx, p)?;
    let given = p.get("nzbname").filter(|n| !n.trim().is_empty());
    let given = given.map(nzb_file_name).transpose().map_err(bad)?;
    let fetched = state.fetcher.fetch(url, ctx.nzb_user_agent).await;
    // An explicit `nzbname` wins; then the first name the response suggests that is
    // valid. An invalid suggestion is skipped, never an error. SABnzbd falls back to the
    // URL's file name; we name the job by time instead (see `fetch::names`).
    let (file_name, source) = given
        .map(|name| (name, SubmissionName::Original))
        .or_else(|| {
            let fetched = fetched.as_ref().ok()?;
            fetched
                .names
                .iter()
                .find_map(|name| nzb_file_name(name).ok())
                .map(|name| (name, fetched.name_source))
        })
        .unwrap_or_else(|| {
            (
                format!("Unnamed NZB {}.nzb", now_ms()),
                SubmissionName::Unverified,
            )
        });
    let job = Submission {
        file_name: &file_name,
        category: &category,
        priority,
        post_processing,
    };
    let writing = state.queue.db().write_permit().await;
    let queued = match fetched {
        Ok(fetched) => {
            state
                .queue
                .enqueue_with_unread_consent(&job, fetched.body, unread_client, source)
                .await
        }
        Err(reason) => state.queue.refuse(&job, 0, reason, source).await,
    };
    drop(writing);
    let id = match queued {
        Ok(id) | Err(service::Error::Invalid { job: id, .. }) => id,
        Err(error) => return Err(queue_failed(error)),
    };
    Ok(json!({ "status": true, "error": null, "nzo_ids": [id.to_string()] }))
}

/// `priority`, `pp` and `cat` of an add request.
fn options(ctx: &Ctx, p: &Params) -> Result<(i16, i16, String), Fail> {
    // -2 adds the job paused.
    let priority = match p.get("priority") {
        None | Some("-100" | "0") => 0,
        Some(s @ ("-3" | "-2" | "-1" | "1" | "2")) => s.parse().unwrap_or_default(),
        Some(_) => return Err(bad("Invalid priority")),
    };
    let post_processing = match p.get("pp") {
        None | Some("-1" | "0") => 0,
        Some(s @ ("1" | "2" | "3")) => s.parse().unwrap_or_default(),
        Some(_) => return Err(bad("Invalid pp param")),
    };
    let category = p
        .category(&ctx.sab)
        .unwrap_or_else(|| ctx.sab.manual_category.clone());
    Ok((priority, post_processing, category))
}

fn queue_failed(error: service::Error) -> Fail {
    match error {
        service::Error::Nzb(_)
        | service::Error::Invalid { .. }
        | service::Error::NotInHistory
        | service::Error::NotFailed
        | service::Error::NoNzb => Fail::Bad(error.to_string()),
        error => {
            tracing::warn!(reason = %error, "SAB API queue request failed");
            Fail::Internal
        }
    }
}

fn priority_name(priority: i16) -> &'static str {
    match priority {
        -3 => "Duplicate",
        -2 => "Paused",
        -1 => "Low",
        1 => "High",
        2 => "Force",
        _ => "Normal",
    }
}

fn mib(bytes: u128) -> String {
    #[allow(clippy::cast_precision_loss)] // Display only; two decimals of MiB.
    let mib = bytes as f64 / (1024.0 * 1024.0);
    format!("{mib:.2}")
}

/// SAB's display units use powers of 1024 and one decimal from MB up.
fn sab_size(bytes: u128) -> String {
    #[allow(clippy::cast_precision_loss)] // Display only, rounded to at most one decimal.
    let mut value = bytes as f64;
    for unit in ["B", "KB", "MB", "GB", "TB"] {
        if value <= 1023.0 {
            return if matches!(unit, "B" | "KB") {
                format!("{value:.0} {unit}")
            } else {
                format!("{value:.1} {unit}")
            };
        }
        value /= 1024.0;
    }
    format!("{value:.1} PB")
}

fn remaining_bytes(bytes: u64, percent: u8) -> u128 {
    u128::from(bytes) * u128::from(100 - percent) / 100
}

fn matches_search(search: Option<&str>, job_name: &str, file_name: &str) -> bool {
    search.is_none_or(|s| fold(job_name).contains(s) || fold(file_name).contains(s))
}

fn page<T>(items: Vec<T>, start: usize, limit: Option<usize>) -> impl Iterator<Item = T> {
    items
        .into_iter()
        .skip(start)
        .take(limit.unwrap_or(usize::MAX))
}

// ponytail: `sort`/`dir` are ignored (queue order, newest history first); the download
// clients we serve never send them. Add when the UI needs server-side sorting.
async fn list_queue(state: &Sab, ctx: &Ctx, p: &Params) -> Result<Value, Fail> {
    let start = p.start()?;
    let limit = p.limit("limit", "Invalid limit parameter")?;
    let category = p.category(&ctx.sab);
    let search = p.search();
    let wanted = p.get("status").map(str::to_ascii_lowercase);
    // Progress is in start order. Use the same snapshot for status, order and sizes.
    let progress: HashMap<JobId, (usize, Snapshot)> = state
        .queue
        .progress()
        .into_iter()
        .enumerate()
        .map(|(index, (id, snapshot))| (id, (index, snapshot)))
        .collect();
    let status = |job: &QueueEntry| {
        if progress.contains_key(&job.id) {
            "Downloading"
        } else if job.paused {
            "Paused"
        } else {
            "Queued"
        }
    };
    let mut jobs = state.queue.db().queue().await?;

    // SAB totals span all pages and categories. A hold does not stop a running import.
    let mut count = 0_usize;
    let mut bytes = 0_u128;
    let mut left = 0_u128;
    let mut importing = false;
    let mut longest = None;
    for job in &jobs {
        let snapshot = progress.get(&job.id);
        if let Some((_, p)) = snapshot {
            importing = true;
            longest = longest.max(p.eta);
        } else if job.paused {
            continue;
        }
        count += 1;
        bytes += u128::from(job.total_bytes);
        left += remaining_bytes(job.total_bytes, snapshot.map_or(0, |(_, p)| p.percent));
    }
    jobs.retain(|j| {
        category.as_ref().is_none_or(|c| &j.category == c)
            && matches_search(search.as_deref(), &j.job_name, &j.file_name)
            && wanted
                .as_deref()
                .is_none_or(|w| status(j).eq_ignore_ascii_case(w))
    });
    jobs.sort_by_key(|j| progress.get(&j.id).map_or(usize::MAX, |&(index, _)| index));
    let total = jobs.len();
    let page_jobs: Vec<_> = page(jobs, start, limit).collect();
    let page_ids: Vec<JobId> = page_jobs.iter().map(|j| j.id).collect();
    let external = state.queue.db().legacy_external_ids(&page_ids).await?;
    let slots: Vec<Value> = page_jobs
        .into_iter()
        .enumerate()
        .map(|(i, j)| {
            let snapshot = progress.get(&j.id);
            let percent = snapshot.map_or(0, |(_, p)| p.percent);
            let left = remaining_bytes(j.total_bytes, percent);
            let percent = percent.to_string();
            let nzo_id = external
                .get(&j.id)
                .cloned()
                .unwrap_or_else(|| j.id.to_string());
            json!({
                "index": start + i,
                "nzo_id": nzo_id,
                "priority": priority_name(j.priority),
                "filename": j.job_name,
                "cat": j.category,
                "percentage": percent,
                "true_percentage": percent,
                "status": status(&j),
                "timeleft": time_left(snapshot.and_then(|(_, p)| p.eta)),
                "mb": mib(j.total_bytes.into()),
                "mbleft": mib(left),
                "size": sab_size(j.total_bytes.into()),
                "sizeleft": sab_size(left),
                "time_added": j.created_at / 1000,
                "unpackopts": match j.post_processing {
                    1 => "1",
                    2 => "2",
                    3 => "3",
                    _ => "0", // Includes the 1.x default (-1).
                },
                "avg_age": "-",
                "script": "None",
                "labels": [],
                "password": "",
                "mbmissing": "0.00",
                "direct_unpack": null,
                "indexer": null,
                "providers": null,
            })
        })
        .collect();
    let paused = state.queue.is_paused();
    let limit = limit.unwrap_or(0);
    let queue_status = if paused {
        "Paused"
    } else if importing {
        "Downloading"
    } else {
        "Idle"
    };
    Ok(json!({ "status": true, "error": null, "queue": {
        "version": VERSION,
        "status": queue_status,
        "paused": paused,
        "start": start,
        "limit": limit,
        "finish": start as u64 + limit as u64,
        "noofslots_total": count,
        "mb": mib(bytes),
        "mbleft": mib(left),
        "size": sab_size(bytes),
        "sizeleft": sab_size(left),
        "diskspace1": "0.00",
        "diskspace2": "0.00",
        "diskspacetotal1": "0.00",
        "diskspacetotal2": "0.00",
        "diskspace1_norm": "0 ",
        "diskspace2_norm": "0 ",
        "quota": "0 ",
        "left_quota": "0 ",
        "have_quota": false,
        "paused_all": false,
        "have_warnings": "0",
        "cache_art": "0",
        "cache_size": "0 B",
        "finishaction": null,
        "slots": slots,
        "noofslots": total,
        "speedlimit": "0",
        "speedlimit_abs": "0",
        "pause_int": "0",
        "speed": "0 ",
        "kbpersec": "0.00",
        "timeleft": time_left(longest),
    }}))
}

/// SAB's `H:MM:SS`, `D:HH:MM:SS` from a day on.
fn time_left(eta: Option<Duration>) -> String {
    let s = eta.map_or(0, |d| d.as_secs());
    let (days, h, m, s) = (s / 86_400, s % 86_400 / 3600, s % 3600 / 60, s % 60);
    if days > 0 {
        format!("{days}:{h:02}:{m:02}:{s:02}")
    } else {
        format!("{h}:{m:02}:{s:02}")
    }
}

async fn resolve_job_id(db: &infinidysk_db::Db, token: &str) -> Result<Option<JobId>, Fail> {
    let token = token.trim();
    if token.is_empty() {
        return Ok(None);
    }
    if let Ok(uuid) = Uuid::parse_str(token) {
        return Ok(Some(JobId(uuid)));
    }
    Ok(db.legacy_job_id_by_external(token).await?)
}

async fn resolve_job_ids<'a>(
    db: &infinidysk_db::Db,
    tokens: impl Iterator<Item = &'a str>,
) -> Result<Vec<JobId>, Fail> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for token in tokens {
        if let Some(id) = resolve_job_id(db, token).await?
            && seen.insert(id)
        {
            out.push(id);
        }
    }
    Ok(out)
}

async fn delete_queue(state: &Sab, p: &Params) -> Result<Value, Fail> {
    let db = state.queue.db();
    let ids = if p.values().any(|v| v.eq_ignore_ascii_case("all")) {
        let category = p
            .get("cat")
            .or_else(|| p.get("category"))
            .filter(|c| *c != "*");
        db.queue()
            .await?
            .into_iter()
            .filter(|j| category.is_none_or(|c| j.category == c))
            .map(|j| j.id)
            .collect()
    } else {
        resolve_job_ids(db, p.values()).await?
    };
    for id in ids {
        state.queue.remove_job(id).await?;
    }
    Ok(json!({ "status": true, "error": null }))
}

/// Status as reported: a completed job whose folder is gone counts as failed.
fn reported(entry: &HistoryEntry, dir: Option<&String>) -> (&'static str, String) {
    match entry.status {
        JobStatus::Completed if dir.is_some() => ("Completed", String::new()),
        JobStatus::Completed => ("Failed", FOLDER_GONE.to_owned()),
        JobStatus::Failed => ("Failed", entry.fail_message.clone().unwrap_or_default()),
    }
}

async fn list_history(state: &Sab, ctx: &Ctx, p: &Params) -> Result<Value, Fail> {
    let start = p.start()?;
    // Like `limit`-ignoring SABnzbd setups: download clients ask for a short page and then
    // miss older jobs they still track, so only the explicit `pageSize` limits.
    let limit = p
        .limit("pageSize", "Invalid pageSize parameter")?
        .unwrap_or(HISTORY_CAP)
        .min(HISTORY_CAP);
    let db = state.queue.db();
    let ids = match p.get("nzo_ids") {
        None => None,
        Some(raw) => {
            let tokens: Vec<&str> = raw
                .split(',')
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .collect();
            let mut resolved = Vec::with_capacity(tokens.len());
            let mut seen = HashSet::new();
            let mut invalid = Vec::new();
            for token in tokens {
                match resolve_job_id(db, token).await? {
                    Some(id) => {
                        if seen.insert(id) {
                            resolved.push(id);
                        }
                    }
                    None => invalid.push(token),
                }
            }
            if !invalid.is_empty() {
                let shown: Vec<String> = invalid.iter().take(5).map(|t| format!("'{t}'")).collect();
                let more = invalid.len().saturating_sub(5);
                let suffix = if more > 0 {
                    format!(" ... ({more} more)")
                } else {
                    String::new()
                };
                return Err(Fail::Bad(format!(
                    "Invalid nzo_ids parameter: {}{suffix}",
                    shown.join(", ")
                )));
            }
            Some(resolved)
        }
    };
    let failed_only = matches!(p.get("failed_only"), Some("1" | "true" | "True"));
    let wanted = if failed_only {
        Some("failed".to_owned())
    } else {
        p.get("status").map(str::to_ascii_lowercase)
    };
    let status = match wanted.as_deref() {
        None => None,
        Some("completed") => Some(JobStatus::Completed),
        Some("failed") => Some(JobStatus::Failed),
        // No job is reported as anything else.
        Some(_) => {
            return Ok(json!({ "status": true, "error": null,
                "history": { "slots": [], "noofslots": 0 } }));
        }
    };
    let category = p.category(&ctx.sab);
    let search = p.search();

    let (rows, total) = state
        .queue
        .db()
        .history_page(&HistoryQuery {
            ids: ids.as_deref(),
            category: category.as_deref(),
            search: search.as_deref(),
            status,
            failed_since: None,
            finished_after: None,
            offset: start,
            limit: Some(limit),
        })
        .await?;
    let row_ids: Vec<JobId> = rows.iter().map(|(h, _)| h.id).collect();
    let external = db.legacy_external_ids(&row_ids).await?;
    let slots: Vec<Value> = rows
        .into_iter()
        .map(|(h, dir)| {
            let (status, fail_message) = reported(&h, dir.as_ref());
            let storage = (status == "Completed").then_some(dir).flatten().map(|d| {
                h.storage
                    .clone()
                    .unwrap_or_else(|| format!("{}{}", ctx.links_dir, d.trim_prefix("/content")))
            });
            let nzo_id = external
                .get(&h.id)
                .cloned()
                .unwrap_or_else(|| h.id.to_string());
            json!({
                "nzo_id": nzo_id,
                "nzb_name": h.file_name,
                "name": h.job_name,
                "category": h.category,
                "status": status,
                "bytes": h.total_bytes,
                "storage": storage,
                "download_time": h.download_seconds,
                "completed": h.created_at / 1000,
                "fail_message": fail_message,
                "nzb_blob_id": h.nzb_blob.map(|b| b.0.to_string()),
                "indexer": null,
                "providers": null,
            })
        })
        .collect();
    Ok(json!({ "status": true, "error": null, "history": { "slots": slots, "noofslots": total } }))
}

async fn delete_history(state: &Sab, p: &Params) -> Result<Value, Fail> {
    let db = state.queue.db();
    let all = p.values().any(|v| v.eq_ignore_ascii_case("all"));
    let failed = p.values().any(|v| v.eq_ignore_ascii_case("failed"));
    let ids: Vec<JobId> = if all || failed {
        db.history_ids(!all).await?
    } else {
        resolve_job_ids(db, p.values()).await?
    };
    db.delete_history(&ids).await?;
    Ok(json!({ "status": true, "error": null }))
}

/// Queues failed jobs again from their stored NZB, as new jobs. A job that cannot be retried
/// is reported in `failed`; the call fails when none could be queued, or at once on an
/// internal error, which leaves jobs queued before it in place.
async fn retry(state: &Sab, p: &Params) -> Result<Value, Fail> {
    let db = state.queue.db();
    let ids = resolve_job_ids(db, p.values()).await?;
    if ids.is_empty() {
        return Err(bad("Missing or invalid value (nzo_id)."));
    }
    let external = db.legacy_external_ids(&ids).await?;
    let mut queued = Vec::new();
    let mut failed = Vec::new();
    for id in ids {
        match retry_one(state, id).await {
            Ok(new) => queued.push(new.to_string()),
            Err(Fail::Bad(error)) => {
                let nzo_id = external.get(&id).cloned().unwrap_or_else(|| id.to_string());
                failed.push(json!({ "nzo_id": nzo_id, "error": error }));
            }
            Err(fail) => return Err(fail),
        }
    }
    if queued.is_empty() {
        let first = failed.first().and_then(|f| f["error"].as_str());
        return Err(bad(first.unwrap_or_default()));
    }
    let single = match queued.as_slice() {
        [one] => Some(one.clone()),
        _ => None,
    };
    Ok(json!({
        "status": true,
        "error": null,
        "nzo_id": single,
        "nzo_ids": queued,
        "failed": (!failed.is_empty()).then_some(failed),
    }))
}

async fn retry_one(state: &Sab, id: JobId) -> Result<JobId, Fail> {
    state.queue.retry(id).await.map_err(queue_failed)
}

#[derive(Debug, Default, PartialEq, Eq, Serialize)]
struct ServerStatsResponse {
    total: u64,
    month: u64,
    week: u64,
    day: u64,
    servers: BTreeMap<String, ProviderServerStats>,
}

async fn server_stats(state: &Sab) -> Result<Value, Fail> {
    let now = now_ms();
    let providers = state.config.read().await.settings().providers.clone();
    let by_key = match &state.metrics {
        Some(metrics) => metrics.sab_server_stats(now, &TimeZone::system()).await?,
        None => HashMap::new(),
    };
    let response = build_server_stats(&providers, &by_key);
    serde_json::to_value(response).map_err(|_| Fail::Internal)
}

/// Returns the provider's display name for `server_stats`, or `None` when the name is
/// empty or matches its hostname (for custom providers left unnamed).
fn provider_display_label(provider: &Provider) -> Option<&str> {
    let name = provider.name.trim();
    if name.is_empty() || name.eq_ignore_ascii_case(provider.hostname.trim()) {
        return None;
    }
    Some(name)
}

fn resolve_server_key(
    metrics_key: &str,
    provider: &Provider,
    used: &mut HashMap<String, String>,
) -> String {
    let candidate = provider_display_label(provider).unwrap_or(metrics_key);
    match used.get(candidate) {
        None => {
            used.insert(candidate.to_owned(), metrics_key.to_owned());
            candidate.to_owned()
        }
        Some(existing) if existing == metrics_key => candidate.to_owned(),
        Some(_) => {
            used.insert(metrics_key.to_owned(), metrics_key.to_owned());
            metrics_key.to_owned()
        }
    }
}

fn build_server_stats(
    providers: &[Provider],
    by_key: &HashMap<String, ProviderServerStats>,
) -> ServerStatsResponse {
    let (mut total, mut month, mut week, mut day) = (0_u64, 0_u64, 0_u64, 0_u64);
    for agg in by_key.values() {
        total = total.saturating_add(agg.total);
        month = month.saturating_add(agg.month);
        week = week.saturating_add(agg.week);
        day = day.saturating_add(agg.day);
    }

    // Reserve every configured provider UUID up front so no provider's display name can
    // claim another provider's fallback UUID and overwrite its entry.
    let mut used: HashMap<String, String> = providers
        .iter()
        .map(|p| {
            let key = p.id.to_string();
            (key.clone(), key)
        })
        .collect();
    let mut servers = BTreeMap::new();
    for provider in providers {
        let metrics_key = provider.id.to_string();
        let server_key = resolve_server_key(&metrics_key, provider, &mut used);
        let stats = by_key.get(&metrics_key).cloned().unwrap_or_default();
        servers.insert(server_key, stats);
    }

    ServerStatsResponse {
        total,
        month,
        week,
        day,
        servers,
    }
}

#[cfg(test)]
mod tests {
    use jiff::Timestamp;

    use super::*;
    use crate::metrics::{ProviderCounters, aggregate_provider_stats};

    fn provider(id: Uuid, name: &str, hostname: &str, enabled: bool) -> Provider {
        Provider {
            id,
            name: name.to_owned(),
            hostname: hostname.to_owned(),
            enabled,
            ..Provider::default()
        }
    }

    fn utc_ms(iso: &str) -> i64 {
        iso.parse::<Timestamp>().unwrap().as_millisecond()
    }

    #[test]
    fn server_stats_computes_local_calendar_boundaries_including_dst() {
        // 2026-03-10 15:00 EDT (Tuesday) in America/New_York; DST started Sunday 2026-03-08.
        let tz = TimeZone::get("America/New_York").unwrap();
        let now = utc_ms("2026-03-10T19:00:00Z");
        let p_id = Uuid::now_v7();
        let providers = vec![provider(p_id, "Primary", "news.example.invalid", true)];

        // Today (Tue Mar 10 01:00 EDT = 05:00Z)
        let today_hr = utc_ms("2026-03-10T05:00:00Z");
        // Yesterday, same week (Mon Mar 9 00:00 EDT = 04:00Z)
        let mon_hr = utc_ms("2026-03-09T04:00:00Z");
        // Sunday before Monday boundary (Sun Mar 8 23:00 EDT = Mon 03:00Z, still Sun local!)
        let sun_hr = utc_ms("2026-03-09T03:00:00Z");
        // Earlier in same month, before DST (Mar 1 00:00 EST = 05:00Z)
        let mar1_hr = utc_ms("2026-03-01T05:00:00Z");
        // Previous month (Feb 28 23:00 EST = Mar 1 04:00Z, still Feb 28 local!)
        let feb28_hr = utc_ms("2026-03-01T04:00:00Z");
        // Future row past now (ignored)
        let future_hr = utc_ms("2026-03-10T21:00:00Z");

        let counters = ProviderCounters {
            // Lifetime includes pruned history (1000) + all written hourly rows (100+200+300+400+500+9999 = 11499).
            // Future row (9999) is subtracted via `future_bytes` so `total` excludes it.
            lifetime_bytes: vec![(format!("p.{p_id}.stream.bytes"), 12_499)],
            future_bytes: vec![(format!("p.{p_id}.stream.bytes"), 9999)],
            hourly: vec![
                (today_hr, format!("p.{p_id}.stream.bytes"), 100),
                (mon_hr, format!("p.{p_id}.queue.bytes"), 200),
                (sun_hr, format!("p.{p_id}.stream.bytes"), 300),
                (mar1_hr, format!("p.{p_id}.health.bytes"), 400),
                (feb28_hr, format!("p.{p_id}.stream.bytes"), 500),
                (future_hr, format!("p.{p_id}.stream.bytes"), 9999),
            ],
            // Pending delta adds to total + today without double-counting written hourly rows.
            pending_minute: now - 60_000,
            pending: HashMap::from([(format!("p.{p_id}.stream.bytes"), 50)]),
        };

        let by_key = aggregate_provider_stats(&counters, now, &tz);
        let stats = build_server_stats(&providers, &by_key);
        assert_eq!(stats.total, 2550);
        assert_eq!(stats.day, 150);
        assert_eq!(stats.week, 350);
        assert_eq!(stats.month, 1050);

        let srv = &stats.servers["Primary"];
        assert_eq!(srv.total, 2550);
        assert_eq!(srv.day, 150);
        assert_eq!(srv.week, 350);
        assert_eq!(srv.month, 1050);
        assert_eq!(
            srv.daily,
            BTreeMap::from([
                ("2026-02-28".to_owned(), 500),
                ("2026-03-01".to_owned(), 400),
                ("2026-03-08".to_owned(), 300),
                ("2026-03-09".to_owned(), 200),
                ("2026-03-10".to_owned(), 150),
            ])
        );
    }

    #[test]
    fn server_stats_handles_articles_disabled_removed_collisions_and_hostname_redaction() {
        let tz = TimeZone::UTC;
        let now = utc_ms("2026-04-15T12:00:00Z");
        let day1 = utc_ms("2026-04-14T10:00:00Z");
        let day2 = utc_ms("2026-04-15T10:00:00Z");

        let p1 = Uuid::now_v7();
        let p2 = Uuid::now_v7();
        let p_custom = Uuid::now_v7();
        let p_disabled = Uuid::now_v7();
        let p_removed = Uuid::now_v7();

        let providers = vec![
            provider(p1, "Shared", "news1.example.invalid", true),
            provider(p2, "Shared", "news2.example.invalid", true),
            // Custom provider left unnamed: Provider::resolve sets name = hostname.
            provider(p_custom, "secret.host.invalid", "secret.host.invalid", true),
            provider(p_disabled, "Disabled", "news3.example.invalid", false),
        ];

        let counters = ProviderCounters {
            lifetime_bytes: vec![
                (format!("p.{p1}.stream.bytes"), 1000),
                (format!("p.{p_removed}.stream.bytes"), 700),
            ],
            future_bytes: Vec::new(),
            hourly: vec![
                (day1, format!("p.{p1}.stream.bytes"), 400),
                (day1, format!("p.{p1}.stream.retrieved"), 8),
                (day1, format!("p.{p1}.stream.not_found"), 2),
                (day1, format!("p.{p1}.stream.cancelled"), 5),
                (day2, format!("p.{p1}.health.timeout"), 3),
                (day2, format!("p.{p_removed}.stream.bytes"), 700),
            ],
            pending_minute: 0,
            pending: HashMap::new(),
        };

        let by_key = aggregate_provider_stats(&counters, now, &tz);
        let stats = build_server_stats(&providers, &by_key);

        // Root totals include removed provider; servers map does not.
        assert_eq!(stats.total, 1700);
        assert_eq!(stats.day, 700);
        assert_eq!(stats.month, 1100);
        assert!(!stats.servers.contains_key(&p_removed.to_string()));

        // Duplicate display name falls back to UUID for the second provider.
        assert!(stats.servers.contains_key("Shared"));
        assert!(stats.servers.contains_key(&p2.to_string()));

        // Unnamed custom provider uses UUID rather than leaking hostname.
        assert!(!stats.servers.contains_key("secret.host.invalid"));
        assert!(stats.servers.contains_key(&p_custom.to_string()));

        // Disabled provider with zero traffic is included with zeros.
        assert_eq!(stats.servers["Disabled"], ProviderServerStats::default());

        // Articles exclude Cancelled; failed-only day still carries 0 in articles_success.
        let s1 = &stats.servers["Shared"];
        assert_eq!(
            s1.articles_tried,
            BTreeMap::from([("2026-04-14".to_owned(), 10), ("2026-04-15".to_owned(), 3)])
        );
        assert_eq!(
            s1.articles_success,
            BTreeMap::from([("2026-04-14".to_owned(), 8), ("2026-04-15".to_owned(), 0)])
        );

        // Exact snake_case JSON keys with no status wrapper.
        let json = serde_json::to_value(&stats).unwrap();
        assert!(json.get("status").is_none());
        assert_eq!(json["total"], 1700);
        assert_eq!(
            json["servers"]["Shared"]["articles_tried"]["2026-04-14"],
            10
        );
        assert_eq!(
            json["servers"]["Shared"]["articles_success"]["2026-04-15"],
            0
        );
    }

    #[test]
    fn server_stats_reserves_provider_uuids_before_display_names() {
        let p1 = Uuid::now_v7();
        let p2 = Uuid::now_v7();
        let providers = vec![
            // Pathological display name equal to another provider's UUID.
            provider(p1, &p2.to_string(), "news1.example.invalid", true),
            provider(p2, "", "news2.example.invalid", true),
        ];
        let by_key = HashMap::from([
            (
                p1.to_string(),
                ProviderServerStats {
                    total: 100,
                    ..ProviderServerStats::default()
                },
            ),
            (
                p2.to_string(),
                ProviderServerStats {
                    total: 200,
                    ..ProviderServerStats::default()
                },
            ),
        ]);

        let stats = build_server_stats(&providers, &by_key);
        assert_eq!(stats.servers.len(), 2);
        assert_eq!(stats.servers[&p1.to_string()].total, 100);
        assert_eq!(stats.servers[&p2.to_string()].total, 200);
    }
}

#[cfg(test)]
mod proptests {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        #[test]
        fn nzb_file_name_enforces_single_segment_and_idempotence(
            raw in prop_oneof![
                "\\PC{0,300}",
                "[a-zA-Z0-9._/\\\\ -]{0,80}(.nzb|.NZB|.gz|.bz2|.nzb.gz|.nzb.bz2)?",
            ]
        ) {
            if let Ok(name) = nzb_file_name(&raw) {
                prop_assert!(name.len() <= MAX_NAME);
                prop_assert!(name.len() >= 4 && name[name.len() - 4..].eq_ignore_ascii_case(".nzb"));
                prop_assert!(!name.contains(['/', '\\', '\0']));
                prop_assert!(name != "." && name != "..");
                prop_assert_eq!(nzb_file_name(&name), Ok(name));
            }
        }
    }
}
