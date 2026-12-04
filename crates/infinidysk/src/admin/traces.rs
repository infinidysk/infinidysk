//! Open reads, read tracing and traces.

use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::header;
use axum::response::{IntoResponse, Response};
use infinidysk_core::trace::Summary;
use infinidysk_vfs::{Delivery, Session, Tracing};
use serde::{Deserialize, Serialize};
use serde_json::json;
use utoipa::{IntoParams, ToSchema};
use uuid::Uuid;

use super::{Admin, ApiError, Fail};
use crate::metrics::unix_ms;

/// Events a trace keeps unless the request says otherwise (a few MB).
pub const TRACE_CAPACITY: usize = 100_000;
const MAX_TRACE_CAPACITY: usize = 1_000_000;
const MAX_TRACE_MINUTES: u32 = 24 * 60;

#[derive(Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum DeliveryView {
    Fuse,
    Webdav,
}

#[derive(Serialize, ToSchema)]
pub(super) struct ReadView {
    id: u64,
    item_id: Uuid,
    path: String,
    delivery: DeliveryView,
    /// Process, pid and uid/gid (FUSE), or user agent and address (`WebDAV`). Best effort.
    client: String,
    /// Unix milliseconds.
    opened_at: i64,
    closed_at: Option<i64>,
    size: u64,
    /// Bytes returned to the reader.
    served: u64,
    position: u64,
    traced: bool,
    /// Player id from a signed `/view` link.
    player: Option<String>,
    /// Stream wait of the first read that returned bytes: from its first pending poll to
    /// its bytes, 0 when they were ready. Excludes FUSE ordering and handle-lock waits
    /// and time before that read; not click-to-play time.
    first_byte_ms: Option<u64>,
    /// Waits for data of at least 1 s, other than for the first byte and the first byte
    /// after a seek.
    stalls: u64,
    stall_ms: u64,
    seeks: u64,
    /// FUSE file handle, once the open replied.
    handle: Option<u64>,
    /// FUSE read requests in the daemon and not answered yet, oldest first.
    pending: Vec<PendingView>,
}

/// A FUSE read request in the daemon, as of the response.
#[derive(Serialize, ToSchema)]
pub(super) struct PendingView {
    /// FUSE request id, as in trace `request` events.
    request: u64,
    offset: u64,
    size: u32,
    /// Since it reached the daemon.
    age_ms: u64,
    /// `order` (behind earlier reads of the handle), `handle_lock` or `read`.
    stage: &'static str,
    /// Time in `stage`.
    stage_ms: u64,
}

pub(super) fn read_view(session: &Session, now: Instant) -> ReadView {
    let (stalls, stalled) = session.stalls();
    let ms = |d: Duration| u64::try_from(d.as_millis()).unwrap_or(u64::MAX);
    ReadView {
        id: session.id,
        item_id: session.item.0,
        path: session.path.clone(),
        delivery: match session.delivery {
            Delivery::Fuse => DeliveryView::Fuse,
            Delivery::WebDav => DeliveryView::Webdav,
        },
        client: session.client.clone(),
        opened_at: unix_ms(session.opened_at),
        closed_at: session.closed_at().map(unix_ms),
        size: session.size,
        served: session.served(),
        position: session.pos(),
        traced: session.trace.is_some(),
        player: session.player.clone(),
        first_byte_ms: session.first_byte().map(ms),
        stalls,
        stall_ms: ms(stalled),
        seeks: session.seeks(),
        handle: session.handle(),
        pending: session
            .requests_at(now)
            .into_iter()
            .map(|r| PendingView {
                request: r.request,
                offset: r.offset,
                size: r.size,
                age_ms: ms(r.age),
                stage: r.stage.label(),
                stage_ms: ms(r.stage_age),
            })
            .collect(),
    }
}

#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub(super) struct ReadsQuery {
    /// Only reads opened through a `/view` link with this player id.
    player: Option<String>,
}

/// Files open through FUSE or `WebDAV` now, oldest first.
#[utoipa::path(get, path = "/api/v1/reads", tag = "tracing", params(ReadsQuery),
    responses((status = 200, body = [ReadView])))]
pub(super) async fn get_reads(
    State(admin): State<Arc<Admin>>,
    Query(query): Query<ReadsQuery>,
) -> Json<Vec<ReadView>> {
    Json(
        admin
            .vfs
            .sessions()
            .open()
            .iter()
            .filter(|s| query.player.is_none() || s.player == query.player)
            .map(|s| read_view(s, Instant::now()))
            .collect(),
    )
}

