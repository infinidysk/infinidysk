//! The torrent jobs. NZB jobs keep their own routes, and neither list shows the other.
//!
//! What a person submits here can name trackers with a personal key. It never reaches an
//! answer or a log line: an answer names a torrent by its name or by its place in the request.

use std::collections::HashMap;
use std::sync::Arc;

use axum::Json;
use axum::extract::multipart::MultipartError;
use axum::extract::{Multipart, Path, Query, State};
use axum::http::StatusCode;
use bytes::Bytes;
use futures_util::future::join_all;
use infinidysk_core::JobId;
use infinidysk_core::torrent::Manifest;
use infinidysk_db::now_ms;
use infinidysk_db::torrents::{
    AccountState, DebridAccount, TorrentJob, TorrentList, TorrentOrigin, TorrentQuery,
    TorrentState as Stored,
};
use infinidysk_queue::torrents::{Input, NewTorrent, SubmitError};
use serde::{Deserialize, Serialize};
use utoipa::{IntoParams, ToSchema};
use uuid::Uuid;

use super::queue::Paused;
use super::{Admin, ApiError, DEFAULT_PAGE, Fail, MAX_PAGE};
use crate::config::{DebridService, Settings};

/// Torrents one request may add. Each waits up to 20 seconds for its service, all at once.
const MAX_ADDED: usize = 50;
/// The largest request: many torrent files, of which each may have 10 MB.
pub(super) const MAX_UPLOAD: usize = 100_000_000;
/// Files of a torrent one answer lists.
const MAX_FILES: usize = 1000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum TorrentState {
    /// Stored. Nothing was sent to the service yet.
    Submitted,
    /// The torrent was sent. Its result may be unknown.
    Adding,
    /// The service has the torrent, but its files are not known or not chosen.
    Resolving,
    /// The service is fetching it.
    Downloading,
    /// infinidysk reads parts of every file before it publishes them.
    Verifying,
    /// The files are being added to the library.
    Publishing,
    Completed,
    /// It needs a person or a retry.
    Failed,
    /// Removed before it was published.
    Cancelled,
}

impl From<Stored> for TorrentState {
    fn from(state: Stored) -> Self {
        match state {
            Stored::Submitted => Self::Submitted,
            Stored::Adding => Self::Adding,
            Stored::Resolving => Self::Resolving,
            Stored::Downloading => Self::Downloading,
            Stored::Verifying => Self::Verifying,
            Stored::Publishing => Self::Publishing,
            Stored::Completed => Self::Completed,
            Stored::Failed => Self::Failed,
            Stored::Cancelled => Self::Cancelled,
        }
    }
}

impl From<TorrentState> for Stored {
    fn from(state: TorrentState) -> Self {
        match state {
            TorrentState::Submitted => Self::Submitted,
            TorrentState::Adding => Self::Adding,
            TorrentState::Resolving => Self::Resolving,
            TorrentState::Downloading => Self::Downloading,
            TorrentState::Verifying => Self::Verifying,
            TorrentState::Publishing => Self::Publishing,
            TorrentState::Completed => Self::Completed,
            TorrentState::Failed => Self::Failed,
            TorrentState::Cancelled => Self::Cancelled,
        }
    }
}

#[derive(Clone, Copy, Debug, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum AddedBy {
    /// Added by hand.
    Person,
    /// An app sent it through its torrent login.
    Client,
    /// Taken over with an existing library.
    Library,
}

