//! Health states, files that need action, check history, schedule and rejected releases.

use std::collections::HashSet;
use std::sync::Arc;

use axum::Json;
use axum::extract::{Query, State};
use infinidysk_core::ItemId;
use infinidysk_db::{
    Guarded, HealthCheck, HealthFilter, HealthResult, HealthState, Recheck, Repair, UserAction,
    UserRequest,
};
use serde::{Deserialize, Serialize};
use utoipa::{IntoParams, ToSchema};
use uuid::Uuid;

use super::{Admin, ApiError, DEFAULT_PAGE, Fail, MAX_PAGE, Page};
use crate::files;

#[derive(Serialize, Deserialize, ToSchema, Clone, Copy)]
#[serde(rename_all = "snake_case")]
pub enum CheckResult {
    Healthy,
    /// Confirmed damage too large to play through.
    Missing,
    /// Confirmed damage small enough to play through.
    Degraded,
    /// A provider failed, so the check proved nothing.
    Inconclusive,
    /// The articles are there but the container structure is broken.
    Damaged,
}

impl From<HealthResult> for CheckResult {
    fn from(result: HealthResult) -> Self {
        match result {
            HealthResult::Healthy => Self::Healthy,
            HealthResult::Missing => Self::Missing,
            HealthResult::Degraded => Self::Degraded,
            HealthResult::Inconclusive => Self::Inconclusive,
            HealthResult::Damaged => Self::Damaged,
        }
    }
}

impl From<CheckResult> for HealthResult {
    fn from(result: CheckResult) -> Self {
        match result {
            CheckResult::Healthy => Self::Healthy,
            CheckResult::Missing => Self::Missing,
            CheckResult::Degraded => Self::Degraded,
            CheckResult::Inconclusive => Self::Inconclusive,
            CheckResult::Damaged => Self::Damaged,
        }
    }
}

#[derive(Serialize, Deserialize, ToSchema, Clone, Copy)]
#[serde(rename_all = "snake_case")]
pub enum CheckRepair {
    None,
    /// An Arr is searching for a replacement; the file is hidden meanwhile.
    ReplacementRequested,
    /// The replacement arrived and the broken file was deleted.
    Replaced,
    ActionNeeded,
    /// No Arr could replace it, so it was deleted.
    Deleted,
}

impl From<Repair> for CheckRepair {
    fn from(repair: Repair) -> Self {
        match repair {
            Repair::None => Self::None,
            Repair::ReplacementRequested => Self::ReplacementRequested,
            Repair::Replaced => Self::Replaced,
            Repair::ActionNeeded => Self::ActionNeeded,
            Repair::Deleted => Self::Deleted,
        }
    }
}

impl From<CheckRepair> for Repair {
    fn from(repair: CheckRepair) -> Self {
        match repair {
            CheckRepair::None => Self::None,
            CheckRepair::ReplacementRequested => Self::ReplacementRequested,
            CheckRepair::Replaced => Self::Replaced,
            CheckRepair::ActionNeeded => Self::ActionNeeded,
            CheckRepair::Deleted => Self::Deleted,
        }
    }
}

/// Where a file is in the health state machine.
#[derive(Serialize, Deserialize, ToSchema, Clone, Copy)]
#[serde(rename_all = "snake_case")]
pub enum ItemHealth {
    Unchecked,
    Healthy,
    Degraded,
    /// One confirmed miss, awaiting the confirming re-check.
    Suspect,
    Repairing,
    /// An Arr is replacing it; not served.
    Hidden,
    ActionNeeded,
    /// Not media; never checked.
    Ignored,
}

impl From<HealthState> for ItemHealth {
    fn from(state: HealthState) -> Self {
        match state {
            HealthState::Unchecked => Self::Unchecked,
            HealthState::Healthy => Self::Healthy,
            HealthState::Degraded => Self::Degraded,
            HealthState::Suspect => Self::Suspect,
            HealthState::Repairing => Self::Repairing,
            HealthState::Hidden => Self::Hidden,
            HealthState::ActionNeeded => Self::ActionNeeded,
            HealthState::Ignored => Self::Ignored,
        }
    }
}

impl From<ItemHealth> for HealthState {
    fn from(state: ItemHealth) -> Self {
        match state {
            ItemHealth::Unchecked => Self::Unchecked,
            ItemHealth::Healthy => Self::Healthy,
            ItemHealth::Degraded => Self::Degraded,
            ItemHealth::Suspect => Self::Suspect,
            ItemHealth::Repairing => Self::Repairing,
            ItemHealth::Hidden => Self::Hidden,
            ItemHealth::ActionNeeded => Self::ActionNeeded,
            ItemHealth::Ignored => Self::Ignored,
        }
    }
}

