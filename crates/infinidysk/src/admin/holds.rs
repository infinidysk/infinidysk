//! Files an Arr replaced that stay until the new one is confirmed. Only a person can end one
//! whose replacement never gets confirmed.

use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use infinidysk_core::ItemId;
use infinidysk_db::{HoldEnd, ReplacementHold, now_ms};
use serde::{Deserialize, Serialize};
use utoipa::{IntoParams, ToSchema};
use uuid::Uuid;

use super::{Admin, ApiError, Fail};
use crate::arr::{MISSING, UPGRADE};

const DAY_MS: i64 = 24 * 60 * 60 * 1000;
/// Files on a page unless asked otherwise, and the most.
const PAGE: usize = 50;
const PAGE_MAX: usize = 1000;

const UNSEEN: &str = "infinidysk cannot see the new file, because its folder is not in your \
    library folders. Add it in the settings.";

/// Why a file is kept although its Arr may not use it any more.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum HoldReason {
    /// The Arr replaced it.
    Upgrade,
    /// The Arr no longer lists it, and did not say why.
    Missing,
    /// It is broken, and the Arr was asked for another one.
    Repair,
}

/// A file that stays until the one that replaces it is confirmed. No cleanup deletes it.
#[derive(Debug, Serialize, ToSchema)]
pub(super) struct KeptFile {
    /// Names it in `DELETE /api/v1/health/kept/{id}`. A file has one for each Arr.
    id: Uuid,
    item_id: Uuid,
    name: String,
    path: String,
    /// The Arr whose new file is awaited.
    arr: Uuid,
    /// Its name in the settings; absent once it left them.
    arr_name: Option<String>,
    reason: HoldReason,
    /// Unix milliseconds.
    since: i64,
    /// What keeps the new file from ever being confirmed, and what to do about it, where that
    /// is known.
    note: Option<&'static str>,
}

#[derive(Debug, Serialize, ToSchema)]
pub(super) struct KeptPage {
    /// The oldest first.
    files: Vec<KeptFile>,
    /// How many there are across all pages.
    total: usize,
    /// How many of them have been kept for more than a day.
    overdue: usize,
}

#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub(super) struct KeptQuery {
    /// Only what keeps this file.
    item: Option<Uuid>,
    /// Only those kept for more than a day.
    #[serde(default)]
    overdue: bool,
    /// Default 50, at most 1000.
    limit: Option<usize>,
    offset: Option<usize>,
}

/// The files that stay until their replacement is confirmed.
#[utoipa::path(get, path = "/api/v1/health/kept", tag = "health",
    params(KeptQuery),
    responses((status = 200, body = KeptPage)))]
pub(super) async fn get_kept(
    State(admin): State<Arc<Admin>>,
    Query(q): Query<KeptQuery>,
) -> Result<Json<KeptPage>, Fail> {
    let db = admin.vfs.db();
    // ponytail: reads every hold for one page. Few files wait at once; page in SQL if a
    // library ever keeps many thousands.
    let mut holds = db.replacement_holds(q.item.map(ItemId), None).await?;
    let before = now_ms() - DAY_MS;
    let overdue = holds.iter().filter(|h| h.created_at < before).count();
    if q.overdue {
        holds.retain(|h| h.created_at < before);
    }
    let total = holds.len();
    let settings = admin.config.read().await.settings().clone();
    let mut files = Vec::new();
    let page = q.limit.unwrap_or(PAGE).min(PAGE_MAX);
    for hold in holds.into_iter().skip(q.offset.unwrap_or(0)).take(page) {
        // One that was deleted meanwhile took its holds with it.
        let Some(item) = db.item(hold.item).await? else {
            continue;
        };
        let mut arrs = settings.arr_instances.iter();
        files.push(KeptFile {
            id: hold.id,
            item_id: item.id.0,
            name: item.name,
            path: item.path,
            arr: hold.instance,
            arr_name: arrs.find(|a| a.id == hold.instance).map(|a| a.name.clone()),
            reason: reason(&hold),
            since: hold.created_at,
            note: admin.arr.cannot_see(hold.id).then_some(UNSEEN),
        });
    }
    Ok(Json(KeptPage {
        files,
        total,
        overdue,
    }))
}

fn reason(hold: &ReplacementHold) -> HoldReason {
    match hold.reason.as_str() {
        UPGRADE => HoldReason::Upgrade,
        MISSING => HoldReason::Missing,
        _ => HoldReason::Repair,
    }
}

/// Stops keeping a file for one Arr. After that it is like any other file its Arr let go: a
/// Usenet file that no Arr has any more is deleted, a torrent file is left to the cleanup. Not
/// while a repair of it runs.
#[utoipa::path(delete, path = "/api/v1/health/kept/{id}", tag = "health",
    params(("id" = Uuid, Path)),
    responses((status = 204), (status = 404, body = ApiError),
        (status = 409, body = ApiError, description = "A repair of the file runs")))]
pub(super) async fn delete_kept(
    State(admin): State<Arc<Admin>>,
    Path(id): Path<Uuid>,
) -> Result<StatusCode, Fail> {
    let db = admin.vfs.db();
    let _writing = db.write_permit().await;
    match db.end_hold(id, false).await? {
        HoldEnd::Ended => {
            tracing::info!(target: "infinidysk::admin", hold = %id, "a person ended the wait for a replacement");
            Ok(StatusCode::NO_CONTENT)
        }
        HoldEnd::Unknown => Err(Fail::NotFound),
        HoldEnd::Repairing => Err(Fail::Conflict(
            "A repair of this file runs now. Wait until it ends, then stop keeping the file."
                .to_owned(),
        )),
    }
}
