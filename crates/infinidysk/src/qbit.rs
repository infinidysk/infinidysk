//! The qBittorrent-compatible API at `/qbittorrent/api/v2`, as Sonarr and Radarr call it.
//!
//! It answers the calls those two were seen to make and nothing else: any other path or
//! method is 404, and an option we cannot honor refuses the torrent. Each login of
//! `torrents.clients` has its own sessions and sees only its own jobs.
//!
//! An app reads our answers like this, which decides most of what is here:
//!
//! - Only `Fails.` with status 200 refuses a torrent well: the app takes the next release at
//!   once. Any other answer tells its user to check the settings. No answer names a reason,
//!   so each refusal is kept in the history of the torrent jobs.
//! - A failed login makes it skip its other torrents as well, so a login never fails for the
//!   state of an account or a service.
//! - After an accepted torrent failed, only a person gets it further.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use axum::Json;
use axum::Router;
use axum::body::Body;
use axum::extract::{DefaultBodyLimit, Request, State};
use axum::http::request::Parts;
use axum::http::{Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use infinidysk_core::{InfoHash, JobId, torrent};
use infinidysk_db::torrents::{TorrentJob, TorrentOrigin, TorrentState};
use infinidysk_db::{Db, now_ms};
use infinidysk_nntp::spawn_named;
use infinidysk_queue::torrents::{Input, NewTorrent, SubmitError, Submitted, Torrents};
use infinidysk_queue::{Queue, names};
use serde_json::{Value, json};
use tokio::sync::{RwLock, oneshot};
use uuid::Uuid;

use crate::arr::{Discovery, Probe};
use crate::auth;
use crate::config::{ConfigStore, TorrentClient};

pub(crate) mod api;
mod form;
mod sessions;

use form::{BadForm, Form};
use sessions::Sessions;

/// Where the API lives, also behind a reverse proxy that adds a prefix.
pub(crate) const BASE: &str = "/qbittorrent";
/// The Web API version we answer as: that of the client Sonarr and Radarr were traced with.
const API_VERSION: &str = "2.11.4";
/// What the apps read as "unknown". Tools that clear stalled downloads read it as stalled.
const NO_ETA: u64 = 8_640_000;
/// The time left while nobody knows it: the service has not started or names no speed.
const UNKNOWN_ETA: u64 = 60 * 60;
/// Reading a few bytes and writing the folder takes seconds.
const CHECKING_ETA: u64 = 60;

const MAX_LOGIN: usize = 4_000;
/// `delete` and `setCategory` name the jobs by hash.
const MAX_FORM: usize = 1_000_000;
/// The largest torrent file, and the fields around it.
const MAX_ADD: usize = torrent::MAX_TORRENT_BYTES + 200_000;
const MAX_CATEGORY: usize = 255;
/// Categories one client can make.
const MAX_CATEGORIES: usize = 200;
/// Config key of the categories clients made, as `{"<client id>": ["tv"]}`.
const CATEGORIES_KEY: &str = "torrents.categories";
const LOGIN_WARN_EVERY_MS: i64 = 5 * 60 * 1000;

/// How soon discovery looks again for the Arr behind a login, at first and in the end.
const LOOK_AGAIN: Duration = Duration::from_mins(1);
const LOOK_SELDOM: Duration = Duration::from_hours(1);
/// Callers of a login to remember; a container gets a new address now and then.
const MAX_CALLERS: usize = 32;

const REFUSED: &str = "Fails.";

/// See the [module](self).
pub struct Qbit {
    torrents: Arc<Torrents>,
    queue: Arc<Queue>,
    config: Arc<RwLock<ConfigStore>>,
    discovery: Arc<Discovery>,
    sessions: Mutex<Sessions>,
    calls: Mutex<HashMap<Uuid, Calls>>,
    /// Orders changes of [`CATEGORIES_KEY`].
    categories: tokio::sync::Mutex<()>,
    last_login_warning: AtomicI64,
}

/// What is known of a client's calls since this app started.
struct Calls {
    /// Unix milliseconds of the last one.
    last: i64,
    /// Who signed in with it.
    callers: HashSet<auth::throttle::Client>,
    /// Whether something points to another app since the Arrs were last looked at for it: a
    /// new caller or a new category.
    news: bool,
    /// When that look was, and how long to wait for the next while no Arr uses the login.
    looked: Option<Instant>,
    pause: Duration,
    /// Whether it added a torrent while no Arr was known to use it.
    added: bool,
}

impl Default for Calls {
    fn default() -> Self {
        Self {
            last: 0,
            callers: HashSet::new(),
            news: false,
            looked: None,
            pause: LOOK_AGAIN,
            added: false,
        }
    }
}

/// Why a torrent was not taken.
enum Refusal {
    /// The job worker told why, see [`refusal`].
    Kept,
    /// The call itself makes no sense.
    Asked(String),
    Db(infinidysk_db::Error),
}

impl From<infinidysk_db::Error> for Refusal {
    fn from(error: infinidysk_db::Error) -> Self {
        Self::Db(error)
    }
}

/// What an app submitted.
enum Given {
    Magnet(String),
    File(Vec<u8>),
}

impl Given {
    fn input(&self) -> Input<'_> {
        match self {
            Self::Magnet(link) => Input::Magnet(link),
            Self::File(bytes) => Input::File(bytes),
        }
    }
}

