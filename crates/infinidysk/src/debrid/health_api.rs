//! The admin routes about hosted files: how the files of each account are doing, which ones
//! need a look, one file, and Check access. Only the last one asks a service anything.

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, Query, State};
use infinidysk_core::ItemId;
use infinidysk_db::torrents::{Attention, HandoffState};
use infinidysk_debrid::Service;
use serde::{Deserialize, Serialize};
use utoipa::{IntoParams, ToSchema};
use uuid::Uuid;

use super::access::{AccessReport, MAX_READ, MAX_READS, Refused};
use super::checks::{Checks, LINK_EVERY, LIST_EVERY};
use super::verdict::{
    Context, HostedAccountHealth, HostedFileCounts, HostedFileHealth, HostedFileState, Looks,
};
use crate::admin::{Admin, ApiError, Fail};
use crate::files;

/// Files on a page unless asked otherwise, and the most.
const PAGE: u32 = 50;
const PAGE_MAX: u32 = 1000;
/// A look that is this late is overdue.
const GRACE: i64 = LIST_EVERY;

/// What one Check access may cost at most.
#[derive(Clone, Copy, Debug, Serialize, ToSchema)]
pub struct AccessLimits {
    /// Pieces of the file. One that fails is asked for again while there is time.
    max_reads: usize,
    /// Bytes from it, which count as traffic of the account.
    max_bytes: u64,
}

const LIMITS: AccessLimits = AccessLimits {
    max_reads: MAX_READS,
    max_bytes: MAX_READS as u64 * MAX_READ,
};

/// How the files of the debrid accounts are doing.
#[derive(Debug, Serialize, ToSchema)]
pub struct HostedHealth {
    /// Whether routine health checks are on. Without them only playback and Check access
    /// find out about a file.
    routine: bool,
    /// Every account of the settings, and those that are gone while files still name them.
    accounts: Vec<HostedAccountHealth>,
    check_access: AccessLimits,
}

impl Checks {
    pub(super) async fn overview(&self) -> Result<HostedHealth, infinidysk_db::Error> {
        let routine = self.routine();
        let views = self.debrid.view().await?;
        let mut counts: BTreeMap<Uuid, HostedFileCounts> = BTreeMap::new();
        if !views.is_empty() {
            for count in self.db.hosted_counts().await? {
                let files = counts.entry(count.account).or_default();
                files.add(count.state, count.files);
            }
        }
        let mut accounts = Vec::with_capacity(views.len());
        for view in &views {
            let files = counts.remove(&view.id).unwrap_or_default();
            let mut looks = Looks {
                failed: self.failure(view.id),
                overdue: 0,
            };
            if routine && files.total > 0 {
                let torbox = Service::from(view.service) == Service::TorBox;
                let every = if torbox { LIST_EVERY } else { LINK_EVERY };
                let before = self.now() - every - GRACE;
                looks.overdue = self
                    .db
                    .overdue_torrent_files(view.id, before, torbox)
                    .await?;
            }
            accounts.push(HostedAccountHealth::of(view, files, looks, routine));
        }
        Ok(HostedHealth {
            routine,
            accounts,
            check_access: LIMITS,
        })
    }
}

impl From<Refused> for Fail {
    fn from(refused: Refused) -> Self {
        match refused {
            Refused::NotHosted => Self::Bad(refused.to_string()),
            Refused::Busy(why) => Self::Conflict(why.to_owned()),
            Refused::Db(error) => error.into(),
        }
    }
}

/// The accounts with the state of their files: counts, times and one next action each.
#[utoipa::path(get, path = "/api/v1/health/hosted", tag = "health",
    responses((status = 200, body = HostedHealth)))]
pub async fn get_hosted_health(
    State(admin): State<Arc<Admin>>,
) -> Result<Json<HostedHealth>, Fail> {
    Ok(Json(admin.checks.overview().await?))
}

#[derive(Default, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct HostedFilesQuery {
    /// Files of this account only.
    account: Option<Uuid>,
    /// Files in this state only. `available`, `unchecked` and `account_down` list nothing:
    /// those files are not in trouble of their own.
    #[param(inline)]
    state: Option<HostedFileState>,
    /// Default 50, at most 1000.
    limit: Option<u32>,
    offset: Option<u32>,
}

