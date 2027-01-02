//! Support packs: a ZIP of recent logs, settings and status to attach to a bug report,
//! with secrets removed.

use std::collections::{BTreeMap, HashMap};
use std::io::{Cursor, Write as _};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::Json;
use axum::extract::{Query, State};
use axum::http::header;
use axum::response::{IntoResponse, Response};
use regex::{Captures, Regex};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use utoipa::ToSchema;

use super::settings::PerformanceQuery;
use super::{Admin, Fail, Page};
use crate::config::{MASK, Settings};
use crate::logs::{self, Level};
use crate::update::{BUILD, COMMIT, VERSION};
use crate::{metrics, quota};

/// Bumped when entries change meaning, so tooling can tell packs apart. 2: trace headers
/// carry `clock`, `limits` and `coverage`; request events; `status/resources.json`;
/// `traces/fuse-ops.json`; `generated_unix_ms`. 3: `status/memory.json` (process memory,
/// glibc `mallinfo2`, tracked subsystems, THP state, thread names, recent idle trims) and
/// `status/malloc-info.xml` on Linux glibc. 4: `status/runtime.json` (Tokio runtime load
/// and scheduler lag). 5: `status/debrid.json`. 6: `status/torrents.json`.
/// 7: `status/hosted-health.json`.
const PACK_VERSION: u32 = 7;
const MAX_NOTE_CHARS: usize = 10_000;
const HISTORY: usize = 50;
const WARNINGS: usize = 1000;
const REDACTED: &str = "[REDACTED]";
/// A section that takes longer is left out, so one hung part cannot hold up the pack.
const SECTION_TIMEOUT: Duration = Duration::from_secs(10);

const README: &str = "\
infinidysk support pack