pub fn router(state: Arc<Qbit>) -> Router {
    Router::new()
        .route(BASE, any(|| async { StatusCode::NOT_FOUND }))
        .route("/qbittorrent/{*call}", any(serve))
        // Each call has its own limit.
        .layer(DefaultBodyLimit::disable())
        .with_state(state)
}

/// Every call goes through here, so whatever is not named is 404.
async fn serve(State(qbit): State<Arc<Qbit>>, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    let path = parts.uri.path().to_owned();
    let Some(call) = path
        .strip_prefix(BASE)
        .and_then(|p| p.strip_prefix("/api/v2/"))
    else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let get = parts.method == Method::GET;
    let post = parts.method == Method::POST;
    if post && call == "auth/login" {
        return qbit.login(parts, body).await;
    }
    let known = match call {
        "app/webapiVersion"
        | "app/preferences"
        | "torrents/info"
        | "torrents/properties"
        | "torrents/categories" => get,
        "torrents/createCategory"
        | "torrents/add"
        | "torrents/setCategory"
        | "torrents/delete"
        | "torrents/setForceStart"
        | "torrents/topPrio" => post,
        _ => false,
    };
    if !known {
        return StatusCode::NOT_FOUND.into_response();
    }
    // The apps log in again when they read this.
    let Some(client) = qbit.session(&parts).await else {
        return (StatusCode::FORBIDDEN, "Forbidden").into_response();
    };
    // Discovery causes a probe's calls itself.
    if parts.extensions.get::<Probe>().is_none() {
        qbit.called(client.id, call == "torrents/add");
    }
    let answer = match call {
        "app/webapiVersion" => Ok(API_VERSION.into_response()),
        "app/preferences" => Ok(qbit.preferences().await),
        "torrents/info" => qbit.info(&client, &parts).await,
        "torrents/properties" => qbit.properties(&client, &parts).await,
        "torrents/categories" => qbit.list_categories(&client).await,
        "torrents/add" => return qbit.add(client, parts, body).await,
        // An app sends one of these after an add, by its setting for the priority. Nothing
        // waits in a queue here, and a client without one answers so.
        "torrents/setForceStart" => Ok(StatusCode::OK.into_response()),
        "torrents/topPrio" => {
            Ok((StatusCode::CONFLICT, "Torrents are not queued here.").into_response())
        }
        change => match Form::read(parts, body, MAX_FORM).await {
            Ok(form) => qbit.change(change, &client, &form).await,
            Err(error) => Ok(error.into_response()),
        },
    };
    answer.unwrap_or_else(|error: infinidysk_db::Error| failed(&error))
}