/// One torrent job. `GET /api/v1/files/{id}` tells about the files it published.
#[derive(Debug, Serialize, ToSchema)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "independent facts about one job"
)]
pub(super) struct TorrentJobView {
    id: Uuid,
    name: String,
    category: String,
    state: TorrentState,
    /// Held until resumed. A download that runs at the service keeps running there.
    paused: bool,
    /// Nothing is done for it now, for `reason`: its account serves nothing, all torrents
    /// are paused, or it is tried again at `retry_at`. False while it is `paused` itself.
    waiting: bool,
    /// The submission was refused, so nothing was started and its app went on to another
    /// release at once. The app shows no reason; `reason` is the only record of it.
    refused: bool,
    /// Why it waits, failed or was refused.
    reason: Option<String>,
    /// When it is tried again, or its account is, Unix milliseconds. Absent when that has no
    /// time.
    retry_at: Option<i64>,
    /// Attempts since the job last got further.
    attempts: u32,
    added_by: AddedBy,
    /// The torrent login it came through: its name in the settings, absent once that is gone.
    client: Option<String>,
    /// The debrid account it goes to. Absent when its login had none.
    account: Option<Uuid>,
    /// The account's name in the settings; absent once it left them.
    account_name: Option<String>,
    /// The service of that account, also after it left the settings.
    service: Option<DebridService>,
    /// Whether the service may download what it does not hold.
    downloads: bool,
    /// 0 while the size is not known.
    total_bytes: u64,
    done_bytes: u64,
    /// Of the download at the service, in bytes per second. 0 while the job is paused or
    /// waits, because nobody asks the service then.
    speed_bps: u64,
    /// How long the download at the service stood still when the service was last asked, with
    /// neither new bytes nor a speed. 0 while the job is paused or waits.
    idle_ms: u64,
    /// Seeds the service is connected to.
    seeds: u32,
    /// Files read so far before publishing, and how many will be.
    checked_files: usize,
    files_to_check: usize,
    /// Unix milliseconds.
    created_at: i64,
    /// Unix milliseconds. Absent while it is not finished.
    finished_at: Option<i64>,
    /// Its folder under `/content`, while it exists.
    path: Option<String>,
}

/// What every job of an answer is seen against: the names in the settings and what the
/// accounts were last known to do.
struct Around {
    settings: Settings,
    accounts: Vec<DebridAccount>,
}

impl Around {
    async fn read(admin: &Admin, jobs: &[TorrentJob]) -> Result<Self, Fail> {
        let settings = admin.config.read().await.settings().clone();
        let known = |id| settings.debrid.accounts.iter().any(|a| a.id == id);
        // What an account does now says nothing about a job that ended. Its row still names
        // the service of one that left the settings.
        let accounts = if jobs
            .iter()
            .any(|job| job.state.is_active() || !known(job.account))
        {
            admin.queue.db().debrid_accounts().await?
        } else {
            Vec::new()
        };
        Ok(Self { settings, accounts })
    }

    /// The account of `job`, while it is in the settings.
    fn account(&self, job: &TorrentJob) -> Option<&crate::config::DebridAccount> {
        let mut accounts = self.settings.debrid.accounts.iter();
        accounts.find(|account| account.id == job.account)
    }

    /// The service of `job`, also after its account left the settings.
    fn service(&self, job: &TorrentJob) -> Option<DebridService> {
        self.account(job).map(|a| a.service).or_else(|| {
            let row = self.accounts.iter().find(|row| row.id == job.account)?;
            let service: infinidysk_debrid::Service = row.service.parse().ok()?;
            Some(service.into())
        })
    }

    /// What keeps an unfinished job from getting any further, whatever it last said itself,
    /// and when that is looked at again.
    fn hold(&self, admin: &Admin, job: &TorrentJob) -> Option<(String, Option<i64>)> {
        if !job.state.is_active() {
            return None;
        }
        let row = self.accounts.iter().find(|row| row.id == job.account);
        let account = admin.debrid.accounts().get(job.account);
        if account.is_none_or(|a| a.suspension().is_some()) {
            // The stored state follows the account a moment later.
            let told =
                row.filter(|r| !matches!(r.state, AccountState::Ready | AccountState::Quota));
            let reason = told
                .and_then(|r| r.state_reason.clone())
                .unwrap_or_else(|| {
                    "The debrid account of this torrent serves nothing right now.".to_owned()
                });
            return Some((reason, told.and_then(|r| r.retry_at)));
        }
        if admin.torrents.is_paused() {
            return Some(("All torrents are paused.".to_owned(), None));
        }
        // A spent allowance holds only what the service does not have yet.
        let new = matches!(job.state, Stored::Submitted | Stored::Adding);
        row.filter(|r| new && r.state == AccountState::Quota)
            .filter(|r| r.retry_at.is_none_or(|at| at > now_ms()))
            .and_then(|r| Some((r.state_reason.clone()?, r.retry_at)))
    }