#[derive(Serialize, ToSchema)]
pub(super) struct TracingView {
    /// Unix milliseconds; absent while tracing is off.
    until: Option<i64>,
    /// Events kept per trace.
    capacity: usize,
}

fn tracing_view(tracing: Option<Tracing>) -> TracingView {
    let now = Instant::now();
    TracingView {
        until: tracing.map(|t| unix_ms(SystemTime::now() + t.until.saturating_duration_since(now))),
        capacity: tracing.map_or(TRACE_CAPACITY, |t| t.capacity),
    }
}

/// Whether new reads are being traced.
#[utoipa::path(get, path = "/api/v1/tracing", tag = "tracing",
    responses((status = 200, body = TracingView)))]
pub(super) async fn get_tracing(State(admin): State<Arc<Admin>>) -> Json<TracingView> {
    Json(tracing_view(admin.vfs.sessions().tracing()))
}

#[derive(Deserialize, ToSchema)]
pub(super) struct TracingRequest {
    /// Trace reads opened in the next this many minutes (at most 1440); 0 stops.
    minutes: u32,
    /// Events kept per trace; default 100000, at most 1000000.
    capacity: Option<usize>,
}

/// Starts or stops tracing new reads. Reads already open are not affected.
#[utoipa::path(put, path = "/api/v1/tracing", tag = "tracing", request_body = TracingRequest,
    responses((status = 200, body = TracingView), (status = 400, body = ApiError)))]
pub(super) async fn put_tracing(
    State(admin): State<Arc<Admin>>,
    Json(request): Json<TracingRequest>,
) -> Result<Json<TracingView>, Fail> {
    if request.minutes > MAX_TRACE_MINUTES {
        return Err(Fail::Bad(format!(
            "minutes must be at most {MAX_TRACE_MINUTES}"
        )));
    }
    let capacity = request.capacity.unwrap_or(TRACE_CAPACITY);
    if !(1000..=MAX_TRACE_CAPACITY).contains(&capacity) {
        return Err(Fail::Bad(format!(
            "capacity must be 1000-{MAX_TRACE_CAPACITY}"
        )));
    }
    let tracing = (request.minutes > 0).then(|| Tracing {
        until: Instant::now() + Duration::from_secs(u64::from(request.minutes) * 60),
        capacity,
    });
    admin.vfs.sessions().set_tracing(tracing);
    Ok(Json(tracing_view(tracing)))
}

#[derive(Serialize, ToSchema)]
pub(super) struct TraceView {
    #[serde(flatten)]
    read: ReadView,
    /// Stall totals and their causes; see the trace viewer.
    #[schema(value_type = Object)]
    summary: Summary,
}

/// Traced reads, open and the last 20 finished, newest first.
#[utoipa::path(get, path = "/api/v1/traces", tag = "tracing",
    responses((status = 200, body = [TraceView])))]
pub(super) async fn get_traces(State(admin): State<Arc<Admin>>) -> Json<Vec<TraceView>> {
    Json(
        admin
            .vfs
            .sessions()
            .traced()
            .iter()
            .filter_map(|s| {
                Some(TraceView {
                    summary: s.trace.as_ref()?.summary(),
                    read: read_view(s, Instant::now()),
                })
            })
            .collect(),
    )
}

/// One trace as JSON lines: a header (`read`, `providers` by id, `summary`, `dropped`,
/// `clock`, `limits`, `coverage`), then one event per line in time order.
#[utoipa::path(get, path = "/api/v1/traces/{id}", tag = "tracing",
    params(("id" = u64, Path)),
    responses((status = 200, content_type = "application/x-ndjson", body = String),
        (status = 404, body = ApiError)))]
pub(super) async fn get_trace(
    State(admin): State<Arc<Admin>>,
    Path(id): Path<u64>,
) -> Result<Response, Fail> {
    let body = trace_body(&admin, id, false).await?;
    Ok(([(header::CONTENT_TYPE, "application/x-ndjson")], body).into_response())
}

/// One trace to share in a bug report: as [`get_trace`], with the server version and
/// tuning in the header, the path cut to its extension, and providers named
/// `provider-N`.
#[utoipa::path(get, path = "/api/v1/traces/{id}/export", tag = "tracing",
    params(("id" = u64, Path)),
    responses((status = 200, content_type = "application/x-ndjson", body = String),
        (status = 404, body = ApiError)))]