fn failed(error: &infinidysk_db::Error) -> Response {
    tracing::warn!(reason = %error, "torrent client request failed");
    StatusCode::INTERNAL_SERVER_ERROR.into_response()
}

impl IntoResponse for BadForm {
    fn into_response(self) -> Response {
        let status = match self {
            Self::TooLarge => StatusCode::PAYLOAD_TOO_LARGE,
            Self::Malformed => StatusCode::BAD_REQUEST,
        };
        (status, self.to_string()).into_response()
    }
}

fn query_pairs(parts: &Parts) -> Vec<(String, String)> {
    axum::extract::Query::<Vec<(String, String)>>::try_from_uri(&parts.uri)
        .map_or_else(|_| Vec::new(), |query| query.0)
}

/// The hashes of a `hash|hash` list; `None` when one is no hash, as in `all`.
fn hashes(list: &str) -> Option<BTreeSet<InfoHash>> {
    list.split('|')
        .filter(|hash| !hash.is_empty())
        .map(|hash| hash.parse().ok())
        .collect()
}

impl Qbit {
    pub fn new(
        torrents: Arc<Torrents>,
        queue: Arc<Queue>,
        config: Arc<RwLock<ConfigStore>>,
        discovery: Arc<Discovery>,
    ) -> Self {
        Self {
            torrents,
            queue,
            config,
            discovery,
            sessions: Mutex::default(),
            calls: Mutex::default(),
            categories: tokio::sync::Mutex::default(),
            last_login_warning: AtomicI64::new(i64::MIN),
        }
    }

    fn db(&self) -> &Db {
        self.queue.db()
    }

    fn sessions(&self) -> MutexGuard<'_, Sessions> {
        self.sessions.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn calls(&self) -> MutexGuard<'_, HashMap<Uuid, Calls>> {
        self.calls.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Notes a call of `client`. An Arr that was just set up is found by its first calls, not
    /// at the next hourly look: until it is known, nobody can tell whose files its jobs are,
    /// or that it shares a login. The first torrent does not wait for the next look: the import
    /// can follow within seconds, and an Arr nobody knows sends no event of it.
    fn called(&self, client: Uuid, adds: bool) {
        let now = Instant::now();
        let known = !self.discovery.torrent_users(client).is_empty();
        let mut calls = self.calls();
        let seen = calls.entry(client).or_default();
        seen.last = now_ms();
        if known {
            seen.pause = LOOK_AGAIN;
        }
        let first = adds && !known && !std::mem::replace(&mut seen.added, true);
        let pause = if seen.news { LOOK_AGAIN } else { seen.pause };
        let waits = known && !seen.news || seen.looked.is_some_and(|at| now - at < pause);
        if waits && !first {
            return;
        }
        // An app that is no Arr of the settings is never found, so ask less and less.
        if !seen.news && !first {
            seen.pause = (seen.pause * 2).min(LOOK_SELDOM);
        }
        seen.looked = Some(now);
        seen.news = false;
        drop(calls);
        self.discovery.rediscover();
    }

    /// Makes the last look for the Arr of `client` `by` older.
    #[cfg(test)]
    pub(crate) fn shift(&self, client: Uuid, by: Duration) {
        if let Some(seen) = self.calls().get_mut(&client) {
            seen.looked = seen.looked.and_then(|at| at.checked_sub(by));
        }
    }

    /// Notes that `caller` signed in as `client`. Its next call looks for its Arr.
    fn signed_in(&self, client: Uuid, caller: auth::throttle::Client) {
        let mut calls = self.calls();
        let seen = calls.entry(client).or_default();
        seen.last = now_ms();
        if seen.callers.len() >= MAX_CALLERS {
            seen.callers.clear();
        }
        seen.news |= seen.callers.insert(caller);
        drop(calls);
    }

    // --- Logging in