    fn view(&self, admin: &Admin, job: TorrentJob, path: Option<String>) -> TorrentJobView {
        let hold = self.hold(admin, &job);
        let retries = job.state.is_active()
            && job.last_error.is_some()
            && job.retry_at.is_some_and(|at| at > now_ms());
        let waiting = !job.paused && (hold.is_some() || retries);
        let still = job.paused || waiting;
        let live = if still {
            infinidysk_queue::torrents::Live::default()
        } else {
            admin.torrents.live(job.id)
        };
        let (reason, retry_at) = match hold {
            Some((reason, at)) => (Some(reason), at),
            None => (job.last_error.clone(), job.retry_at),
        };
        let account = self.account(&job);
        let mut clients = self.settings.torrents.clients.iter();
        let client = clients.find(|c| Some(c.id) == job.client);
        let downloading = job.state == Stored::Downloading;
        TorrentJobView {
            id: job.id.0,
            state: job.state.into(),
            paused: job.paused,
            waiting,
            refused: job.is_refused(),
            reason,
            retry_at,
            attempts: job.attempts,
            added_by: match job.origin {
                TorrentOrigin::Manual => AddedBy::Person,
                TorrentOrigin::Client => AddedBy::Client,
                TorrentOrigin::Library => AddedBy::Library,
            },
            client: client.map(|c| c.name.clone()),
            account: (!job.account.is_nil()).then_some(job.account),
            account_name: account.map(|a| a.name.clone()),
            service: self.service(&job),
            downloads: job.downloads,
            total_bytes: job.total_bytes,
            done_bytes: job.done_bytes,
            speed_bps: if downloading { live.speed } else { 0 },
            idle_ms: if downloading { live.idle_ms } else { 0 },
            seeds: if downloading { live.seeds } else { 0 },
            checked_files: live.checked,
            files_to_check: live.to_check,
            created_at: job.created_at,
            finished_at: job.finished_at,
            path,
            name: job.name,
            category: job.category,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum Listed {
    /// Unfinished jobs, oldest first.
    #[default]
    Active,
    /// Completed, failed and refused ones, newest first.
    Finished,
}

#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub(super) struct TorrentsQuery {
    /// Default `active`.
    #[param(inline)]
    list: Option<Listed>,
    #[param(inline)]
    state: Option<TorrentState>,
    /// Only refused submissions, or none of them. They are `failed` as well.
    refused: Option<bool>,
    /// Case-insensitive part of the name.
    search: Option<String>,
    category: Option<String>,
    /// Jobs of this debrid account only.
    account: Option<Uuid>,
    /// Jobs of this torrent login only.
    client: Option<Uuid>,
    /// Default 500, at most 10000.
    limit: Option<usize>,
    offset: Option<usize>,
}

#[derive(Serialize, ToSchema)]
pub(super) struct TorrentPage {
    torrents: Vec<TorrentJobView>,
    /// Matching jobs across all pages.
    total: u64,
}

/// One page of torrent jobs.
#[utoipa::path(get, path = "/api/v1/torrents", tag = "torrents", params(TorrentsQuery),
    responses((status = 200, body = TorrentPage)))]