#[derive(Serialize, ToSchema)]
pub struct StateCount {
    state: ItemHealth,
    files: u64,
}

/// Files per health state; states without files are left out.
#[utoipa::path(get, path = "/api/v1/health/summary", tag = "health",
    responses((status = 200, body = [StateCount])))]
pub(super) async fn get_health_summary(
    State(admin): State<Arc<Admin>>,
) -> Result<Json<Vec<StateCount>>, Fail> {
    let summary = admin.queue.db().health_summary().await?;
    Ok(Json(
        summary
            .into_iter()
            .map(|(state, files)| StateCount {
                state: state.into(),
                files,
            })
            .collect(),
    ))
}

#[derive(Serialize, ToSchema)]
pub struct HealthCheckView {
    /// Unix milliseconds.
    created_at: i64,
    item_id: Uuid,
    path: String,
    result: CheckResult,
    repair: CheckRepair,
    message: Option<String>,
}

impl From<HealthCheck> for HealthCheckView {
    fn from(c: HealthCheck) -> Self {
        Self {
            created_at: c.created_at,
            item_id: c.item_id.0,
            path: c.path,
            result: c.result.into(),
            repair: c.repair.into(),
            message: c.message,
        }
    }
}

/// Rows per page of files that need action, unless asked otherwise.
const ACTION_NEEDED_PAGE: u32 = 50;
/// The most rows one page lists, and the most ids one request acts on.
const ACTION_NEEDED_MAX: u32 = 1000;

#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub(super) struct ActionNeededQuery {
    /// Default 50, at most 1000.
    limit: Option<u32>,
    offset: Option<u32>,
}

/// A file that automatic repair gave up on.
#[derive(Serialize, ToSchema)]
pub struct ActionNeededFile {
    item_id: Uuid,
    name: String,
    path: String,
    category: Option<String>,
    size_bytes: u64,
    /// Unix milliseconds.
    added: i64,
    /// Why automatic repair gave up: the message of the newest check that moved the file
    /// here. `null` once that check is older than the 30 days history keeps.
    reason: Option<String>,
    /// The newest check, which may be a later routine one.
    latest: Option<HealthCheckView>,
    /// What you last asked for this file from the Health page, when the file came back
    /// after it. `null` when nothing was asked, or the file worked again since.
    requested: Option<UserRequestView>,
}

/// A re-check or replacement asked for from the Health page.
#[derive(Serialize, ToSchema, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum UserRequestAction {
    Check,
    Repair,
}

#[derive(Serialize, ToSchema)]
pub struct UserRequestView {
    action: UserRequestAction,
    /// When it was asked, Unix milliseconds.
    at: i64,
}

impl From<UserRequest> for UserRequestView {
    fn from(r: UserRequest) -> Self {
        Self {
            action: match r.action {
                UserAction::Recheck => UserRequestAction::Check,
                UserAction::Replacement => UserRequestAction::Repair,
            },
            at: r.at,
        }
    }
}

#[derive(Serialize, ToSchema)]
pub struct ActionNeededPage {
    /// Newest first.
    files: Vec<ActionNeededFile>,
    /// Files that need action, across all pages.
    total: u64,
    /// Files still being re-checked or replaced after a request from the Health page. They
    /// are not in `files`; one that needs action again comes back with `requested` set.
    in_progress: u64,
}

/// Files that need action, newest first.
#[utoipa::path(get, path = "/api/v1/health/action-needed", tag = "health",
    params(ActionNeededQuery),
    responses((status = 200, body = ActionNeededPage)))]
pub(super) async fn get_action_needed(
    State(admin): State<Arc<Admin>>,
    Query(q): Query<ActionNeededQuery>,
) -> Result<Json<ActionNeededPage>, Fail> {
    let limit = q.limit.unwrap_or(ACTION_NEEDED_PAGE).min(ACTION_NEEDED_MAX);
    let offset = q.offset.unwrap_or(0);
    let list = admin
        .queue
        .db()
        .action_needed(i64::from(limit), i64::from(offset))
        .await?;
    Ok(Json(ActionNeededPage {
        files: list
            .files
            .into_iter()
            .map(|f| ActionNeededFile {
                item_id: f.item.id.0,
                category: files::category(&f.item.path),
                size_bytes: f.item.size.unwrap_or(0),
                added: f.item.created_at,
                reason: f.reason,
                latest: f.latest.map(Into::into),
                requested: f.requested.map(Into::into),
                name: f.item.name,
                path: f.item.path,
            })
            .collect(),
        total: list.total,
        in_progress: list.in_progress,
    }))
}