    /// `Ok.` with a session, or `Fails.`. Only the credentials decide: an account that is
    /// suspended refuses torrents, not logins.
    async fn login(&self, parts: Parts, body: Body) -> Response {
        let (headers, extensions) = (parts.headers.clone(), parts.extensions.clone());
        let form = match Form::read(parts, body, MAX_LOGIN).await {
            Ok(form) => form,
            Err(error) => return error.into_response(),
        };
        let username = form.text("username").unwrap_or_default();
        let password = form.text("password").unwrap_or_default();
        let store = self.config.read().await;
        let caller = auth::caller(store.settings(), &headers, &extensions);
        let clients = store.settings().torrents.clients.clone();
        drop(store);
        let sid = self
            .sessions()
            .log_in(caller, &clients, &username, &password, Instant::now());
        match sid {
            Ok((sid, client)) => {
                match extensions.get::<Probe>() {
                    Some(Probe(nonce)) => self.discovery.probes().logged_in(nonce, client),
                    None => self.signed_in(client, caller),
                }
                (
                    [(
                        header::SET_COOKIE,
                        format!("SID={sid}; HttpOnly; SameSite=Strict; path=/"),
                    )],
                    "Ok.",
                )
                    .into_response()
            }
            Err(refused) => {
                self.warn_login(&caller, refused);
                // Not why: unknown names are blocked together, so that tells which exist.
                REFUSED.into_response()
            }
        }
    }

    /// One warning now and then: an app with a wrong password tries every minute. The
    /// username stays out, as it can be a private name.
    fn warn_login(&self, caller: &auth::throttle::Client, refused: sessions::Refused) {
        let now = now_ms();
        let last = self.last_login_warning.load(Ordering::Relaxed);
        if now.saturating_sub(last) >= LOGIN_WARN_EVERY_MS
            && self
                .last_login_warning
                .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
        {
            tracing::warn!(
                %caller,
                reason = %refused,
                "torrent client login rejected; check the username and password in the download client"
            );
        }
    }

    /// The client of the session a request belongs to, as the settings are now.
    async fn session(&self, parts: &Parts) -> Option<TorrentClient> {
        let sid = auth::cookie(&parts.headers, "SID")?;
        let store = self.config.read().await;
        self.sessions()
            .client(sid, &store.settings().torrents.clients, Instant::now())
            .cloned()
    }

    // --- What the apps read

    /// An app refuses a client that has no DHT, for magnet links, or that removes torrents
    /// by itself.
    async fn preferences(&self) -> Response {
        let save_path = self.config.read().await.settings().completed_dir();
        Json(json!({
            "save_path": save_path,
            "dht": true,
            "queueing_enabled": false,
            "max_ratio_enabled": false,
            "max_ratio": -1,
            "max_seeding_time_enabled": false,
            "max_seeding_time": -1,
            "max_inactive_seeding_time_enabled": false,
            "max_inactive_seeding_time": -1,
            // Stop, not remove.
            "max_ratio_act": 0,
        }))
        .into_response()
    }

    async fn info(
        &self,
        client: &TorrentClient,
        parts: &Parts,
    ) -> Result<Response, infinidysk_db::Error> {
        let asked = query_pairs(parts);
        // A filter we ignore would show jobs that were not asked for.
        if asked.iter().any(|(name, _)| name != "category") {
            return Ok((StatusCode::BAD_REQUEST, "Only category can be asked for.").into_response());
        }
        let category = asked.into_iter().next().map(|(_, category)| category);
        let root = self.config.read().await.settings().completed_dir();
        let rows: Vec<Value> = self
            .db()
            .client_torrents(client.id)
            .await?
            .iter()
            .filter(|job| category.as_ref().is_none_or(|c| *c == job.category))
            .map(|job| self.row(job, &root))
            .collect();
        Ok(Json(rows).into_response())
    }

