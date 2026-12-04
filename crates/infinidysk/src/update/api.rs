//! The admin API of the update.

use std::sync::Arc;

use axum::Json;
use axum::extract::State;
use serde::Serialize;
use utoipa::ToSchema;

use super::Update;
use super::install::{Method, Reason};
use crate::admin::Admin;

#[derive(Serialize, ToSchema)]
pub struct UpdateView {
    /// How this install gets a newer version.
    method: Method,
    /// Why infinidysk does not update itself; absent when it can.
    reason: Option<Reason>,
    /// What to do instead, as one sentence; set with `reason`.
    advice: Option<String>,
    /// The newer release, when one is out.
    offered: Option<Update>,
}

/// How this install is updated, and the newer release when one is out.
#[utoipa::path(get, path = "/api/v1/update", tag = "status",
    responses((status = 200, body = UpdateView)))]
pub async fn get_update(State(admin): State<Arc<Admin>>) -> Json<UpdateView> {
    let offered = admin.updates.get();
    let reason = admin
        .install
        .blocked(offered.as_ref().map(|update| update.version.as_str()));
    Json(UpdateView {
        method: reason.map_or(Method::InApp, Reason::method),
        advice: reason.map(|reason| admin.install.advice(reason)),
        reason,
        offered,
    })
}