/// A hosted file with something to tell.
#[derive(Debug, Serialize, ToSchema)]
pub struct HostedFileRow {
    item_id: Uuid,
    name: String,
    path: String,
    category: Option<String>,
    size_bytes: u64,
    /// Unix milliseconds.
    added: i64,
    /// Whether an Arr has it.
    owned: bool,
    /// Its own state, also while its account serves nothing: `GET /health/hosted` tells that
    /// once for the account.
    health: HostedFileHealth,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct HostedFilePage {
    /// The worst state first.
    files: Vec<HostedFileRow>,
    /// How many there are across all pages.
    total: u64,
}

/// Hosted files that are lost, failing, in doubt or that the last check said nothing about.
#[utoipa::path(get, path = "/api/v1/health/hosted/files", tag = "health",
    params(HostedFilesQuery),
    responses((status = 200, body = HostedFilePage)))]
pub async fn get_hosted_files(
    State(admin): State<Arc<Admin>>,
    Query(q): Query<HostedFilesQuery>,
) -> Result<Json<HostedFilePage>, Fail> {
    let state = match q.state {
        Some(state) => match state.stored() {
            Some(stored) => Some(stored),
            None => {
                return Ok(Json(HostedFilePage {
                    files: Vec::new(),
                    total: 0,
                }));
            }
        },
        None => None,
    };
    let query = Attention {
        account: q.account,
        state,
        limit: q.limit.unwrap_or(PAGE).min(PAGE_MAX).into(),
        offset: q.offset.unwrap_or(0).into(),
    };
    let (found, total) = admin.checks.db.hosted_attention(&query).await?;
    let accounts = admin.debrid.view().await?;
    let files = found
        .into_iter()
        .map(|(item, file)| {
            let context = Context {
                account: accounts.iter().find(|a| a.id == file.account),
                routine: admin.checks.routine(),
            };
            HostedFileRow {
                item_id: item.id.0,
                category: files::category(&item.path),
                name: item.name,
                path: item.path,
                size_bytes: file.size,
                added: item.created_at,
                owned: file.handoff == HandoffState::Imported,
                health: HostedFileHealth::row(&file, context),
            }
        })
        .collect();
    Ok(Json(HostedFilePage { files, total }))
}

/// The accounts, and the first page of the files in trouble, for a support pack.
pub(crate) async fn in_trouble(admin: &Arc<Admin>) -> Result<serde_json::Value, Fail> {
    let page = Query(HostedFilesQuery::default());
    let Json(page) = get_hosted_files(State(Arc::clone(admin)), page).await?;
    let overview = admin.checks.overview().await?;
    Ok(serde_json::json!({ "overview": overview, "in_trouble": page }))
}

/// Whether `id` is a file at all; the check itself says whether it is hosted.
async fn known(admin: &Admin, id: Uuid) -> Result<ItemId, Fail> {
    let item = admin.vfs.db().item(ItemId(id)).await?;
    item.map(|item| item.id).ok_or(Fail::NotFound)
}

/// What is known about access to one hosted file. Asks no service.
#[utoipa::path(get, path = "/api/v1/files/{id}/hosted", tag = "files",
    params(("id" = Uuid, Path)),
    responses((status = 200, body = HostedFileHealth),
        (status = 400, body = ApiError, description = "The file is not from a debrid account"),
        (status = 404, body = ApiError)))]
pub async fn get_hosted_file(
    State(admin): State<Arc<Admin>>,
    Path(id): Path<Uuid>,
) -> Result<Json<HostedFileHealth>, Fail> {
    let id = known(&admin, id).await?;
    Ok(Json(admin.checks.hosted_file(id).await?))
}

/// Asks the service about one hosted file and reads a little of it: what failed before, or
/// its head, middle and end. It takes at most 45 seconds and reads no more than
/// `check_access` of `GET /health/hosted` says. What it proves is kept, also when it stops
/// early.
#[utoipa::path(post, path = "/api/v1/files/{id}/check-access", tag = "files",
    params(("id" = Uuid, Path)),
    responses((status = 200, body = AccessReport),
        (status = 400, body = ApiError, description = "The file is not from a debrid account"),
        (status = 404, body = ApiError),
        (status = 409, body = ApiError, description = "This file or enough others are being checked")))]
pub async fn post_check_access(
    State(admin): State<Arc<Admin>>,
    Path(id): Path<Uuid>,
) -> Result<Json<AccessReport>, Fail> {
    let id = known(&admin, id).await?;
    Ok(Json(admin.checks.check_access(id).await?))
}