pub(super) async fn get_torrents(
    State(admin): State<Arc<Admin>>,
    Query(q): Query<TorrentsQuery>,
) -> Result<Json<TorrentPage>, Fail> {
    let limit = q.limit.unwrap_or(DEFAULT_PAGE).min(MAX_PAGE);
    let text = |value: &Option<String>| {
        let value = value.as_deref().map(str::trim);
        value.filter(|v| !v.is_empty()).map(str::to_owned)
    };
    let (search, category) = (text(&q.search), text(&q.category));
    let query = TorrentQuery {
        list: match q.list.unwrap_or_default() {
            Listed::Active => TorrentList::Active,
            Listed::Finished => TorrentList::Finished,
        },
        state: q.state.map(Into::into),
        refused: q.refused,
        client: q.client,
        account: q.account,
        category: category.as_deref(),
        search: search.as_deref(),
        limit: i64::try_from(limit).unwrap_or(i64::MAX),
        offset: i64::try_from(q.offset.unwrap_or(0)).unwrap_or(i64::MAX),
    };
    Ok(Json(page(&admin, &query).await?))
}

async fn page(admin: &Admin, query: &TorrentQuery<'_>) -> Result<TorrentPage, Fail> {
    let db = admin.queue.db();
    let (jobs, total) = db.torrent_page(query).await?;
    let folders: Vec<_> = jobs.iter().filter_map(|job| job.download_dir).collect();
    let mut paths = db.torrent_folders(&folders).await?;
    let around = Around::read(admin, &jobs).await?;
    let torrents = jobs
        .into_iter()
        .map(|job| {
            let path = job.download_dir.and_then(|dir| paths.remove(&dir));
            around.view(admin, job, path)
        })
        .collect();
    Ok(TorrentPage { torrents, total })
}

/// The unfinished and the latest finished jobs, at most `most` of each, for a support pack.
pub(super) async fn recent(admin: &Admin, most: i64) -> Result<[TorrentPage; 2], Fail> {
    let query = |list| TorrentQuery {
        list,
        limit: most,
        ..TorrentQuery::default()
    };
    Ok([
        page(admin, &query(TorrentList::Active)).await?,
        page(admin, &query(TorrentList::Finished)).await?,
    ])
}

/// A file of a torrent.
#[derive(Debug, Serialize, ToSchema)]
pub(super) struct TorrentFileView {
    /// Its place in the torrent, for `selection` of `POST /api/v1/torrents`.
    index: u32,
    /// Its path in the torrent, without the torrent's own name when that is known to be the
    /// first folder.
    path: String,
    size_bytes: u64,
    /// The library file it was published as, while that exists.
    item_id: Option<Uuid>,
}

#[derive(Debug, Serialize, ToSchema)]
pub(super) struct TorrentDetails {
    #[serde(flatten)]
    job: TorrentJobView,
    /// Whether the account at the service has it, also after a refusal: the service told its
    /// files only then. Nothing is deleted there.
    in_account: bool,
    /// What is worth knowing about it that is no failure.
    notes: Vec<String>,
    /// The files of the torrent, at most 1000, in its order, or by path when only the service
    /// told them. Empty while it has not.
    files: Vec<TorrentFileView>,
    /// How many files the torrent has.
    file_count: usize,
}