    fn row(&self, job: &TorrentJob, root: &str) -> Value {
        let live = self.torrents.live(job.id);
        let state = shown_state(job, self.torrents.is_paused());
        let progress = progress(job);
        let (save_path, content_path) = paths(job, root);
        json!({
            "hash": job.info_hash.to_string(),
            "name": job.name,
            "category": job.category,
            "state": state,
            "size": job.total_bytes,
            "total_size": job.total_bytes,
            "completed": job.done_bytes,
            "progress": progress,
            "eta": eta(job, state, live.speed, now_ms()),
            "dlspeed": if state == DOWNLOADING { live.speed } else { 0 },
            "num_seeds": live.seeds,
            "save_path": save_path,
            "content_path": content_path,
            // Nothing is shared from here, and a limit of 0 is met: the app may remove it.
            "ratio": 0,
            "ratio_limit": 0,
            "seeding_time": 0,
            "seeding_time_limit": -2,
            "inactive_seeding_time_limit": -2,
            "added_on": job.created_at / 1000,
            "completion_on": match job.state {
                TorrentState::Completed => job.finished_at.unwrap_or(job.updated_at) / 1000,
                _ => -1,
            },
            "last_activity": job.updated_at / 1000,
        })
    }

    async fn properties(
        &self,
        client: &TorrentClient,
        parts: &Parts,
    ) -> Result<Response, infinidysk_db::Error> {
        let hash = query_pairs(parts)
            .into_iter()
            .find(|(name, _)| name == "hash")
            .and_then(|(_, hash)| hash.parse().ok());
        let job = match hash {
            Some(hash) => self.db().offered_torrent(Some(client.id), hash).await?,
            None => None,
        };
        let Some(job) = job else {
            return Ok(StatusCode::NOT_FOUND.into_response());
        };
        let root = self.config.read().await.settings().completed_dir();
        Ok(Json(json!({
            "hash": job.info_hash.to_string(),
            "name": job.name,
            "save_path": paths(&job, &root).0,
            "total_size": job.total_bytes,
            "seeding_time": 0,
            "share_ratio": 0,
            "addition_date": job.created_at / 1000,
        }))
        .into_response())
    }

    async fn list_categories(
        &self,
        client: &TorrentClient,
    ) -> Result<Response, infinidysk_db::Error> {
        let jobs = self.db().client_torrents(client.id).await?;
        let categories = self.categories_of(client.id, &jobs).await?;
        let root = self.config.read().await.settings().completed_dir();
        let list: serde_json::Map<String, Value> = categories
            .into_iter()
            .map(|name| {
                let save_path = format!("{root}/{}", folder(&name));
                (name.clone(), json!({ "name": name, "savePath": save_path }))
            })
            .collect();
        Ok(Json(list).into_response())
    }

    /// The categories `client` can use: those it made, and those of `jobs`, all it has.
    async fn categories_of(
        &self,
        client: Uuid,
        jobs: &[TorrentJob],
    ) -> Result<BTreeSet<String>, infinidysk_db::Error> {
        let made = self.made_categories().await?.remove(&client);
        let mut categories = made.unwrap_or_default();
        categories.extend(jobs.iter().map(|job| job.category.clone()));
        categories.remove("");
        Ok(categories)
    }

    async fn made_categories(
        &self,
    ) -> Result<HashMap<Uuid, BTreeSet<String>>, infinidysk_db::Error> {
        let config = self.db().config().await?;
        Ok(config
            .into_iter()
            .find(|(key, _)| key == CATEGORIES_KEY)
            .and_then(|(_, value)| serde_json::from_str(&value).ok())
            .unwrap_or_default())
    }

    // --- What the apps change