Attach this file to a bug report. It holds recent logs, settings and status; the server
keeps no copy of it.

  NOTE.txt               What the user wrote when generating the pack (when given).
  manifest.json          Pack version, what was collected, sections that failed, and how
                         many values were redacted. generated_unix_ms is the wall clock
                         when the pack was started.
  system.json            Version, OS, architecture, database type, mount state and
                         selected environment variables.
  settings.json          Saved settings with passwords, keys and usernames masked, plus
                         the settings fixed by environment variables.
  status/*.json          Live provider and connection stats, performance and cache, file
                         health, the queue, recent history, Arr discovery, provider usage.
  status/debrid.json     Debrid accounts: state and reason, plan, traffic since the start,
                         how many files each serves and when it was last checked.
  status/torrents.json   Torrent jobs, unfinished ones and then the latest finished ones:
                         state, progress and the reason of a wait, failure or refusal.
  status/hosted-health.json
                         How the files of each debrid account are doing, and up to 50 files
                         in trouble, the worst first: state, reason, times and the damaged
                         byte ranges.
  status/live.json       The latest 2 s sample. reads[].pending lists FUSE requests in the
                         daemon with their stage and age when the pack was built.
  status/resources.json  Memory evidence for the last 10 minutes, one sample per 2 s:
                         memory.current and limit, swap (read once a minute, at swap_at),
                         memory.events and memory pressure (PSI).
  status/runtime.json    Load of the primary Tokio runtime for the last 10 minutes, one
                         sample per 2 s: busy share of its threads, tasks, the shared
                         queue, and how late a timer task ran. notes says what each number
                         can miss.
  status/memory.json     Point-in-time process memory, glibc allocator stats (in_use vs
                         OS RSS), in-flight decode and cache bytes, THP state, thread
                         counts by name and recent idle memory trims.
  status/malloc-info.xml Raw glibc per-arena allocator XML (Linux glibc only).
  logs/recent.jsonl      The last events kept in memory, one JSON object per line.
  logs/warnings.jsonl    The last warnings and errors from the log files on disk.
  import-report.txt      What the upgrade from C# carried over and left behind (on
                         installs imported from C#).
  traces/                Read traces, when included: index.json lists them, one NDJSON
                         file per trace (header line, then one event per line).
                         fuse-ops.json lists FUSE metadata calls (lookup, getattr,
                         readlink, open, opendir and more) of 1 ms or more while
                         tracing was on (inodes, no paths).

Timing terms

  Clock          Trace event times (at_ns) count from the trace start on a monotonic
                 clock. Wall time = header clock.started_unix_ns + at_ns, to line up with
                 player logs. The host and player clocks may differ.
  Open           opened.before_ns: open work before the stream started (path, caller and
                 metadata lookups). The event's at_ns: the rest, to the open reply.
  Request        A FUSE read from its arrival in the daemon to the daemon's reply. Stages:
                 order (waiting for earlier reads of the handle), handle_lock (waiting
                 for the handle's reader), read (in the stream, including segment waits).
                 A request ends with data, error, or cancelled (interrupted).
  first_request_ns  Trace start to the first read request reaching the daemon.
  first_reply_ns    That first request's time in the daemon.
  first_byte_ns  Stream fetch latency: the reader's first prefetch window to its first
                 bytes. Not the daemon's request time, not click-to-play.
  first_byte_ms  (reads) Stream wait of the first read that returned bytes. Excludes
                 ordering and lock waits and everything before that read.
  hosted         (torrent files) link_asked to link_given or link_refused: the service makes
                 a link. sent to answered: the first byte of its file host. answered to
                 ended: the transfer, and the time it paused because enough was read
                 ahead. waiting to waited: a read had to wait; summary.causes
                 splits that time into link, latency (first byte), transfer and other
                 (a place at the file host, or a pause before the next try).
  no_request_ns  After the first request, time with no read request in the daemon. The
                 kernel, its page cache or the player had it; the pack cannot tell which.
  client_ns      Time between stream reads (Idle events). Includes ordering and lock
                 waits; not proof the player paused.

What a pack cannot show: time a request spent in the kernel before the daemon got it,
reads the kernel answered from its page cache, what the player did, and which thread a
memory stall hit. Pressure (PSI) shows that tasks in the cgroup stalled on memory, not
which ones; swap in use alone does not show a stall.

Privacy: passwords, API keys, debrid tokens, the usernames of providers and torrent
logins, credentials in URLs and public IP addresses are removed. File paths, release
names, host names and private network addresses stay, because they are needed to diagnose
problems. Review the pack and share it only with people you trust.
";

#[derive(Deserialize, ToSchema)]
pub(super) struct SupportPackRequest {
    /// What happened and when; at most 10000 characters.
    note: Option<String>,
    /// Add the read traces the server still holds.
    #[serde(default)]
    include_traces: bool,
}

/// Builds a support pack; it is not kept on the server.
#[utoipa::path(post, path = "/api/v1/support-pack", tag = "status",
    request_body = SupportPackRequest,
    responses((status = 200, content_type = "application/zip", body = String),
        (status = 400, body = super::ApiError)))]
pub(super) async fn post_support_pack(
    State(admin): State<Arc<Admin>>,
    Json(request): Json<SupportPackRequest>,
) -> Result<Response, Fail> {
    let note = request
        .note
        .map(|n| n.trim().to_owned())
        .filter(|n| !n.is_empty());
    if note
        .as_ref()
        .is_some_and(|n| n.chars().count() > MAX_NOTE_CHARS)
    {
        return Err(Fail::Bad(format!(
            "note must be at most {MAX_NOTE_CHARS} characters"
        )));
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let stamp = Stamp::of(now.as_secs(), now.as_millis());
    let pack = build(&admin, note, request.include_traces, stamp).await?;
    tracing::info!(
        bytes = pack.len(),
        traces = request.include_traces,
        "built a support pack"
    );
    let file = format!("attachment; filename=\"infinidysk-support-{VERSION}-{stamp}.zip\"");
    Ok((
        [
            (header::CONTENT_TYPE, "application/zip".to_owned()),
            (header::CONTENT_DISPOSITION, file),
            (header::CACHE_CONTROL, "no-store".to_owned()),
        ],
        pack,
    )
        .into_response())
}

/// A UTC time of day, for the file name and ZIP entry times.
#[derive(Clone, Copy)]
struct Stamp {
    year: i64,
    month: i64,
    day: i64,
    secs: u64,
    unix_ms: u128,
}

impl Stamp {
    fn of(unix_secs: u64, unix_ms: u128) -> Self {
        let days = i64::try_from(unix_secs / 86_400).unwrap_or(0);
        let (year, month, day) = quota::civil(days);
        Self {
            year,
            month,
            day,
            secs: unix_secs % 86_400,
            unix_ms,
        }
    }

    fn zip_time(self) -> zip::DateTime {
        let n = |v: i64| u8::try_from(v).unwrap_or(1);
        let t = |v: u64| u8::try_from(v).unwrap_or(0);
        zip::DateTime::from_date_and_time(
            u16::try_from(self.year).unwrap_or(1980),
            n(self.month),
            n(self.day),
            t(self.secs / 3600),
            t(self.secs / 60 % 60),
            t(self.secs % 60),
        )
        .unwrap_or_default()
    }

    fn rfc3339(self) -> String {
        format!(
            "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
            self.year,
            self.month,
            self.day,
            self.secs / 3600,
            self.secs / 60 % 60,
            self.secs % 60
        )
    }
}

impl std::fmt::Display for Stamp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{:04}{:02}{:02}-{:02}{:02}{:02}Z",
            self.year,
            self.month,
            self.day,
            self.secs / 3600,
            self.secs / 60 % 60,
            self.secs % 60
        )
    }
}

/// Entries by name, and why any section is missing.
#[derive(Default)]
struct Pack {
    entries: Vec<(String, String)>,
    failed: BTreeMap<String, String>,
}

impl Pack {
    fn add(&mut self, name: &str, body: String) {
        self.entries.push((name.to_owned(), body));
    }

    fn json(&mut self, name: &str, value: Result<impl Serialize, Fail>) {
        match value.map(|v| serde_json::to_string_pretty(&v)) {
            Ok(Ok(body)) => self.add(name, body),
            Ok(Err(e)) => {
                self.failed.insert(name.to_owned(), e.to_string());
            }
            Err(_) => {
                self.failed
                    .insert(name.to_owned(), "could not be collected".to_owned());
            }
        }
    }

    /// `value` within [`SECTION_TIMEOUT`], else records `name` as timed out.
    async fn timed<T>(&mut self, name: &str, value: impl Future<Output = T>) -> Option<T> {
        let value = tokio::time::timeout(SECTION_TIMEOUT, value).await.ok();
        if value.is_none() {
            self.failed.insert(
                name.to_owned(),
                format!("timed out after {} s", SECTION_TIMEOUT.as_secs()),
            );
        }
        value
    }

    async fn section<T: Serialize>(
        &mut self,
        name: &str,
        value: impl Future<Output = Result<T, Fail>>,
    ) {
        if let Some(value) = self.timed(name, value).await {
            self.json(name, value);
        }
    }
}

// ponytail: the pack is built in memory; retained traces set the ceiling. Stream it with
// `ZipWriter::new_stream` if packs grow too large.
async fn build(
    admin: &Arc<Admin>,
    note: Option<String>,
    include_traces: bool,
    stamp: Stamp,
) -> Result<Vec<u8>, Fail> {
    let state = || State(admin.clone());
    let mut pack = Pack::default();
    pack.add("README.txt", README.to_owned());
    if let Some(note) = note {
        pack.add("NOTE.txt", note + "\n");
    }

    let (redactor, settings) = {
        let store = admin.config.read().await;
        let settings = masked_copy(store.settings());
        let locked: Vec<String> = store.locked().collect();
        (
            Redactor::new(store.settings()),
            json!({ "settings": settings, "locked": locked }),
        )
    };
    pack.json("settings.json", Ok(settings));
    pack.json("system.json", Ok(system(admin)));
    pack.section("status/live.json", async {
        Ok(metrics::get_live(state()).await.0)
    })
    .await;
    pack.json(
        "status/resources.json",
        Ok(admin.metrics.resource_history()),
    );
    pack.json("status/runtime.json", Ok(admin.metrics.runtime_history()));
    if let Some(memory) = pack
        .timed("status/memory.json", admin.metrics.memory_snapshot())
        .await
    {
        pack.json("status/memory.json", Ok(memory));
    }
    if infinidysk_allocator::SUPPORTED {
        let xml = tokio::task::spawn_blocking(infinidysk_allocator::info_xml);
        match pack.timed("status/malloc-info.xml", xml).await {
            Some(Ok(Some(body))) => pack.add("status/malloc-info.xml", body),
            Some(Ok(None)) => {
                pack.failed.insert(
                    "status/malloc-info.xml".to_owned(),
                    "could not be collected".to_owned(),
                );
            }
            Some(Err(e)) => {
                pack.failed
                    .insert("status/malloc-info.xml".to_owned(), e.to_string());
            }
            None => {}
        }
    }
    pack.section("status/performance.json", async {
        let query = Query(PerformanceQuery { dir: None });
        Ok(super::settings::get_performance(state(), query).await.0)
    })
    .await;
    pack.section("status/health.json", async {
        super::health::get_health_summary(state())
            .await
            .map(|j| j.0)
    })
    .await;
    pack.section("status/queue.json", async {
        super::queue::get_queue(state()).await.map(|j| j.0)
    })
    .await;
    let page = Page {
        limit: Some(HISTORY),
        offset: None,
    };
    pack.section("status/history.json", async {
        super::history::get_history(
            state(),
            Query(page),
            Query(super::history::HistoryFilter::default()),
        )
        .await
        .map(|j| j.0)
    })
    .await;
    pack.section("status/arr.json", async {
        Ok(super::arr::get_arr_status(state()).await.0)
    })
    .await;
    pack.section("status/provider-usage.json", async {
        Ok(quota::get_provider_usage(state()).await.0)
    })
    .await;
    pack.section("status/debrid.json", async {
        admin.debrid.view().await.map_err(Fail::from)
    })
    .await;
    pack.section("status/torrents.json", async {
        super::torrents::recent(admin, i64::try_from(HISTORY).unwrap_or(i64::MAX)).await
    })
    .await;
    pack.section("status/hosted-health.json", async {
        crate::debrid::health_api::in_trouble(admin).await
    })
    .await;
    let report = crate::upgrade::get_upgrade_report(state());
    match pack.timed("import-report.txt", report).await {
        Some(Ok(j)) => {
            if let Some(report) = j.0.report {
                pack.add("import-report.txt", report);
            }
        }
        Some(Err(_)) => {
            pack.failed.insert(
                "import-report.txt".to_owned(),
                "could not be collected".to_owned(),
            );
        }
        None => {}
    }
    pack.add(
        "logs/recent.jsonl",
        lines(&logs::LOGS.snapshot(Level::Trace, None)),
    );
    let warnings = tokio::task::spawn_blocking(|| logs::warnings(WARNINGS));
    match pack.timed("logs/warnings.jsonl", warnings).await {
        Some(Ok(warnings)) => pack.add("logs/warnings.jsonl", lines(&warnings)),
        Some(Err(e)) => {
            pack.failed
                .insert("logs/warnings.jsonl".to_owned(), e.to_string());
        }
        None => {}
    }
    if include_traces {
        pack.section("traces/index.json", async {
            Ok(super::traces::get_traces(state()).await.0)
        })
        .await;
        pack.json("traces/fuse-ops.json", Ok(fuse_ops(admin)));
        for session in admin.vfs.sessions().traced() {
            let name = format!("traces/{}.ndjson", session.id);
            match pack
                .timed(&name, super::traces::trace_body(admin, session.id, false))
                .await
            {
                Some(Ok(body)) => pack.add(&name, body),
                // Dropped between listing and reading.
                Some(Err(_)) => {
                    pack.failed.insert(name, "no longer kept".to_owned());
                }
                None => {}
            }
        }
    }

    tokio::task::spawn_blocking(move || write(pack, redactor, include_traces, stamp))
        .await
        .map_err(|e| {
            tracing::warn!(reason = %e, "building a support pack failed");
            Fail::Internal
        })?
        .map_err(|e| {
            tracing::warn!(reason = %e, "writing a support pack failed");
            Fail::Internal
        })
}

/// Settings with secrets, usernames, the rclone RC destination and the provider proxy
/// address masked.
fn masked_copy(settings: &Settings) -> Settings {
    let mut settings = settings.masked();
    for p in &mut settings.providers {
        mask(&mut p.username);
    }
    mask(&mut settings.webdav.user);
    for client in &mut settings.torrents.clients {
        mask(&mut client.username);
    }
    let rc = &mut settings.rclone_rc;
    for value in [&mut rc.user, &mut rc.url, &mut rc.fs] {
        mask(value);
    }
    let proxy = &mut settings.network.provider_proxy;
    for value in [&mut proxy.host, &mut proxy.username] {
        mask(value);
    }
    let bucket = &mut settings.par2_bucket;
    for value in [&mut bucket.endpoint, &mut bucket.bucket, &mut bucket.prefix] {
        mask(value);
    }
    settings
}

/// The bucket keys and what names the bucket in logs: the endpoint host and the bucket.
/// The prefix is masked in the settings only; the default would match the app's name.
fn bucket_identifiers(bucket: &crate::config::Par2Bucket) -> [String; 4] {
    let host = reqwest::Url::parse(&bucket.endpoint)
        .ok()
        .and_then(|url| url.host_str().map(str::to_owned))
        .unwrap_or_default();
    [
        bucket.access_key_id.0.clone(),
        bucket.secret_access_key.0.clone(),
        host,
        bucket.bucket.clone(),
    ]
}

fn mask(value: &mut String) {
    if !value.is_empty() {
        MASK.clone_into(value);
    }
}

/// Slow and unfinished FUSE metadata calls noted while tracing, by inode; paths stay out.
fn fuse_ops(admin: &Admin) -> Value {
    let sessions = admin.vfs.sessions();
    let ops = sessions.fuse_ops();
    let listed: Vec<Value> = ops
        .listed
        .iter()
        .map(|op| {
            json!({
                "op": op.op,
                "request": op.request,
                "inode": op.inode,
                "child_inode": op.child,
                "arrived_unix_ns": infinidysk_core::trace::unix_ns(op.arrived),
                "took_us": u64::try_from(op.took.as_micros()).unwrap_or(u64::MAX),
                "errno": op.errno,
            })
        })
        .collect();
    let pending: Vec<Value> = sessions
        .pending_ops()
        .iter()
        .map(|op| {
            json!({
                "op": op.op,
                "request": op.request,
                "inode": op.inode,
                "arrived_unix_ns": infinidysk_core::trace::unix_ns(op.arrived),
                "age_us": u64::try_from(op.age.as_micros()).unwrap_or(u64::MAX),
            })
        })
        .collect();
    json!({
        "note": "Only while tracing was on, since the server started. Calls under \
                 min_took_us are counted in fast, not listed; the oldest listed calls \
                 go first (dropped). Times are the daemon's: from the call's arrival to \
                 its reply. open's inode matches the trace's opened event; lookup's \
                 inode is the parent directory and its child_inode is the one an open \
                 names. pending lists lookup, getattr, readlink, open and opendir calls \
                 with no reply at export, oldest first, with their age at export.",
        "min_took_us": u64::try_from(infinidysk_vfs::FuseOps::MIN.as_micros()).unwrap_or(u64::MAX),
        "max_listed": infinidysk_vfs::FuseOps::KEPT,
        "seen": ops.seen,
        "fast": ops.fast,
        "dropped": ops.dropped,
        "ops": listed,
        "pending": pending,
    })
}

fn lines<T: Serialize>(items: &[T]) -> String {
    items
        .iter()
        .filter_map(|i| serde_json::to_string(i).ok())
        .map(|l| l + "\n")
        .collect()
}

/// Environment variables shown with their values; others under our prefix by name only.
const SHOWN_ENV: [&str; 14] = [
    "INFINIDYSK_LISTEN",
    "INFINIDYSK_LOG_DIR",
    "INFINIDYSK_METRICS_PATH",
    "INFINIDYSK_TRACE_MINUTES",
    "INFINIDYSK_FFPROBE",
    "PUID",
    "PGID",
    "TZ",
    "RUST_LOG",
    "GLIBC_TUNABLES",
    "MALLOC_ARENA_MAX",
    "MALLOC_MMAP_THRESHOLD_",
    "MALLOC_TRIM_THRESHOLD_",
    "TOKIO_WORKER_THREADS",
];

fn system(admin: &Admin) -> Value {
    let mut env = BTreeMap::new();
    let mut set = Vec::new();
    for (key, value) in std::env::vars_os() {
        let Some(key) = key.to_str() else { continue };
        if SHOWN_ENV.contains(&key) {
            env.insert(key.to_owned(), value.to_string_lossy().into_owned());
        } else if key.starts_with("INFINIDYSK") {
            set.push(key.to_owned());
        }
    }
    set.sort_unstable();
    let database = admin.database.backend();
    let mount = admin.mount.borrow().clone();
    let kernel = mount.as_ref().ok().map(|k| {
        json!({
            "read_ahead_kb": k.read_ahead_kb,
            "max_background": k.max_background,
            "congestion_threshold": k.congestion_threshold,
            "waiting": k.waiting(),
        })
    });
    json!({
        "version": VERSION,
        "commit": COMMIT,
        "build": BUILD,
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "cpus": std::thread::available_parallelism().map_or(0, std::num::NonZero::get),
        "container": admin.updater.install.container,
        "database": database,
        "mount": {
            "dir": admin.live.mount_dir(),
            "enabled": admin.live.fuse_enabled(),
            "mounted": mount.is_ok(),
            "reason": mount.err(),
            "kernel": kernel,
        },
        "env": env,
        "env_set": set,
    })
}

fn write(
    pack: Pack,
    mut redactor: Redactor,
    include_traces: bool,
    stamp: Stamp,
) -> zip::result::ZipResult<Vec<u8>> {
    let options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated)
        .last_modified_time(stamp.zip_time());
    let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
    let mut names = Vec::with_capacity(pack.entries.len());
    for (name, body) in pack.entries {
        let json = std::path::Path::new(&name)
            .extension()
            .is_some_and(|e| ["json", "jsonl", "ndjson"].iter().any(|j| e == *j));
        let body = if json {
            redactor.redact_json(&body, name == "settings.json")
        } else {
            redactor.redact(&body)
        };
        zip.start_file(name.as_str(), options)?;
        zip.write_all(body.as_bytes())?;
        names.push(name);
    }
    let manifest = json!({
        "pack_version": PACK_VERSION,
        "generated_at": stamp.rfc3339(),
        "generated_unix_ms": stamp.unix_ms,
        "version": VERSION,
        "commit": COMMIT,
        "build": BUILD,
        "include_traces": include_traces,
        "entries": names,
        "failed": pack.failed,
        "redacted": {
            "secrets": redactor.secrets_found,
            "credentials": redactor.credentials_found,
            "ip_addresses": redactor.ips.len(),
        },
    });
    zip.start_file("manifest.json", options)?;
    zip.write_all(format!("{manifest:#}").as_bytes())?;
    Ok(zip.finish()?.into_inner())
}

/// API key header values.
///
/// An `X-Api-Key` value is opaque, so it is redacted to its closing quote when quoted
/// (as in a logged header map) and to the end of the line otherwise, never to the first
/// comma or semicolon. These patterns run before configured secrets and [`CREDENTIALS`],
/// so neither a secret ending in `\` nor a query string inside a quoted value can strip
/// the escape from an embedded quote and leave the tail of the value behind.
static API_KEY_HEADERS: LazyLock<[(Regex, &str); 2]> = LazyLock::new(|| {
    let re = |p| Regex::new(p).expect("the pattern is a valid literal");
    [
        (
            re(r#"(?i)\b(x-api-key"?\s*[:=]\s*")(?:[^"\\]|\\.)+"#),
            "${1}[REDACTED]",
        ),
        (
            re(r#"(?i)\b(x-api-key"?\s*[:=][ \t]*)[^"\s][^\r\n]*"#),
            "${1}[REDACTED]",
        ),
    ]
});

/// An `X-Api-Key` property and its string value in an encoded JSON body. The key must be
/// a whole JSON string followed by `:`, so a logged message that ends in `X-Api-Key: `
/// cannot take its own closing quote as the start of a value and eat the next delimiter.
static JSON_API_KEY: LazyLock<[(Regex, &str); 1]> = LazyLock::new(|| {
    [(
        Regex::new(r#"(?i)("x-api-key"\s*:\s*")(?:[^"\\]|\\.)+"#)
            .expect("the pattern is a valid literal"),
        "${1}[REDACTED]",
    )]
});

/// A JSON string literal. Outside its string literals, JSON holds only numbers, `true`,
/// `false`, `null` and punctuation, so nothing there needs redacting.
static JSON_STRING: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#""(?:[^"\\]|\\.)*""#).expect("the pattern is a valid literal"));

/// URL query values, URL logins and `Authorization` values; group 2 is the part to mask.
///
/// Query names match with or without `-` or `_` between their words (`apikey`, `api_key`,
/// `api-key`), since indexers and proxies spell them every way.
static CREDENTIALS: LazyLock<[Regex; 3]> = LazyLock::new(|| {
    let re = |p| Regex::new(p).expect("the pattern is a valid literal");
    [
        re(
            r#"(?i)([?&](?:api[-_]?key|access[-_]?token|refresh[-_]?token|client[-_]?secret|secret|token|pass|password|passwd|auth|download[-_]?key|key|sig|signature)=)([^&\s"'#\[]+)"#,
        ),
        re(r#"(?i)\b([a-z][a-z0-9+.-]*://)([^/\s"'@\[]+)@"#),
        re(r"(?i)\b(basic|bearer)\s+([A-Za-z0-9._~+/=-]{8,})"),
    ]
});

/// A dotted quad, with the `Product/` before it when it is a user-agent version.
static IPV4: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"([A-Za-z]+/)?\b(\d{1,3}(?:\.\d{1,3}){3})\b")
        .expect("the pattern is a valid literal")
});

/// A whole token with a colon in it; only tokens that parse as an address are replaced, so
/// `crate::module` paths and times stay.
static IPV6: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[\w.:]*:[\w.:]*").expect("the pattern is a valid literal"));

/// Removes secrets from text; public IP addresses get stable per-pack aliases.
struct Redactor {
    /// Longest first, so a secret containing another is replaced whole.
    secrets: Vec<String>,
    /// The proxy host name, replaced only where it stands alone as a name.
    host: Option<String>,
    ips: HashMap<IpAddr, usize>,
    secrets_found: usize,
    credentials_found: usize,
}

impl Redactor {
    fn new(settings: &Settings) -> Self {
        let mut secrets: Vec<String> = [
            &settings.sab.api_key,
            &settings.sab.unread_api_key,
            &settings.auth.api_key,
            &settings.auth.session_key,
            &settings.auth.oidc.client_secret,
            &settings.webdav.password,
            &settings.webdav.download_key,
            &settings.rclone_rc.password,
            &settings.network.provider_proxy.password,
            &settings.imports.strm_key,
        ]
        .into_iter()
        .chain(settings.providers.iter().map(|p| &p.password))
        .chain(settings.arr_instances.iter().map(|a| &a.api_key))
        .chain(settings.debrid.accounts.iter().map(|a| &a.token))
        .chain(settings.torrents.clients.iter().map(|c| &c.password))
        .map(|s| s.0.clone())
        // A sign-in is several secrets in one.
        .chain(
            settings
                .debrid
                .accounts
                .iter()
                .flat_map(|a| a.token.0.split(':').map(str::to_owned)),
        )
        .chain(
            settings
                .notification_destinations
                .iter()
                .flat_map(crate::config::NotificationDestination::secrets),
        )
        .chain(settings.providers.iter().map(|p| p.username.clone()))
        .chain([
            settings.rclone_rc.user.clone(),
            settings.network.provider_proxy.username.clone(),
        ])
        .chain(bucket_identifiers(&settings.par2_bucket))
        .filter(|s| s.chars().count() >= 4)
        .flat_map(|s| {
            // As it appears inside JSON strings too.
            let escaped = serde_json::to_string(&s).unwrap_or_default();
            let escaped = escaped
                .strip_prefix('"')
                .and_then(|e| e.strip_suffix('"'))
                .unwrap_or_default()
                .to_owned();
            [s, escaped]
        })
        .filter(|s| !s.is_empty())
        .collect();
        secrets.sort_unstable_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        secrets.dedup();
        // Logs name the proxy by host. An IP address gets the alias every public one does,
        // and a single-label name (`proxy`, `localhost`) is local and too common to replace.
        let host = Some(settings.network.provider_proxy.host.to_ascii_lowercase())
            .filter(|host| host.contains('.') && host.parse::<IpAddr>().is_err());
        Self {
            secrets,
            host,
            ips: HashMap::new(),
            secrets_found: 0,
            credentials_found: 0,
        }
    }

    fn redact(&mut self, text: &str) -> String {
        // API key headers first: neither a secret ending in `\` nor a query string inside a
        // quoted value may strip the escape from an embedded quote.
        let headed = self.credentials(&*API_KEY_HEADERS, text.to_owned());
        let text = headed.as_str();
        // Find every match in the same input so masking one cannot expose part of another.
        // On the same start a secret sorts first, so it is the one counted.
        let mut spans = Vec::new();
        if let Some(host) = &self.host {
            find_name(text, host, &mut spans);
        }
        for secret in &self.secrets {
            let mut offset = 0;
            while let Some(at) = text[offset..].find(secret) {
                let start = offset + at;
                spans.push((start, start + secret.len(), Found::Secret));
                // A later occurrence can overlap the one just found.
                offset = start + secret.chars().next().map_or(1, char::len_utf8);
            }
        }
        for re in CREDENTIALS.iter() {
            for c in re.captures_iter(text) {
                if let Some(value) = c.get(2) {
                    spans.push((value.start(), value.end(), Found::Credential));
                }
            }
        }
        spans.sort_unstable();
        let mut masked = String::with_capacity(text.len());
        let mut end = 0;
        for (start, stop, found) in spans {
            if start >= end {
                masked.push_str(&text[end..start]);
                masked.push_str(REDACTED);
                match found {
                    Found::Secret => self.secrets_found += 1,
                    Found::Credential => self.credentials_found += 1,
                }
            }
            end = end.max(stop);
        }
        masked.push_str(&text[end..]);
        let text = masked;
        let text = IPV4.replace_all(&text, |c: &Captures| match c[2].parse::<Ipv4Addr>() {
            Ok(ip) if c.get(1).is_none() && public_v4(ip) => self.alias(ip.into()),
            _ => c[0].to_owned(),
        });
        IPV6.replace_all(&text, |c: &Captures| match c[0].parse::<Ipv6Addr>() {
            Ok(ip) if public_v6(ip) => self.alias(ip.into()),
            _ => c[0].to_owned(),
        })
        .into_owned()
    }

    /// Redacts a JSON or JSON Lines body one decoded string at a time. The patterns then
    /// see a logged message as it was logged, not with its quotes escaped, and a redaction
    /// to the end of a line stops at the end of the string, so the JSON stays valid. A
    /// quoted `X-Api-Key` key and value in the JSON itself are two strings, so they are
    /// matched in the encoded body first.
    fn redact_json(&mut self, body: &str, settings: bool) -> String {
        let body = self.credentials(&*JSON_API_KEY, body.to_owned());
        let mut out = String::with_capacity(body.len());
        let mut last = 0;
        for literal in JSON_STRING.find_iter(&body) {
            out.push_str(&body[last..literal.start()]);
            last = literal.end();
            let Ok(text) = serde_json::from_str::<String>(literal.as_str()) else {
                // Not from serde_json; redact it as plain text.
                out.push_str(&self.redact(literal.as_str()));
                continue;
            };
            let is_key = body[last..].trim_start().starts_with(':');
            // Only settings.json has entirely schema-defined keys (including
            // the outer settings and locked fields). Other files may use user data.
            if settings && is_key {
                out.push_str(literal.as_str());
                continue;
            }
            let redacted = self.redact(&text);
            if redacted == text {
                out.push_str(literal.as_str());
            } else {
                out.push_str(
                    &serde_json::to_string(&redacted).expect("a string always serializes to JSON"),
                );
            }
        }
        out.push_str(&body[last..]);
        out
    }

    fn credentials(&mut self, patterns: &[(Regex, &str)], mut text: String) -> String {
        for (re, with) in patterns {
            let n = re.find_iter(&text).count();
            if n > 0 {
                self.credentials_found += n;
                text = re.replace_all(&text, *with).into_owned();
            }
        }
        text
    }

    fn alias(&mut self, ip: IpAddr) -> String {
        let next = self.ips.len() + 1;
        format!("[IP-{}]", self.ips.entry(ip).or_insert(next))
    }
}

/// What a masked span was, for the pack's counts.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Found {
    Secret,
    Credential,
}

/// Collects whole hostname matches, preserving the original byte offsets.
fn find_name(text: &str, name: &str, spans: &mut Vec<(usize, usize, Found)>) {
    let joined = |c: char| c.is_ascii_alphanumeric() || c == '-';
    for (at, _) in text.to_ascii_lowercase().match_indices(name) {
        let end = at + name.len();
        let before = text[..at].chars().next_back();
        let mut after = text[end..].chars();
        let next = after.next();
        // A dot only continues the name when another label follows it.
        let continues = next.is_some_and(joined)
            || (next == Some('.') && after.next().is_some_and(|c| c.is_ascii_alphanumeric()));
        if before.is_some_and(|c| joined(c) || c == '.') || continues {
            continue;
        }
        spans.push((at, end, Found::Secret));
    }
}

const fn public_v4(ip: Ipv4Addr) -> bool {
    !(ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_broadcast()
        || ip.is_documentation())
}

const fn public_v6(ip: Ipv6Addr) -> bool {
    let first = ip.segments()[0];
    !(ip.is_loopback()
        || ip.is_unspecified()
        || first & 0xfe00 == 0xfc00
        || first & 0xffc0 == 0xfe80)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{MASK, Provider, RcloneRc, Secret};

    #[test]
    fn notification_urls_and_tokens_are_removed_from_support_packs() {
        let mut settings = Settings::default();
        settings
            .notification_destinations
            .push(crate::config::NotificationDestination {
                id: uuid::Uuid::new_v4(),
                name: "phone".into(),
                enabled: true,
                allow_private: false,
                events: Vec::new(),
                service: crate::notifications::adapters::Destination::Webhook {
                    url: "https://example.org/private-hook/signing-secret".into(),
                    secret: "signing-secret".into(),
                },
            });
        let safe = serde_json::to_string(&masked_copy(&settings)).unwrap();
        assert!(!safe.contains("private-hook"));
        assert!(!safe.contains("signing-secret"));
        let mut redactor = Redactor::new(&settings);
        assert_eq!(
            redactor.redact("https://example.org/private-hook/signing-secret signing-secret"),
            "[REDACTED] [REDACTED]"
        );
    }

    #[test]
    fn a_secret_equal_to_a_settings_field_name_keeps_the_key() {
        let mut settings = Settings::default();
        settings
            .notification_destinations
            .push(crate::config::NotificationDestination {
                id: uuid::Uuid::new_v4(),
                name: "phone".into(),
                enabled: true,
                allow_private: false,
                events: Vec::new(),
                service: crate::notifications::adapters::Destination::Ntfy {
                    url: "https://ntfy.example.invalid".into(),
                    topic: "locked".into(),
                    token: "network".into(),
                },
            });
        let body = serde_json::to_string_pretty(
            &json!({ "settings": masked_copy(&settings), "locked": [] }),
        )
        .unwrap();
        let mut r = Redactor::new(&settings);
        let out = r.redact_json(&body, true);
        assert!(out.contains("\"locked\": []"));
        assert!(out.contains("\"network\": {"), "{out}");
        assert_eq!(r.secrets_found, 0);
        // Values and keys in other files are still masked.
        assert_eq!(
            r.redact_json(
                r#"{"message":"topic network","network-x":1,"x":{"network":2}}"#,
                false
            ),
            r#"{"message":"topic [REDACTED]","[REDACTED]-x":1,"x":{"[REDACTED]":2}}"#
        );
    }

    #[test]
    fn redacts_secrets_credentials_and_public_addresses() {
        let mut settings = Settings::default();
        settings.providers.push(Provider {
            username: "provider-login".to_owned(),
            password: Secret("pa\"ss-word".to_owned()),
            ..Provider::default()
        });
        settings.rclone_rc = RcloneRc {
            enabled: true,
            url: "https://rc.example.invalid/rc".to_owned(),
            fs: "library:".to_owned(),
            user: "rc-login".to_owned(),
            password: Secret("rc-secret".to_owned()),
        };
        let copy = masked_copy(&settings);
        assert_eq!(
            copy.rclone_rc,
            RcloneRc {
                enabled: true,
                url: MASK.to_owned(),
                fs: MASK.to_owned(),
                user: MASK.to_owned(),
                password: Secret(MASK.to_owned()),
            }
        );
        let mut r = Redactor::new(&settings);
        let out = r.redact(
            r#"login provider-login pw {"p":"pa\"ss-word"} rc rc-login rc-secret url http://u:p@h/x?apikey=abc123&a=1 https://h/api?t=search&api-key=abc123&Client_Secret=xyz&sig=s1 Bearer abcdefghijkl from 8.8.8.8 and 8.8.8.8, 192.168.1.2, 2001:4860::8888, ::1 ua Chrome/120.0.0.0 at infinidysk::admin 12:03:04"#,
        );
        assert_eq!(
            out,
            r#"login [REDACTED] pw {"p":"[REDACTED]"} rc [REDACTED] [REDACTED] url http://[REDACTED]@h/x?apikey=[REDACTED]&a=1 https://h/api?t=search&api-key=[REDACTED]&Client_Secret=[REDACTED]&sig=[REDACTED] Bearer [REDACTED] from [IP-1] and [IP-1], 192.168.1.2, [IP-2], ::1 ua Chrome/120.0.0.0 at infinidysk::admin 12:03:04"#
        );
        assert_eq!((r.secrets_found, r.credentials_found), (4, 6));
    }

    #[test]
    fn debrid_tokens_and_torrent_client_logins_stay_out_of_support_packs() {
        let mut settings = Settings::default();
        settings.debrid.accounts = serde_json::from_value(json!([
            { "name": "main", "service": "torbox", "token": "placeholder-token" },
            {
                "name": "signed in", "service": "real_debrid",
                "token": "placeholder-app:placeholder-secret:placeholder-refresh",
            },
        ]))
        .unwrap();
        settings.torrents.clients = serde_json::from_value(json!([{
            "name": "tv", "username": "placeholder-user", "password": "placeholder-password",
        }]))
        .unwrap();
        let safe = serde_json::to_string(&masked_copy(&settings)).unwrap();
        assert!(safe.contains("main") && safe.contains("tv"), "{safe}");
        assert!(!safe.contains("placeholder"), "{safe}");
        let mut r = Redactor::new(&settings);
        assert_eq!(
            r.redact("sent placeholder-token and placeholder-password"),
            "sent [REDACTED] and [REDACTED]"
        );
        // A part of a sign-in is a secret too.
        assert_eq!(
            r.redact("code=placeholder-refresh of placeholder-app"),
            "code=[REDACTED] of [REDACTED]"
        );
    }

    #[test]
    fn bucket_keys_endpoint_and_name_stay_out_of_support_packs() {
        let settings = Settings {
            par2_bucket: crate::config::Par2Bucket {
                endpoint: "https://s3.storage.example.invalid".into(),
                bucket: "private-repairs".into(),
                prefix: "host-7/".into(),
                access_key_id: Secret("AKIAEXAMPLEKEYID".into()),
                secret_access_key: Secret("bucket/secret+key".into()),
                ..crate::config::Par2Bucket::default()
            },
            ..Settings::default()
        };
        let safe = serde_json::to_string(&masked_copy(&settings)).unwrap();
        for leak in [
            "storage.example",
            "private-repairs",
            "host-7",
            "AKIAEXAMPLE",
            "secret+key",
        ] {
            assert!(!safe.contains(leak), "{leak} in {safe}");
        }
        let mut r = Redactor::new(&settings);
        assert_eq!(
            r.redact(
                "PUT https://private-repairs.s3.storage.example.invalid/x Credential=AKIAEXAMPLEKEYID/ k=bucket/secret+key"
            ),
            "PUT https://[REDACTED].[REDACTED]/x Credential=[REDACTED]/ k=[REDACTED]"
        );
    }

    /// An API key header value the config does not know is redacted whole, even when it
    /// contains a comma or a semicolon.
    #[test]
    fn redacts_whole_api_key_header_values() {
        let mut r = Redactor::new(&Settings::default());
        let out = r.redact(
            "X-Api-Key: part1,part2;part3\n\
             headers {\"x-api-key\": \"a,b;c\\\"d\", \"accept\": \"*/*\"}\n\
             x-api-key=e,f g",
        );
        assert_eq!(
            out,
            "X-Api-Key: [REDACTED]\n\
             headers {\"x-api-key\": \"[REDACTED]\", \"accept\": \"*/*\"}\n\
             x-api-key=[REDACTED]"
        );
        for leaked in ["part2", "part3", "b;c", "d\\\"", ",f"] {
            assert!(!out.contains(leaked), "{leaked} leaked");
        }
        assert_eq!(r.credentials_found, 3);
    }

    /// A query string inside a quoted API key header value does not cut the value short at
    /// an escaped quote.
    #[test]
    fn redacts_quoted_api_key_header_holding_a_query_and_escaped_quote() {
        let mut r = Redactor::new(&Settings::default());
        let out = r.redact("{\"X-Api-Key\": \"x?key=value\\\"TAILSECRET\"}");
        assert_eq!(out, "{\"X-Api-Key\": \"[REDACTED]\"}");
        assert!(!out.contains("TAILSECRET"), "the value tail leaked");
    }

    /// A configured secret ending in `\` does not strip the escape from a quote inside a
    /// quoted API key header value.
    #[test]
    fn redacts_quoted_api_key_header_after_a_secret_ending_in_a_backslash() {
        let mut settings = Settings::default();
        settings.webdav.password = Secret("prefix\\".to_owned());
        let mut r = Redactor::new(&settings);
        let out = r.redact("X-Api-Key: \"prefix\\\"TAILSECRET\"");
        assert_eq!(out, "X-Api-Key: \"[REDACTED]\"");
        assert!(!out.contains("TAILSECRET"), "the value tail leaked");
    }

    /// API key headers inside logged messages are redacted in the bundled JSONL, and each
    /// line stays a JSON object with its other fields.
    #[test]
    fn redacts_api_key_headers_inside_bundled_log_lines() {
        let entry = |message: &str| logs::Entry {
            time: 1,
            level: Level::Warn,
            target: "infinidysk::admin".to_owned(),
            message: message.to_owned(),
            fields: "status=401".to_owned(),
            task: None,
            run: None,
        };
        let mut pack = Pack::default();
        pack.add(
            "logs/recent.jsonl",
            lines(&[
                entry(r#"headers {"x-api-key": "MAPSECRET,tail", "accept": "*/*"}"#),
                entry("GET /api X-Api-Key: PLAINSECRET;tail"),
                entry("GET /api X-Api-Key: "),
            ]),
        );
        pack.json(
            "status/request.json",
            Ok(json!({ "headers": { "X-Api-Key": "PAIRSECRET" } })),
        );
        let zip = write(
            pack,
            Redactor::new(&Settings::default()),
            false,
            Stamp::of(0, 0),
        )
        .expect("an in-memory ZIP cannot fail to write");
        let mut zip = zip::ZipArchive::new(Cursor::new(zip)).expect("the ZIP was just written");
        let mut read = |name| {
            let mut body = String::new();
            std::io::Read::read_to_string(
                &mut zip.by_name(name).expect("the entry was added"),
                &mut body,
            )
            .expect("the entry is UTF-8");
            body
        };
        let pair: Value =
            serde_json::from_str(&read("status/request.json")).expect("the entry stays JSON");
        assert_eq!(pair["headers"]["X-Api-Key"], REDACTED);
        let body = read("logs/recent.jsonl");
        for leaked in ["MAPSECRET", "PLAINSECRET", "tail"] {
            assert!(!body.contains(leaked), "{leaked} leaked: {body}");
        }
        let messages: Vec<String> = body
            .lines()
            .map(|l| {
                let v: Value = serde_json::from_str(l).expect("each line stays JSON");
                assert_eq!(v["fields"], "status=401");
                v["message"]
                    .as_str()
                    .expect("message is a string")
                    .to_owned()
            })
            .collect();
        assert_eq!(
            messages,
            [
                r#"headers {"x-api-key": "[REDACTED]", "accept": "*/*"}"#,
                "GET /api X-Api-Key: [REDACTED]",
                "GET /api X-Api-Key: ",
            ]
        );
    }

    #[test]
    fn redacts_the_provider_proxy_address_and_login() {
        let mut settings = Settings::default();
        settings.network.provider_proxy = crate::config::ProviderProxy {
            enabled: true,
            host: "socks.example.invalid".to_owned(),
            port: 1080,
            username: "proxy-login".to_owned(),
            password: Secret("proxy-secret".to_owned()),
        };
        let copy = masked_copy(&settings).network.provider_proxy;
        assert_eq!(
            (
                copy.host.as_str(),
                copy.username.as_str(),
                copy.password.0.as_str()
            ),
            (MASK, MASK, MASK)
        );
        let mut r = Redactor::new(&settings);
        assert_eq!(
            r.redact("WARN cannot use the SOCKS5 proxy proxy=socks.example.invalid proxy-login proxy-secret"),
            "WARN cannot use the SOCKS5 proxy proxy=[REDACTED] [REDACTED] [REDACTED]"
        );
        assert_eq!(
            r.redact(
                "at SoCkS.Example.invalid. not mysocks.example.invalid or socks.example.invalid.net"
            ),
            "at [REDACTED]. not mysocks.example.invalid or socks.example.invalid.net"
        );

        // A query value that starts with the host or holds a secret is masked whole.
        assert_eq!(
            r.redact("url /x?token=socks.example.invalid_rest&apikey=abc-proxy-secret-def&a=1"),
            "url /x?token=[REDACTED]&apikey=[REDACTED]&a=1"
        );

        // A login that is part of the host does not keep the rest of the host visible.
        settings.network.provider_proxy.username = "socks".to_owned();
        let mut r = Redactor::new(&settings);
        assert_eq!(
            r.redact("proxy=socks.example.invalid user=socks"),
            "proxy=[REDACTED] user=[REDACTED]"
        );

        settings.network.provider_proxy.password = Secret("socks.example.invalid/private".into());
        let mut r = Redactor::new(&settings);
        assert_eq!(
            r.redact("credential=socks.example.invalid/private"),
            "credential=[REDACTED]"
        );

        // A one-word host is too common to replace.
        settings.network.provider_proxy.host = "proxy".to_owned();
        let mut r = Redactor::new(&settings);
        assert_eq!(
            r.redact("the SOCKS5 proxy works again proxy=proxy"),
            "the SOCKS5 proxy works again proxy=proxy"
        );
    }
}