async fn details(admin: &Admin, id: Uuid) -> Result<TorrentDetails, Fail> {
    let db = admin.queue.db();
    let job = db.torrent_job(JobId(id)).await?;
    // One that left the history is only kept as the record of who owns its files.
    let job = job
        .filter(|job| job.history_visible)
        .ok_or(Fail::NotFound)?;
    let notes = admin.torrents.notes(&job).await?;
    let layout = match job.manifest {
        Some(manifest) => db.torrent_manifest(manifest).await?,
        None => None,
    };
    let layout = layout.map(|(_, data)| Manifest::decode(&data)).transpose();
    let layout = layout.unwrap_or_else(|error| {
        tracing::warn!(reason = %error, "a stored torrent layout is unreadable");
        None
    });
    // By path: the place in the torrent is not known when a service told the files.
    let published: HashMap<String, Uuid> = db
        .torrent_job_files(job.id)
        .await?
        .into_iter()
        .map(|file| (file.path, file.item.0))
        .collect();
    let around = Around::read(admin, std::slice::from_ref(&job)).await?;
    let service = around.service(&job);
    let (named, files) = layout.map_or_default(|mut layout| {
        // A service lists them in any order, and Real-Debrid leaves out the torrent's name.
        // Of a service nobody knows, a folder that every file shares is taken for it.
        let named = layout.indexed || {
            layout.files.sort_by(|a, b| a.path.cmp(&b.path));
            let mut tops = layout.files.iter().map(|file| file.path.first());
            let first = tops.next();
            service != Some(DebridService::RealDebrid) && tops.all(|top| Some(top) == first)
        };
        (named, layout.files)
    });
    let path = match job.download_dir {
        Some(dir) => db.torrent_folders(&[dir]).await?.remove(&dir),
        None => None,
    };
    Ok(TorrentDetails {
        file_count: files.len(),
        files: files
            .into_iter()
            .take(MAX_FILES)
            .map(|file| TorrentFileView {
                index: file.index,
                item_id: published.get(&file.path.join("/")).copied(),
                size_bytes: file.size,
                // A torrent of one file has nothing below its name.
                path: match file.path.get(1..) {
                    Some(below) if named && !below.is_empty() => below.join("/"),
                    _ => file.path.join("/"),
                },
            })
            .collect(),
        notes,
        in_account: job.remote_id.is_some(),
        job: around.view(admin, job, path),
    })
}

/// One torrent job with the files of its torrent.
#[utoipa::path(get, path = "/api/v1/torrents/{id}", tag = "torrents",
    params(("id" = Uuid, Path)),
    responses((status = 200, body = TorrentDetails), (status = 404, body = ApiError)))]
pub(super) async fn get_torrent(
    State(admin): State<Arc<Admin>>,
    Path(id): Path<Uuid>,
) -> Result<Json<TorrentDetails>, Fail> {
    Ok(Json(details(&admin, id).await?))
}

/// Torrents to add.
#[derive(ToSchema)]
#[allow(dead_code)] // OpenAPI shape only; `post_torrents` reads the form fields itself.
pub(super) struct NewTorrents {
    /// A magnet link. May repeat, and one field may hold several, one on each line.
    magnet: Option<Vec<String>>,
    /// A torrent file of at most 10 MB. May repeat.
    #[schema(value_type = Option<Vec<String>>, format = Binary)]
    torrent: Option<Vec<Vec<u8>>>,
    /// The debrid account to use: its id in the settings.
    account: Uuid,
    /// Whether the service may download what it does not hold. Without it, a torrent that
    /// is not ready there is refused.
    downloads: Option<bool>,
    /// One of the configured categories; the manual category when absent.
    category: Option<String>,
    /// With exactly one torrent file: the places of the wanted files, separated by commas.
    /// Without it, infinidysk takes what the category needs.
    selection: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum AddOutcome {
    /// A new job, which goes on by itself.
    Added,
    /// The same torrent is in the list already. `job` is that one, and it did not change.
    /// `error` says so when it cannot do what this request asked for.
    Existing,
    /// Not accepted. `error` says why, and `job` keeps the reason in the history.
    Refused,
    /// Nothing was stored. `error` says why.
    Invalid,
}

/// What became of one torrent of the request.
#[derive(Debug, Serialize, ToSchema)]
pub(super) struct AddResult {
    outcome: AddOutcome,
    /// The torrent's name, or the file name. Absent for a magnet link without one.
    name: Option<String>,
    job: Option<Uuid>,
    error: Option<String>,
}

enum Sent {
    Magnet(String),
    File(String, Bytes),
}

#[derive(Default)]
struct Form {
    sent: Vec<Sent>,
    account: Option<Uuid>,
    downloads: bool,
    category: Option<String>,
    selection: Option<Vec<u32>>,
}

fn unread(error: &MultipartError) -> Fail {
    if error.status() == StatusCode::PAYLOAD_TOO_LARGE {
        return Fail::TooLarge(format!(
            "The request is larger than {} MB. Add fewer torrent files at once.",
            MAX_UPLOAD / 1_000_000
        ));
    }
    Fail::Bad(error.body_text())
}

impl Form {
    /// Refuses the request at the first torrent past the limit, before it reads that one.
    fn room(&self) -> Result<(), Fail> {
        if self.sent.len() < MAX_ADDED {
            return Ok(());
        }
        let why = format!("add at most {MAX_ADDED} torrents at once");
        Err(Fail::Bad(why))
    }