    async fn change(
        &self,
        call: &str,
        client: &TorrentClient,
        form: &Form,
    ) -> Result<Response, infinidysk_db::Error> {
        let refuse = |status: StatusCode, why: &'static str| Ok((status, why).into_response());
        let category = form.text("category").unwrap_or_default();
        if call == "torrents/createCategory" {
            if names::sanitize(&category).is_none() || category.len() > MAX_CATEGORY {
                return refuse(StatusCode::BAD_REQUEST, "This name cannot be a category.");
            }
            let root = self.config.read().await.settings().completed_dir();
            let own = format!("{root}/{}", folder(&category));
            if form
                .text("savePath")
                .is_some_and(|path| !path.is_empty() && path.trim_end_matches('/') != own)
            {
                return refuse(StatusCode::CONFLICT, "The folder of a category is fixed.");
            }
            return self.make_category(client, category).await;
        }
        let Some(hashes) = form.text("hashes").as_deref().and_then(hashes) else {
            return refuse(StatusCode::BAD_REQUEST, "Name the torrents by their hash.");
        };
        let all = self.db().client_torrents(client.id).await?;
        let jobs: Vec<&TorrentJob> = all
            .iter()
            .filter(|job| hashes.contains(&job.info_hash))
            .collect();
        let ids: Vec<JobId> = jobs.iter().map(|job| job.id).collect();
        if call == "torrents/delete" {
            // Both Arrs of a shared login see every job, so nobody knows whose this one is.
            if self.shared_by(client).is_some() && jobs.iter().any(|job| job.state.is_active()) {
                return refuse(
                    StatusCode::CONFLICT,
                    "Another app uses this login too. Only finished torrents can be removed.",
                );
            }
            // The files stay whatever `deleteFiles` says: the library link the app just made
            // leads to them. A torrent that is not in the list is gone already.
            let _writing = self.db().write_permit().await;
            self.torrents.detach(client.id, &ids).await?;
            return Ok(StatusCode::OK.into_response());
        }
        if !category.is_empty()
            && !self
                .categories_of(client.id, &all)
                .await?
                .contains(&category)
        {
            return refuse(StatusCode::CONFLICT, "This category does not exist.");
        }
        let _writing = self.db().write_permit().await;
        self.db()
            .set_torrent_category(&ids, &category, now_ms())
            .await?;
        Ok(StatusCode::OK.into_response())
    }

    async fn make_category(
        &self,
        client: &TorrentClient,
        category: String,
    ) -> Result<Response, infinidysk_db::Error> {
        let clients: BTreeSet<Uuid> = {
            let store = self.config.read().await;
            store
                .settings()
                .torrents
                .clients
                .iter()
                .map(|c| c.id)
                .collect()
        };
        let _order = self.categories.lock().await;
        let mut made = self.made_categories().await?;
        made.retain(|id, _| clients.contains(id));
        let own = made.entry(client.id).or_default();
        if own.len() >= MAX_CATEGORIES && !own.contains(&category) {
            return Ok((StatusCode::CONFLICT, "There are too many categories.").into_response());
        }
        // The apps look for the folder and warn while it is missing.
        if let Err(error) = self.queue.add_categories(&[&category]).await {
            tracing::warn!(reason = %error, "could not create the folder of a torrent category");
        }
        if own.insert(category) {
            let made = serde_json::to_string(&made)
                .map_err(|_| infinidysk_db::Error::Corrupt("torrent categories"))?;
            let _writing = self.db().write_permit().await;
            self.db()
                .write_config(&[(CATEGORIES_KEY, &made)], &[])
                .await?;
            // Its next call looks for its Arr. Behind a reverse proxy all apps have one address.
            self.calls().entry(client.id).or_default().news = true;
        }
        Ok(StatusCode::OK.into_response())
    }

    /// `Ok.` once a job exists, `Fails.` for every refusal. Waits up to 20 seconds, see
    /// [`Torrents::submit`].
    async fn add(self: Arc<Self>, client: TorrentClient, parts: Parts, body: Body) -> Response {
        let (reply, answer) = oneshot::channel();
        // In a task of its own, because this future ends when the app hangs up.
        spawn_named("torrent-add", async move {
            let taken = match Form::read(parts, body, MAX_ADD).await {
                Ok(form) => self.take(&client, form).await,
                Err(error) => Err(Refusal::Asked(error.to_string())),
            };
            let answer = match &taken {
                Ok(_) => "Ok.".into_response(),
                Err(Refusal::Kept) => REFUSED.into_response(),
                Err(Refusal::Asked(reason)) => {
                    tracing::warn!(client = %client.id, %reason, "torrent refused");
                    REFUSED.into_response()
                }
                Err(Refusal::Db(error)) => failed(error),
            };
            // An app that hung up counts the grab as failed and takes another release.
            if reply.send(answer).is_err()
                && let Ok(taken) = taken
            {
                let job = taken.job.id;
                match self.torrents.take_back(client.id, &taken).await {
                    Ok(true) => tracing::warn!(%job,
                        reason = "the app stopped waiting for the answer", "torrent cancelled"),
                    Ok(false) => {}
                    Err(error) => {
                        tracing::warn!(%job, reason = %error, "could not cancel a torrent");
                    }
                }
            }
        });
        answer
            .await
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
    }