#[derive(Serialize, ToSchema)]
pub struct ActionNeededIds {
    /// Every file that needs action, newest first, in the order of the list.
    ids: Vec<Uuid>,
}

/// The ids of every file that needs action, read at once for "Select all".
///
/// One query reads them all. Paging through the list would miss a file when another one
/// leaves the state between two pages.
#[utoipa::path(get, path = "/api/v1/health/action-needed/ids", tag = "health",
    responses((status = 200, body = ActionNeededIds)))]
pub(super) async fn get_action_needed_ids(
    State(admin): State<Arc<Admin>>,
) -> Result<Json<ActionNeededIds>, Fail> {
    let ids = admin.queue.db().action_needed_ids().await?;
    Ok(Json(ActionNeededIds {
        ids: ids.into_iter().map(|id| id.0).collect(),
    }))
}

/// What to do with files that need action.
#[derive(Deserialize, ToSchema, Clone, Copy, Debug)]
#[serde(rename_all = "snake_case")]
pub enum ActionNeededAction {
    /// Start over: unchecked, with the repair budget reset and a check due soon.
    Check,
    /// Ask the Arr that imported the file for a different release now.
    Repair,
    /// Delete the file from the library.
    Remove,
}

#[derive(Deserialize, ToSchema)]
pub struct ActionNeededRequest {
    action: ActionNeededAction,
    /// The files the user confirmed, 1 to 1000. Each one is acted on only while it still
    /// needs action; the others are skipped and counted.
    ids: Vec<Uuid>,
}

/// Why a file was left alone.
#[derive(Serialize, ToSchema, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SkipReason {
    /// It is no longer in the library.
    NotFound,
    /// It no longer needs action.
    LeftState,
}

#[derive(Serialize, ToSchema)]
pub struct Skipped {
    reason: SkipReason,
    files: u64,
}

#[derive(Serialize, ToSchema)]
pub struct ActionNeededResult {
    /// Files the action was applied to; each one's write committed.
    applied: u64,
    /// Files left alone, per reason; reasons without files are left out.
    skipped: Vec<Skipped>,
    /// Files not attempted because a write failed; send them again to retry.
    unfinished: Vec<Uuid>,
    /// Why the request stopped before the end; `null` when every file was attempted.
    error: Option<String>,
}

/// Re-checks, replaces or removes files that need action.
///
/// Files are handled in order, one write each. A file that no longer needs action is not
/// touched. A failed write stops the request: the files done so far stay done, and the
/// rest come back in `unfinished`. A 4xx answer means the request was rejected before any
/// file was touched.
#[utoipa::path(post, path = "/api/v1/health/action-needed", tag = "health",
    request_body = ActionNeededRequest,
    responses((status = 200, body = ActionNeededResult), (status = 400, body = ApiError)))]
pub(super) async fn post_action_needed(
    State(admin): State<Arc<Admin>>,
    Json(req): Json<ActionNeededRequest>,
) -> Result<Json<ActionNeededResult>, Fail> {
    if req.ids.is_empty() || req.ids.len() > ACTION_NEEDED_MAX as usize {
        return Err(Fail::Bad(format!("send 1 to {ACTION_NEEDED_MAX} file ids")));
    }
    let mut seen = HashSet::new();
    let ids: Vec<Uuid> = req.ids.into_iter().filter(|id| seen.insert(*id)).collect();
    let db = admin.queue.db();
    let (mut applied, mut gone, mut moved) = (0, 0, 0);
    let mut stopped = None;
    for (n, &id) in ids.iter().enumerate() {
        let item = ItemId(id);
        let done = match req.action {
            ActionNeededAction::Check => admin.health.recheck_action_needed(item).await,
            ActionNeededAction::Repair => admin.health.repair_action_needed(item).await,
            ActionNeededAction::Remove => db
                .delete_item_in_state(item, HealthState::ActionNeeded)
                .await
                .map_err(Into::into),
        };
        match done {
            Ok(Guarded::Applied) => applied += 1,
            Ok(Guarded::NotFound) => gone += 1,
            Ok(Guarded::LeftState) => moved += 1,
            Err(error) => {
                let reason = chain(&error);
                tracing::warn!(action = ?req.action, done = applied, reason = %reason, "stopped acting on files that need action");
                stopped = Some((n, reason));
                break;
            }
        }
    }
    if matches!(req.action, ActionNeededAction::Remove) && applied > 0 {
        tracing::info!(files = applied, "removed files that needed action");
    }
    let skipped = [(SkipReason::LeftState, moved), (SkipReason::NotFound, gone)]
        .into_iter()
        .filter(|&(_, files)| files > 0)
        .map(|(reason, files)| Skipped { reason, files })
        .collect();
    let (unfinished, error) = match stopped {
        Some((n, reason)) => (
            ids[n..].to_vec(),
            Some(format!("a database write failed: {reason}")),
        ),
        None => (Vec::new(), None),
    };
    Ok(Json(ActionNeededResult {
        applied,
        skipped,
        unfinished,
        error,
    }))
}

