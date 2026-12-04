//! Health states, check history, schedule and rejected releases.

use std::sync::Arc;

use axum::Json;
use axum::extract::{Query, State};
use infinidysk_db::{HealthCheck, HealthFilter, HealthResult, HealthState, Recheck, Repair};
use serde::{Deserialize, Serialize};
use utoipa::{IntoParams, ToSchema};
use uuid::Uuid;

use super::{Admin, DEFAULT_PAGE, Fail, MAX_PAGE, Page};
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

/// A release health asked an Arr to replace. NZBs with its name or any of its articles
/// fail to import until it expires.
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