    async fn take(&self, client: &TorrentClient, form: Form) -> Result<Submitted, Refusal> {
        let category = form.text("category").unwrap_or_default();
        if category.len() > MAX_CATEGORY || category.contains(char::is_control) {
            return Err(Refusal::Asked(
                "its category cannot be used as a name".to_owned(),
            ));
        }
        let given = given(&form)?;
        let root = self.config.read().await.settings().completed_dir();
        let own = format!("{root}/{}", folder(&category));
        let new = NewTorrent {
            input: given.input(),
            origin: TorrentOrigin::Client,
            client: Some(client.id),
            arr_instance: self.discovery.arr_of(client.id),
            account: client.account,
            downloads: client.downloads,
            category: &category,
            selection: None,
        };
        if let Some(reason) = self.shared_by(client).or_else(|| unmet(&form, &own)) {
            return Err(refusal(self.torrents.refuse(new, reason).await));
        }
        let taken = self.torrents.submit(new).await.map_err(refusal)?;
        let job = &taken.job;
        // The app looks for its download in the category it asked for, and would wait for one
        // that is not there or never finishes.
        // Its files can go without its folder.
        let ended = match job.state {
            TorrentState::Failed => true,
            TorrentState::Completed if taken.existing => {
                let files = self.queue.db().torrent_job_files(job.id).await;
                files.map_err(Refusal::Db)?.is_empty()
            }
            _ => false,
        };
        if taken.existing && (job.category != category || ended) {
            let reason = "This torrent is already in another category, has failed or lost its \
                          files. Remove it there first.";
            let refused = self.torrents.refuse(new, reason.to_owned()).await;
            return Err(refusal(refused));
        }
        Ok(taken)
    }

    /// Why nothing is taken from a login that several Arrs use, naming them.
    fn shared_by(&self, client: &TorrentClient) -> Option<String> {
        // By name. An Arr can have several download clients with this login.
        let mut users = self.discovery.torrent_users(client.id);
        users.dedup_by_key(|user| user.arr);
        (users.len() > 1).then(|| {
            let names: Vec<&str> = users.iter().map(|user| &*user.name).collect();
            format!(
                "{} use the same login, so each would take the downloads of the others. Every \
                 torrent is refused until each has its own.",
                names.join(" and ")
            )
        })
    }
}

/// Why the job worker did not take a torrent. It logged the reason, and kept it in the
/// history where it could.
fn refusal(error: SubmitError) -> Refusal {
    match error {
        SubmitError::Db(error) => Refusal::Db(error),
        SubmitError::Refused { .. }
        | SubmitError::Invalid(_)
        | SubmitError::Conflict(_)
        | SubmitError::Blob(_) => Refusal::Kept,
    }
}

/// The one torrent of an add.
fn given(form: &Form) -> Result<Given, Refusal> {
    let links = form.text("urls").unwrap_or_default();
    let mut links = links.lines().map(str::trim).filter(|link| !link.is_empty());
    let mut files = form.files("torrents");
    let one = match (links.next(), files.next()) {
        (Some(link), None) => Given::Magnet(link.to_owned()),
        (None, Some(file)) => Given::File(file.to_vec()),
        (None, None) => return Err(Refusal::Asked("no torrent was sent".to_owned())),
        (Some(_), Some(_)) => return Err(Refusal::Asked(SEVERAL.to_owned())),
    };
    if links.next().is_some() || files.next().is_some() {
        return Err(Refusal::Asked(SEVERAL.to_owned()));
    }
    Ok(one)
}

const SEVERAL: &str = "send one torrent at a time";

