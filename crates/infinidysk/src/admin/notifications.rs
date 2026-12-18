//! Notification configuration is part of settings. Delivery status lives for this run.
use std::sync::Arc;

use axum::Json;
use axum::extract::State;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;

use super::{Admin, ApiError, Fail};
use crate::config::NotificationDestination;
use crate::notifications::NotificationStatus;

#[derive(Serialize, ToSchema)]
pub(super) struct NotificationReport {
    /// Match this to the settings revision before displaying results beside a destination.
    revision: Uuid,
    #[serde(flatten)]
    status: NotificationStatus,
}

/// Delivery results and overflow since startup. No credentials or response bodies.
#[utoipa::path(get, path = "/api/v1/notifications", tag = "notifications",
    responses((status = 200, body = NotificationReport)))]
pub(super) async fn get_notifications(State(admin): State<Arc<Admin>>) -> Json<NotificationReport> {
    // Settings writes replace the routes under the config write lock. Keep the
    // read guard until both the revision and the route snapshot are captured.
    let store = admin.config.read().await;
    Json(NotificationReport {
        revision: store.revision(),
        status: admin.live.notifications.status(),
    })
}

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct NotificationTest {
    revision: Uuid,
    destination: NotificationDestination,
}

#[derive(Serialize, ToSchema)]
pub(super) struct NotificationTestResult {
    ok: bool,
    error: Option<&'static str>,
}

/// Send one synthetic notification without changing the saved settings or event status.
#[utoipa::path(post, path = "/api/v1/notifications/test", tag = "notifications",
    request_body = NotificationTest, responses((status = 200, body = NotificationTestResult),
    (status = 400, body = ApiError), (status = 409, body = ApiError)))]
pub(super) async fn test_notification(
    State(admin): State<Arc<Admin>>,
    body: Result<Json<NotificationTest>, axum::extract::rejection::JsonRejection>,
) -> Result<Json<NotificationTestResult>, Fail> {
    let Ok(Json(NotificationTest {
        revision,
        mut destination,
    })) = body
    else {
        return Err(Fail::Bad(
            "Expected a revision and a notification destination".into(),
        ));
    };
    {
        let store = admin.config.read().await;
        if revision != store.revision() {
            return Err(Fail::Conflict(
                "Settings changed. Reload them before testing.".into(),
            ));
        }
        if destination.name.trim().is_empty() {
            destination.name = "Test".into();
        }
        destination.restore(store.settings())?;
        // A test may use a deployment-managed credential only with its configured
        // recipient and address policy. Compare effective values after unmasking.
        if store.locked().any(|path| {
            path == "notification_destinations" || path.starts_with("notification_destinations.")
        }) && !store
            .settings()
            .notification_destinations
            .contains(&destination)
        {
            return Err(Fail::Bad("Only saved notification destinations can be tested when the environment sets them.".into()));
        }
    }
    destination.validate()?;
    let result = admin.live.notifications.test(&destination).await;
    Ok(Json(NotificationTestResult {
        ok: result.is_ok(),
        error: result.err(),
    }))
}