    async fn read(mut form: Multipart) -> Result<Self, Fail> {
        let bad = |why: &str| Fail::Bad(why.to_owned());
        let mut read = Self::default();
        while let Some(field) = form.next_field().await.map_err(|e| unread(&e))? {
            let name = field.name().unwrap_or_default().to_owned();
            if name == "torrent" {
                read.room()?;
                let file = field.file_name().unwrap_or_default().to_owned();
                let data = field.bytes().await.map_err(|e| unread(&e))?;
                read.sent.push(Sent::File(file, data));
                continue;
            }
            let text = field.text().await.map_err(|e| unread(&e))?;
            match name.as_str() {
                "magnet" => {
                    for link in text.lines().map(str::trim).filter(|line| !line.is_empty()) {
                        read.room()?;
                        read.sent.push(Sent::Magnet(link.to_owned()));
                    }
                }
                "account" => {
                    let id = text.trim().parse().map_err(|_| bad("unknown account"))?;
                    read.account = Some(id);
                }
                "downloads" => {
                    let allowed = text.trim().parse();
                    read.downloads = allowed.map_err(|_| bad("downloads is true or false"))?;
                }
                "category" => read.category = Some(text).filter(|c| !c.is_empty()),
                "selection" => {
                    let places = text.split(',').map(|n| n.trim().parse::<u32>());
                    let places: Result<Vec<u32>, _> = places.collect();
                    let why = "selection is a list of numbers separated by commas";
                    read.selection = Some(places.map_err(|_| bad(why))?);
                }
                _ => {}
            }
        }
        if read.sent.is_empty() {
            return Err(bad("no magnet link or torrent file was sent"));
        }
        let one_file = matches!(read.sent.as_slice(), [Sent::File(..)]);
        if read.selection.is_some() && !one_file {
            return Err(bad("selection needs exactly one torrent file"));
        }
        Ok(read)
    }
}

/// Adds magnet links and torrent files, and says for each what became of it.
///
/// Waits up to 20 seconds for the service. A torrent whose result is not known by then is
/// `added`, and a later failure shows in its job.
#[utoipa::path(post, path = "/api/v1/torrents", tag = "torrents",
    request_body(content = NewTorrents, content_type = "multipart/form-data"),
    responses(
        (status = 200, body = [AddResult], description = "One result for each torrent, in the order they were sent"),
        (status = 400, body = ApiError,
            description = "Nothing to add, more than 50 torrents, an unknown account or category, or a selection without exactly one torrent file"),
        (status = 413, body = ApiError, description = "The request is larger than 100 MB"),
    ))]
pub(super) async fn post_torrents(
    State(admin): State<Arc<Admin>>,
    form: Multipart,
) -> Result<Json<Vec<AddResult>>, Fail> {
    let form = Form::read(form).await?;
    let settings = admin.config.read().await.settings().clone();
    let Some(account) = form.account else {
        return Err(Fail::Bad("choose a debrid account".to_owned()));
    };
    if !settings.debrid.accounts.iter().any(|a| a.id == account) {
        return Err(Fail::Bad("unknown account".to_owned()));
    }
    let category = match form.category {
        None => settings.sab.manual_category.clone(),
        Some(c) if settings.sab.categories().any(|known| known == c) => c,
        Some(c) => return Err(Fail::Bad(format!("unknown category {c:?}"))),
    };
    let add = async |sent: Sent| {
        let input = match &sent {
            Sent::Magnet(link) => Input::Magnet(link),
            Sent::File(_, data) => Input::File(data),
        };
        let submitted = admin
            .torrents
            .submit(NewTorrent {
                input,
                origin: TorrentOrigin::Manual,
                client: None,
                arr_instance: None,
                account: Some(account),
                downloads: Some(form.downloads),
                category: &category,
                selection: form.selection.as_deref(),
            })
            .await;
        let file_name = match sent {
            Sent::File(name, _) => Some(name).filter(|name| !name.is_empty()),
            Sent::Magnet(_) => None,
        };
        added(&admin, submitted, file_name, form.downloads).await
    };
    Ok(Json(join_all(form.sent.into_iter().map(add)).await))
}

