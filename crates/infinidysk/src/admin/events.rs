//! The server-sent event stream.

use std::convert::Infallible;
use std::sync::Arc;

use axum::extract::State;
use axum::response::IntoResponse;
use axum::response::sse::{Event, KeepAlive, Sse};
use futures_util::stream;
use infinidysk_db::Change;
use tokio::sync::broadcast::error::RecvError;

use super::Admin;
#[allow(unused_imports)] // Named in the docs of `get_events`.
use crate::metrics;

/// Server-sent events naming what changed: `queue`, `history`, `health` or `torrents`;
/// refetch that list. `resync` means notices were dropped: refetch everything. `live`
/// carries a [`metrics::LiveView`] as JSON every 2 s.
#[utoipa::path(get, path = "/api/v1/events", tag = "events",
    responses((status = 200, content_type = "text/event-stream", body = String)))]
pub(super) async fn get_events(State(admin): State<Arc<Admin>>) -> impl IntoResponse {
    let state = (
        admin.queue.db().subscribe(),
        admin.metrics.subscribe(),
        admin.cancel.clone(),
    );
    let events = stream::unfold(state, |(mut changes, mut live, cancel)| async move {
        let name = tokio::select! {
            () = cancel.cancelled() => return None,
            changed = live.changed() => {
                changed.ok()?;
                let data = serde_json::to_string(&*live.borrow_and_update()).ok()?;
                let event = Event::default().event("live").data(data);
                return Some((Ok::<_, Infallible>(event), (changes, live, cancel)));
            }
            change = changes.recv() => match change {
                Ok(Change::Queue) => "queue",
                Ok(Change::History) => "history",
                Ok(Change::Health) => "health",
                Ok(Change::Torrents) => "torrents",
                Err(RecvError::Lagged(_)) => "resync",
                Err(RecvError::Closed) => return None,
            },
        };
        // Browsers drop events with empty data.
        let event = Event::default().event(name).data(name);
        Some((Ok(event), (changes, live, cancel)))
    });
    // nginx-style proxies otherwise hold events back until their buffer fills.
    (
        [("x-accel-buffering", "no")],
        Sse::new(events).keep_alive(KeepAlive::default()),
    )
}
