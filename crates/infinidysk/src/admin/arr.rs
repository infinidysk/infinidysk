//! Arr discovery, connection tests and held reconciliations.

use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use serde::Serialize;
use utoipa::ToSchema;
use uuid::Uuid;

use super::{Admin, ApiError, Fail};
use crate::arr;
use crate::config;

/// What discovery found in each enabled Arr instance: its SAB download clients, whether
/// they are this installation, and the categories they own.
#[utoipa::path(get, path = "/api/v1/arr/status", tag = "arr",
    responses((status = 200, body = arr::ArrStatus)))]
pub(super) async fn get_arr_status(State(admin): State<Arc<Admin>>) -> Json<arr::ArrStatus> {
    Json(admin.arr.status())
}

/// Checks every enabled Arr instance again now; the results show in the Arr status.
#[utoipa::path(post, path = "/api/v1/arr/discover", tag = "arr",
    responses((status = 202, description = "Discovery started")))]
pub(super) async fn post_arr_discover(State(admin): State<Arc<Admin>>) -> StatusCode {
    admin.arr.rediscover();
    StatusCode::ACCEPTED
}

#[derive(Serialize, ToSchema)]
pub(super) struct ArrTest {
    /// The Arr's version when it answered with this key and type.
    version: Option<String>,
    /// Why it did not.
    error: Option<String>,
}

/// Checks that an Arr instance, saved or not, answers with its key and type. A masked
/// key is the saved key of the instance with the same id.
#[utoipa::path(post, path = "/api/v1/arr/test", tag = "arr", request_body = config::ArrInstance,
    responses((status = 200, body = ArrTest), (status = 400, body = ApiError)))]
pub(super) async fn post_arr_test(
    State(admin): State<Arc<Admin>>,
    Json(mut instance): Json<config::ArrInstance>,
) -> Result<Json<ArrTest>, Fail> {
    let store = admin.config.read().await;
    if let Some(saved) = store
        .settings()
        .arr_instances
        .iter()
        .find(|a| a.id == instance.id)
    {
        instance
            .check_edit(saved)
            .map_err(|error| Fail::Bad(error.to_string()))?;
        instance.api_key.restore(&saved.api_key);
    } else if instance.api_key.0 == config::MASK {
        return Err(Fail::Bad("no saved API key for this instance".to_owned()));
    }
    drop(store);
    if instance.name.trim().is_empty() {
        instance.name = format!("{:?}", instance.profile);
    }
    instance
        .validate("Arr instance")
        .map_err(|error| Fail::Bad(error.to_string()))?;
    let arr = crate::app::to_arr(&instance);
    Ok(Json(
        match infinidysk_arr::version(admin.arr.http(), &arr).await {
            Ok(version) => ArrTest {
                version: (arr.profile != infinidysk_arr::Profile::HolyArrs).then_some(version),
                error: None,
            },
            Err(error) => {
                tracing::warn!(
                    target: "infinidysk::admin",
                    arr = %arr.name,
                    reason = %error,
                    "Arr connection test failed",
                );
                ArrTest {
                    version: None,
                    error: Some(error.to_string()),
                }
            }
        },
    ))
}

/// Daily reconciliations held for deleting more than 5 % of an Arr's items.
#[utoipa::path(get, path = "/api/v1/arr/reconcile", tag = "arr",
    responses((status = 200, body = Vec<arr::HeldReconcile>)))]
pub(super) async fn get_reconcile(
    State(admin): State<Arc<Admin>>,
) -> Json<Vec<arr::HeldReconcile>> {
    Json(admin.arr.held().await)
}

#[derive(Serialize, ToSchema)]
pub(super) struct Reconciled {
    /// Items deleted; reviewed files the Arr has again, or whose item changed, stay.
    deleted: usize,
}

/// Deletes the reviewed files of a held reconciliation that the Arr still lacks.
#[utoipa::path(post, path = "/api/v1/arr/reconcile/{instance}/{at}/confirm", tag = "arr",
    params(("instance" = Uuid, Path), ("at" = i64, Path, description = "`at_ms` of the held run")),
    responses((status = 200, body = Reconciled), (status = 404, body = ApiError),
        (status = 503, body = ApiError)))]
pub(super) async fn post_reconcile_confirm(
    State(admin): State<Arc<Admin>>,
    Path((instance, at)): Path<(Uuid, i64)>,
) -> Result<Json<Reconciled>, Fail> {
    match admin.arr.confirm_held(instance, at).await {
        Ok(Some(deleted)) => Ok(Json(Reconciled { deleted })),
        Ok(None) => Err(Fail::NotFound),
        Err(error) => Err(Fail::Unavailable(format!(
            "could not check the Arr: {error}"
        ))),
    }
}

/// Forgets a held reconciliation without deleting anything.
#[utoipa::path(delete, path = "/api/v1/arr/reconcile/{instance}/{at}", tag = "arr",
    params(("instance" = Uuid, Path), ("at" = i64, Path, description = "`at_ms` of the held run")),
    responses((status = 204), (status = 500, body = ApiError)))]
pub(super) async fn delete_reconcile(
    State(admin): State<Arc<Admin>>,
    Path((instance, at)): Path<(Uuid, i64)>,
) -> Result<StatusCode, Fail> {
    admin.arr.drop_held(instance, at).await.map_err(|error| {
        tracing::warn!(
            target: "infinidysk::admin",
            reason = %error,
            "forgetting a held reconciliation failed",
        );
        Fail::Internal
    })?;
    Ok(StatusCode::NO_CONTENT)
}