/// `error` and its causes, outermost first.
fn chain(error: &infinidysk_health::Error) -> String {
    std::iter::successors(Some(error as &dyn std::error::Error), |e| e.source())
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(": ")
}

/// A health check result in the history.
#[derive(Serialize, ToSchema)]
pub struct HealthHistoryEntry {
    #[serde(flatten)]
    check: HealthCheckView,
    /// The checked file is still in the library.
    in_library: bool,
}

#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub(super) struct HealthHistoryFilter {
    /// Case-insensitive part of the checked path.
    search: Option<String>,
    result: Option<CheckResult>,
}

/// Recent health check results, newest first; kept for 30 days.
#[utoipa::path(get, path = "/api/v1/health", tag = "health", params(Page, HealthHistoryFilter),
    responses((status = 200, body = [HealthHistoryEntry])))]
pub(super) async fn get_health(
    State(admin): State<Arc<Admin>>,
    Query(page): Query<Page>,
    Query(filter): Query<HealthHistoryFilter>,
) -> Result<Json<Vec<HealthHistoryEntry>>, Fail> {
    let offset = page.offset.unwrap_or(0);
    let limit = page.limit.unwrap_or(DEFAULT_PAGE).min(MAX_PAGE);
    let wanted = i64::try_from(offset.saturating_add(limit)).unwrap_or(i64::MAX);
    let filter = HealthFilter {
        search: filter.search.as_deref().filter(|s| !s.is_empty()),
        result: filter.result.map(HealthResult::from),
    };
    let checks = admin.queue.db().health_checks(filter, wanted).await?;
    Ok(Json(
        page.apply(checks)
            .into_iter()
            .map(|(check, in_library)| HealthHistoryEntry {
                check: check.into(),
                in_library,
            })
            .collect(),
    ))
}

/// A file waiting for health work.
#[derive(Serialize, ToSchema)]
pub struct ScheduledCheck {
    item_id: Uuid,
    name: String,
    category: Option<String>,
    state: ItemHealth,
    /// Unix milliseconds; absent when due now.
    due: Option<i64>,
}

/// The next files with health work, most urgent first.
#[utoipa::path(get, path = "/api/v1/health/schedule", tag = "health",
    responses((status = 200, body = [ScheduledCheck])))]
pub(super) async fn get_health_schedule(
    State(admin): State<Arc<Admin>>,
) -> Result<Json<Vec<ScheduledCheck>>, Fail> {
    let due = admin.health.schedule(10).await?;
    Ok(Json(
        due.into_iter()
            .map(|(item, status)| ScheduledCheck {
                item_id: item.id.0,
                category: files::category(&item.path),
                name: item.name,
                state: status.state.into(),
                due: status
                    .next_check
                    .filter(|_| status.recheck == Recheck::None),
            })
            .collect(),
    ))
}

/// A release health asked an Arr to replace. Until it expires, an NZB fails to import if
/// a single file's first article id matches one of its remembered ids; other article
/// positions are not compared. An NZB matching only its name imports with a full 100%
/// availability check of the files it keeps, never during an inspection.
#[derive(Serialize, ToSchema)]
pub(super) struct RejectedRelease {
    name: String,
    /// Unix milliseconds.
    rejected_at: i64,
    /// Unix milliseconds.
    expires_at: i64,
}

/// Rejected releases that have not expired, newest first.
#[utoipa::path(get, path = "/api/v1/health/rejected", tag = "health",
    responses((status = 200, body = [RejectedRelease])))]
pub(super) async fn get_rejected_releases(
    State(admin): State<Arc<Admin>>,
) -> Result<Json<Vec<RejectedRelease>>, Fail> {
    let rows = admin
        .queue
        .db()
        .rejected_releases(infinidysk_db::now_ms())
        .await?;
    Ok(Json(
        rows.into_iter()
            .map(|r| RejectedRelease {
                name: r.name,
                rejected_at: r.rejected_at,
                expires_at: r.expires_at,
            })
            .collect(),
    ))
}