async fn added(
    admin: &Admin,
    submitted: Result<infinidysk_queue::torrents::Submitted, SubmitError>,
    file_name: Option<String>,
    downloads: bool,
) -> AddResult {
    let error = match submitted {
        Ok(submitted) => {
            // The job there keeps its own choice. Once its files are published, the choice
            // about downloads makes no difference any more.
            let job = &submitted.job;
            let other = job.state.is_active() && job.downloads != downloads;
            // Also when only its files went and the empty folder is still there.
            let files = admin.queue.db().torrent_job_files(job.id);
            let deleted = submitted.existing
                && job.state == Stored::Completed
                && files.await.is_ok_and(|files| files.is_empty());
            let stuck = if !submitted.existing {
                None
            } else if job.state == Stored::Failed {
                Some(
                    "This torrent failed before. Retry it in the list, or remove it there \
                     first to add it again.",
                )
            } else if deleted {
                Some("Its files were deleted. Remove it from the list first to add it again.")
            } else {
                other.then_some("Remove it from the list first to add it with this choice.")
            };
            return AddResult {
                outcome: if submitted.existing {
                    AddOutcome::Existing
                } else {
                    AddOutcome::Added
                },
                name: Some(submitted.job.name),
                job: Some(submitted.job.id.0),
                error: stuck.map(str::to_owned),
            };
        }
        Err(error) => error,
    };
    match error {
        SubmitError::Refused { job, reason } => {
            let stored = admin.queue.db().torrent_job(job).await;
            AddResult {
                outcome: AddOutcome::Refused,
                name: stored.ok().flatten().map(|job| job.name).or(file_name),
                job: Some(job.0),
                error: Some(reason),
            }
        }
        SubmitError::Invalid(_) | SubmitError::Conflict(_) => AddResult {
            outcome: AddOutcome::Invalid,
            name: file_name,
            job: None,
            error: Some(error.to_string()),
        },
        SubmitError::Blob(_) | SubmitError::Db(_) => {
            tracing::warn!(target: "infinidysk::admin", reason = %error, "could not add a torrent");
            AddResult {
                outcome: AddOutcome::Invalid,
                name: file_name,
                job: None,
                error: Some("The torrent could not be stored.".to_owned()),
            }
        }
    }
}

async fn hold(admin: &Admin, id: Uuid, paused: bool) -> Result<StatusCode, Fail> {
    match admin.torrents.pause(&[JobId(id)], paused).await? {
        0 => Err(Fail::NotFound),
        _ => Ok(StatusCode::NO_CONTENT),
    }
}

/// Holds one unfinished job. A download that runs at the service keeps running there.
#[utoipa::path(post, path = "/api/v1/torrents/{id}/pause", tag = "torrents",
    params(("id" = Uuid, Path)),
    responses((status = 204),
        (status = 404, body = ApiError, description = "No unfinished job has this id")))]
pub(super) async fn post_pause(
    State(admin): State<Arc<Admin>>,
    Path(id): Path<Uuid>,
) -> Result<StatusCode, Fail> {
    hold(&admin, id, true).await
}

/// Resumes a held job.
#[utoipa::path(post, path = "/api/v1/torrents/{id}/resume", tag = "torrents",
    params(("id" = Uuid, Path)),
    responses((status = 204),
        (status = 404, body = ApiError, description = "No unfinished job has this id")))]