/// What an add asks for that we cannot do, as a sentence for the person who set it up.
/// `own` is the folder of its category.
fn unmet(form: &Form, own: &str) -> Option<String> {
    let positive = |name: &str| {
        form.text(name)
            .and_then(|value| value.trim().parse::<f64>().ok())
            .is_some_and(|limit| limit > 0.0)
    };
    if positive("ratioLimit")
        || positive("seedingTimeLimit")
        || positive("inactiveSeedingTimeLimit")
    {
        return Some(
            "The app asks to seed this torrent, and infinidysk never seeds. Remove the seed ratio \
             and seed time from this indexer in the app."
                .to_owned(),
        );
    }
    let on = |name: &str| {
        form.text(name)
            .is_some_and(|v| v.eq_ignore_ascii_case("true"))
    };
    if on("stopped") || on("paused") {
        return Some(
            "The app asks to add torrents stopped. Set Initial State to Start in the download \
             client of the app."
                .to_owned(),
        );
    }
    let elsewhere = form
        .text("savepath")
        .is_some_and(|path| !path.is_empty() && path.trim_end_matches('/') != own);
    (elsewhere || form.text("rename").is_some_and(|name| !name.is_empty())).then(|| {
        "The app asks for another folder or name than infinidysk uses for this category.".to_owned()
    })
}

/// The folder of a category, as the job worker names it.
pub(crate) fn folder(category: &str) -> String {
    names::sanitize(category).unwrap_or_else(|| "default".to_owned())
}

/// The folder a job's own folder is in, and that folder once it exists. The apps refuse to
/// import when the two are the same.
fn paths(job: &TorrentJob, root: &str) -> (String, String) {
    let published = job.storage.as_deref().map(|dir| dir.trim_end_matches('/'));
    match published.and_then(|dir| Some((dir.rsplit_once('/')?.0, dir))) {
        Some((parent, dir)) => (parent.to_owned(), dir.to_owned()),
        None => (format!("{root}/{}", folder(&job.category)), String::new()),
    }
}

const DOWNLOADING: &str = "downloading";

/// `metaDL` and `stalledDL` make an app warn, and it imports in every finished state, so a
/// job says it is finished only once its files were read through their own path.
const fn shown_state(job: &TorrentJob, all_paused: bool) -> &'static str {
    match job.state {
        TorrentState::Completed => "stoppedUP",
        TorrentState::Failed | TorrentState::Cancelled => "error",
        _ if job.paused || all_paused => "stoppedDL",
        TorrentState::Verifying | TorrentState::Publishing => "checkingDL",
        TorrentState::Submitted
        | TorrentState::Adding
        | TorrentState::Resolving
        | TorrentState::Downloading => DOWNLOADING,
    }
}

/// From 0 to 1. The service has everything once the files are being checked.
fn progress(job: &TorrentJob) -> f64 {
    match job.state {
        TorrentState::Verifying | TorrentState::Publishing | TorrentState::Completed => 1.0,
        _ if job.total_bytes == 0 => 0.0,
        #[allow(clippy::cast_precision_loss)] // Shown with a few digits.
        _ => (job.done_bytes as f64 / job.total_bytes as f64).min(1.0),
    }
}

/// Seconds left, never [`NO_ETA`] while a job is worked on.
fn eta(job: &TorrentJob, state: &str, speed: u64, now: i64) -> u64 {
    if state == "checkingDL" {
        return CHECKING_ETA;
    }
    if state != DOWNLOADING {
        return NO_ETA;
    }
    let left = job.total_bytes.saturating_sub(job.done_bytes);
    // Without a speed from the service, the time so far tells it.
    let spent = u64::try_from((now - job.created_at) / 1000).unwrap_or(0);
    let speed = if speed > 0 {
        speed
    } else {
        job.done_bytes / spent.max(1)
    };
    if speed == 0 || job.total_bytes == 0 {
        return UNKNOWN_ETA;
    }
    (left / speed).clamp(1, NO_ETA - 1)
}

/// How long a login may be idle.
const SESSION: Duration = Duration::from_hours(1);

#[cfg(test)]
pub(crate) mod tests;