pub(super) async fn export_trace(
    State(admin): State<Arc<Admin>>,
    Path(id): Path<u64>,
) -> Result<Response, Fail> {
    let body = trace_body(&admin, id, true).await?;
    let file = format!("attachment; filename=\"trace-{id}.ndjson\"");
    Ok((
        [
            (header::CONTENT_TYPE, "application/x-ndjson".to_owned()),
            (header::CONTENT_DISPOSITION, file),
        ],
        body,
    )
        .into_response())
}

pub(super) async fn trace_body(admin: &Admin, id: u64, redact: bool) -> Result<String, Fail> {
    let session = admin.vfs.sessions().get(id).ok_or(Fail::NotFound)?;
    let trace = session.trace.as_ref().ok_or(Fail::NotFound)?;
    let (records, dropped) = trace.records();
    // Taken after the records, so no exported event or pending arrival is past it.
    let exported = Instant::now();
    let exported_unix_ns = infinidysk_core::trace::unix_ns(SystemTime::now());
    let mut read = read_view(&session, exported);
    let mut providers = admin.client.provider_names();
    let mut header = json!({});
    if redact {
        read.path = std::path::Path::new(&read.path).extension().map_or_else(
            || "file".to_owned(),
            |e| format!("file.{}", e.to_string_lossy()),
        );
        read.item_id = Uuid::nil();
        for (i, name) in providers.iter_mut().enumerate() {
            *name = format!("provider-{}", i + 1);
        }
        header["version"] = json!(crate::update::VERSION);
        let default_cache_dir = admin.live.default_cache_dir();
        let mut tuning = crate::app::effective_tuning(
            &admin.config.read().await.settings().performance,
            default_cache_dir,
        );
        // Folder names can carry a user name; whether it is the default is what helps.
        let shown = if tuning.disk_cache_dir == default_cache_dir {
            "<config>/cache"
        } else {
            "<custom>"
        };
        shown.clone_into(&mut tuning.disk_cache_dir);
        header["tuning"] = json!(tuning);
    }
    header["read"] = json!(read);
    header["providers"] = json!(providers);
    let summary = Summary::until(&records, dropped, Some(trace.at_ns(exported)));
    let events = summary.events;
    header["summary"] = json!(summary);
    header["dropped"] = json!(dropped);
    header["clock"] = json!({
        "started_unix_ns": trace.started_unix_ns(),
        "exported_unix_ns": exported_unix_ns,
        "exported_at_ns": trace.at_ns(exported),
        "note": TRACE_CLOCK_NOTE,
    });
    header["limits"] = json!({
        "capacity": trace.capacity(),
        "events": events,
        "dropped": dropped,
        "min_idle_ms": 50,
    });
    header["coverage"] = json!(trace_coverage(&session, dropped));
    let mut body = header.to_string();
    for record in &records {
        body.push('\n');
        body.push_str(&serde_json::to_string(record).map_err(|_| Fail::Internal)?);
    }
    body.push('\n');
    Ok(body)
}

const TRACE_CLOCK_NOTE: &str = "at_ns counts from the trace start on a monotonic clock. Wall \
    time of an event is started_unix_ns + at_ns; the wall clock is read once, so a later \
    clock step does not bend durations. exported_at_ns is the export on the same scale: a \
    pending request's age runs to it.";

/// What this trace cannot show, so a reader does not take a gap for an answer.
fn trace_coverage(session: &Session, dropped: u64) -> Vec<&'static str> {
    let mut notes = Vec::new();
    match session.delivery {
        Delivery::Fuse => {
            notes.push(
                "FUSE requests are timed from their arrival in the daemon. Time in the \
                 kernel before that (its queue, page cache hits, readahead decisions) and \
                 player behaviour are not visible.",
            );
            if session.handle().is_none() {
                notes.push("No open reply was recorded: the open failed, or is still running.");
            }
        }
        Delivery::WebDav => {
            notes.push("WebDAV reads are not timed per request; only stream events are recorded.");
        }
    }
    if dropped > 0 {
        notes.push(
            "Events between the kept start and the kept end were dropped, marked by a \
             dropped event: request counts, gaps and stage totals cover the kept events \
             only. Time across the dropped part counts as neither a gap nor a stage.",
        );
    }
    if session.closed_at().is_none() {
        notes.push("The read is still open: totals run to the export, not to the end.");
    }
    notes
}