pub(super) async fn post_resume(
    State(admin): State<Arc<Admin>>,
    Path(id): Path<Uuid>,
) -> Result<StatusCode, Fail> {
    hold(&admin, id, false).await
}

/// Starts a failed job again from where it can resume, with its account, files and permission.
///
/// One that was added by hand and refused starts anew. One of an app does not: the app went on
/// to another release and may even have sent this one again.
#[utoipa::path(post, path = "/api/v1/torrents/{id}/retry", tag = "torrents",
    params(("id" = Uuid, Path)),
    responses((status = 204), (status = 404, body = ApiError),
        (status = 409, body = ApiError,
            description = "The job did not fail, it is a refused one of an app, its account is gone, or the same torrent was added again")))]
pub(super) async fn post_torrent_retry(
    State(admin): State<Arc<Admin>>,
    Path(id): Path<Uuid>,
) -> Result<StatusCode, Fail> {
    let job = admin.queue.db().torrent_job(JobId(id)).await?;
    let job = job
        .filter(|job| job.history_visible)
        .ok_or(Fail::NotFound)?;
    if job.is_refused() && job.origin == TorrentOrigin::Client {
        return Err(Fail::Conflict(
            "The app went on to another release. Add the torrent by hand instead.".to_owned(),
        ));
    }
    if admin.debrid.accounts().get(job.account).is_none() {
        return Err(Fail::Conflict(
            "The debrid account of this torrent is not in the settings. Add it again, or add \
             the torrent to another account."
                .to_owned(),
        ));
    }
    match admin.torrents.retry(job.id).await? {
        Some(_) => Ok(StatusCode::NO_CONTENT),
        None => Err(Fail::Conflict(
            "Only a failed torrent can be retried.".to_owned(),
        )),
    }
}

#[derive(Deserialize, ToSchema)]
pub(super) struct TorrentIds {
    /// At most 1000.
    ids: Vec<Uuid>,
}

#[derive(Serialize, ToSchema)]
pub(super) struct Removed {
    /// How many of the jobs there were.
    removed: usize,
}

/// Takes jobs off the list, also for the app that sent them.
///
/// One that is not published yet is cancelled. Published files stay;
/// `DELETE /api/v1/files/{id}` removes those. Nothing is deleted at the service.
#[utoipa::path(post, path = "/api/v1/torrents/delete", tag = "torrents",
    request_body = TorrentIds,
    responses((status = 200, body = Removed), (status = 400, body = ApiError)))]
pub(super) async fn post_delete(
    State(admin): State<Arc<Admin>>,
    Json(body): Json<TorrentIds>,
) -> Result<Json<Removed>, Fail> {
    if body.ids.len() > 1000 {
        return Err(Fail::Bad("remove at most 1000 torrents at once".to_owned()));
    }
    let ids: Vec<JobId> = body.ids.into_iter().map(JobId).collect();
    let removed = admin.torrents.remove(&ids).await?.len();
    Ok(Json(Removed { removed }))
}

/// Whether all torrent work is held.
#[utoipa::path(get, path = "/api/v1/torrents/paused", tag = "torrents",
    responses((status = 200, body = Paused)))]
pub(super) async fn get_torrents_paused(State(admin): State<Arc<Admin>>) -> Json<Paused> {
    Json(Paused {
        paused: admin.torrents.is_paused(),
    })
}

/// Holds or releases all torrent work here. The NZB queue has its own pause, and downloads
/// that run at a service keep running there.
#[utoipa::path(put, path = "/api/v1/torrents/paused", tag = "torrents",
    request_body = Paused, responses((status = 200, body = Paused)))]
pub(super) async fn put_torrents_paused(
    State(admin): State<Arc<Admin>>,
    Json(body): Json<Paused>,
) -> Result<Json<Paused>, Fail> {
    admin.torrents.set_paused(body.paused).await?;
    Ok(Json(body))
}
