//! Process wiring: the SAB API and `WebDAV` on one port, the queue worker and the FUSE mount.

use std::collections::HashMap;
use std::future::{Future, IntoFuture as _};
use std::net::SocketAddr;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use anyhow::Context as _;
use axum::extract::Request;
use infinidysk_core::ItemId;
use infinidysk_db::Db;
use infinidysk_debrid::Accounts;
use infinidysk_health::{
    Arr, Health, Profile, Settings as HealthSettings, UnownedAction, Unverified,
};
use infinidysk_nntp::{
    Articles, Bandwidth, Client, Credentials, Endpoint, IoRuntime, IoRuntimeConfig, Pool,
    PoolConfig, PrimaryHooks, Provider, ProviderRoute, Proxy, TlsMode, Workload, spawn_named,
};
use infinidysk_queue::Queue;
use infinidysk_queue::import::{self, Output, Verifier};
use infinidysk_queue::torrents::Torrents;
use infinidysk_stream::{Budget, Cache, CacheConfig, DiskConfig, Fault};
use infinidysk_vfs::{ReadAhead, ReadVersion, Tracing, Vfs};
use infinidysk_webdav::{Access, Auth as DavAuth, WebDav};
use tokio::net::TcpListener;
use tokio::sync::{RwLock, mpsc, watch};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tower::Layer as _;
use tracing::{info, warn};

use crate::admin::{self, Admin};
use crate::arr::{Discovery, Probe};
use crate::auth::{self, Auth};
use crate::config::{self, ConfigStore, Settings, Tuning};
use crate::debrid::{self, Debrid};
use crate::metrics::{Metrics, Sources};
use crate::notifications::Notifications;
use crate::quota::Quotas;
use crate::sab::{self, Sab};
use crate::ui;

const MB: u64 = 1_000_000;
const PROVIDER_TIMEOUT: Duration = Duration::from_secs(30);
const IDLE_TIMEOUT: Duration = Duration::from_secs(60);
/// Idle connections kept open to each primary-level provider, so a play after a
/// pause skips the handshake.
const WARM_FLOOR: usize = 2;
/// How long open responses (streams) get to finish once shutdown starts.
const DRAIN: Duration = Duration::from_secs(5);
/// Grace period after shutdown starts before stalled or trickling playback HTTP writes are
/// cut, leaving room inside [`DRAIN`] for terminated playback connections to drop their
/// readers while unrelated HTTP responses keep their full drain budget.
const SHUTDOWN_WRITE_GRACE: Duration = Duration::from_secs(2);
/// How often stale query planner statistics are refreshed after the refresh at startup.
const OPTIMIZE_EVERY: Duration = Duration::from_hours(6);
/// Where infinidysk keeps its files when `INFINIDYSK_CONFIG_DIR` is unset: the image's volume.
const DEFAULT_HOME: &str = "/config";

/// Process settings needed before the database is open.
pub struct Boot {
    pub listen: SocketAddr,
    pub database_url: String,
    /// Where `database_url` came from.
    pub database_source: crate::database::Source,
    /// Owner of every mounted file.
    pub uid: u32,
    pub gid: u32,
    /// Trace reads opened in the first this many minutes; 0 for none.
    pub trace_minutes: u32,
    /// The metrics store, always its own SQLite file.
    pub metrics_path: std::path::PathBuf,
    /// Where log files are kept across restarts.
    pub log_dir: std::path::PathBuf,
    /// Where infinidysk keeps its own files: the boot file, the default SQLite file and the
    /// default disk cache folder. `INFINIDYSK_CONFIG_DIR`, else `/config`.
    pub home: std::path::PathBuf,
    /// `INFINIDYSK_CONFIG_DIR`, else beside a SQLite database, else `/config`. Metrics and
    /// logs default to it; a 1.x install found here is imported on first boot.
    pub config_dir: std::path::PathBuf,
    /// The ffprobe binary for media analysis.
    pub ffprobe: String,
    /// Serve the API browser at `/api/v1/docs`.
    pub api_docs: bool,
}

impl Boot {
    /// `setting` is `INFINIDYSK_CONFIG_DIR` as [`config_dir_from_env`] checked it; it sets
    /// [`Self::home`] and [`Self::config_dir`]. Also reads `INFINIDYSK_LISTEN`,
    /// `INFINIDYSK_DATABASE_URL` or `INFINIDYSK_DATABASE_URL_FILE` (default: the URL in `<home>/database.toml`, else
    /// `<home>/infinidysk.sqlite`), `PUID`, `PGID`, `INFINIDYSK_TRACE_MINUTES`,
    /// `INFINIDYSK_METRICS_PATH` (default: `metrics.sqlite` in `config_dir`),
    /// `INFINIDYSK_LOG_DIR` (default: `logs` in `config_dir`), `INFINIDYSK_FFPROBE`
    /// (default: `ffprobe` on `PATH`) and `INFINIDYSK_API_DOCS` (default: `false`).
    pub fn from_env(setting: Option<&Path>) -> anyhow::Result<Self> {
        check_env_is_text()?;
        let home = home(setting);
        let url = config::supplied_text(
            "INFINIDYSK_DATABASE_URL",
            std::env::var("INFINIDYSK_DATABASE_URL").ok(),
            std::env::var("INFINIDYSK_DATABASE_URL_FILE").ok(),
        )?;
        let (_, database_url, database_source) = crate::database::select(url, &home)?;
        check_url_parameters(&database_url, database_source)?;
        let beside = base_dir(setting, &database_url);
        Ok(Self {
            listen: listen_from_env()?,
            metrics_path: var("INFINIDYSK_METRICS_PATH", beside.join("metrics.sqlite"))?,
            log_dir: var("INFINIDYSK_LOG_DIR", beside.join("logs"))?,
            home,
            config_dir: beside,
            database_url,
            database_source,
            uid: var("PUID", 1000)?,
            gid: var("PGID", 1000)?,
            trace_minutes: var("INFINIDYSK_TRACE_MINUTES", 0)?,
            ffprobe: var("INFINIDYSK_FFPROBE", "ffprobe".to_owned())?,
            api_docs: var("INFINIDYSK_API_DOCS", false)?,
        })
    }
}

/// Replaces the local admin's password from a terminal while the server is stopped.
/// The returned reason is safe to display even if a setting or driver error holds a secret.
pub async fn reset_password() -> Result<(), String> {
    use std::io::IsTerminal as _;

    use infinidysk_db::Error as DbError;

    use crate::instance::{Attempt, Error as LockError, InstanceLock};

    // Resolve the same home as startup, without creating an empty config folder.
    let setting = config_dir_var()
        .and_then(|value| config_dir_setting(value.as_deref()))
        .map_err(|_| "check INFINIDYSK_CONFIG_DIR")?;
    let _instance = match InstanceLock::try_acquire(&home(setting.as_deref())) {
        Ok(Attempt::Acquired(lock)) => lock,
        Ok(Attempt::Busy(_)) => {
            return Err("stop infinidysk before resetting the password".into());
        }
        Err(LockError::Open { .. }) => {
            return Err("cannot open the config lock, check the folder and permissions".into());
        }
        Err(LockError::Lock { .. }) => {
            return Err("password recovery requires file locking on the config folder".into());
        }
    };
    let boot = Boot::from_env(setting.as_deref())
        .map_err(|_| "check the service environment and database.toml")?;
    // Startup could replace the database we are about to edit, or refuse to open it.
    let (paths, _) = crate::backup::boot::Paths::of(&boot);
    if paths
        .intent()
        .try_exists()
        .map_err(|_| "cannot check for a pending restore")?
    {
        return Err("finish the pending restore or undo before resetting the password".into());
    }
    if !std::io::stdin().is_terminal() {
        return Err("run reset-password in an interactive terminal".into());
    }

    let hash = auth::prompt_password_hash().await?;
    let update = infinidysk_db::reset_admin_password(&boot.database_url, &hash);
    let result = if boot.database_url.starts_with("sqlite:") {
        // The SQLite worker must finish and close before we release the lock.
        update.await
    } else {
        tokio::time::timeout(Duration::from_secs(30), update)
            .await
            .map_err(|_| "PostgreSQL timed out, the password update is unconfirmed")?
    };
    let changed = result.map_err(|error| match error {
        DbError::PostgresConnect(_)
        | DbError::UnsupportedUrl
        | DbError::UnsupportedUrlParameter => error.to_string(),
        _ => "could not confirm the update, check the selected database and permissions".to_owned(),
    })?;
    if !changed {
        return Err("no local admin account exists in this database".into());
    }
    Ok(())
}

/// Checks what this environment means for a fresh installation, as `infinidysk config
/// validate`: the variables startup reads, the settings they give and each enabled
/// provider's endpoint. Creates no folder, database, log or socket and connects nowhere;
/// it does not see saved settings or check the database URL past its scheme and the
/// names of its query parameters.
pub fn validate_deployment() -> anyhow::Result<()> {
    check_env_is_text()?;
    let home = home_from_env()?;
    let vars: Vec<(String, String)> = std::env::vars().collect();
    let overrides = config::parse_overrides(vars.iter().cloned())?;
    crate::auth::InitialAdmin::from_vars(&vars)?;
    debrid::endpoints(&vars)?;
    let url = config::supplied_text(
        "INFINIDYSK_DATABASE_URL",
        std::env::var("INFINIDYSK_DATABASE_URL").ok(),
        std::env::var("INFINIDYSK_DATABASE_URL_FILE").ok(),
    )?;
    let known = |url: &str| {
        ["sqlite:", "postgres:", "postgresql:"]
            .iter()
            .any(|scheme| url.starts_with(scheme))
    };
    if let Some(url) = &url {
        if !known(url) {
            return Err(config::Error::Input {
                path: "INFINIDYSK_DATABASE_URL".to_owned(),
                reason: "expected a sqlite: or postgres: URL",
            }
            .into());
        }
        check_url_parameters(url, crate::database::Source::Env)?;
    }
    listen_from_env()?;
    var("PUID", 1000_u32)?;
    var("PGID", 1000_u32)?;
    var("INFINIDYSK_TRACE_MINUTES", 0_u32)?;
    var("INFINIDYSK_API_DOCS", false)?;
    let settings = config::fresh(&overrides, &home.join("cache").display().to_string())?;
    check_endpoints(&settings.providers).map_err(anyhow::Error::from)
}

/// Refuses a PostgreSQL URL with a query parameter the driver would log, value and all,
/// as a bad input: one line naming where the URL came from, never the URL.
fn check_url_parameters(url: &str, source: crate::database::Source) -> Result<(), config::Error> {
    if infinidysk_db::check_postgres_url(url).is_err() {
        return Err(config::Error::Input {
            path: match source {
                crate::database::Source::Env => "INFINIDYSK_DATABASE_URL",
                crate::database::Source::BootFile | crate::database::Source::Default => {
                    "the URL in database.toml"
                }
            }
            .to_owned(),
            reason: "has a query parameter infinidysk does not support",
        });
    }
    Ok(())
}

impl From<EndpointCheck> for anyhow::Error {
    fn from(check: EndpointCheck) -> Self {
        match check {
            EndpointCheck::Host(error) => error.into(),
            EndpointCheck::Other(error) => {
                Self::from(error).context("configuring Usenet providers")
            }
        }
    }
}

/// Why [`check_endpoints`] failed.
pub(crate) enum EndpointCheck {
    /// A provider's hostname is not a server name; the error names its setting.
    Host(config::Error),
    /// Building the endpoint failed for a reason that is not the settings.
    Other(infinidysk_nntp::Error),
}

/// Builds each enabled provider's endpoint, as startup does, without connecting.
/// `providers` must be resolved (see [`config::Provider::resolve`]).
pub(crate) fn check_endpoints(providers: &[config::Provider]) -> Result<(), EndpointCheck> {
    for (index, provider) in providers.iter().enumerate().filter(|(_, p)| p.enabled) {
        match endpoint(provider, &ProviderRoute::default()) {
            Ok(_) => {}
            Err(infinidysk_nntp::Error::InvalidArgument(_)) => {
                return Err(EndpointCheck::Host(config::Error::Input {
                    path: format!("providers[{index}].hostname"),
                    reason: "not a valid server name",
                }));
            }
            Err(error) => return Err(EndpointCheck::Other(error)),
        }
    }
    Ok(())
}

/// `std::env::vars` panics on a variable that is not UTF-8 and prints its value.
fn check_env_is_text() -> Result<(), config::Error> {
    for (name, value) in std::env::vars_os() {
        if name.to_str().is_none() || value.to_str().is_none() {
            return Err(config::Error::Input {
                path: name.to_string_lossy().into_owned(),
                reason: "must be valid UTF-8",
            });
        }
    }
    Ok(())
}

/// The base folder: `INFINIDYSK_CONFIG_DIR` (`setting`), else the folder of a `sqlite:`
/// `database_url`, else `/config`.
fn base_dir(setting: Option<&Path>, database_url: &str) -> PathBuf {
    setting.map_or_else(
        || {
            sqlite_path(database_url)
                .as_deref()
                .and_then(Path::parent)
                .filter(|dir| !dir.as_os_str().is_empty())
                .map_or_else(|| DEFAULT_HOME.into(), Path::to_path_buf)
        },
        Path::to_path_buf,
    )
}

/// `INFINIDYSK_CONFIG_DIR`, checked: an absolute folder infinidysk can write in, created
/// when missing. `None` when unset; `/config` is then used as is, as before.
pub fn config_dir_from_env() -> anyhow::Result<Option<PathBuf>> {
    let setting = config_dir_setting(config_dir_var()?.as_deref())?;
    if let Some(dir) = &setting {
        prepare(dir)?;
    }
    Ok(setting)
}

/// Creates `dir` when missing and checks that files can be written there.
fn prepare(dir: &Path) -> anyhow::Result<()> {
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let probe = dir.join(format!(".infinidysk-probe-{}", ItemId::new()));
    std::fs::write(&probe, b"")
        .and_then(|()| std::fs::remove_file(&probe))
        .with_context(|| format!("writing in {}", dir.display()))
}

/// [`Boot::home`] without creating or checking it, for `import-report`.
pub fn home_from_env() -> anyhow::Result<PathBuf> {
    Ok(home(
        config_dir_setting(config_dir_var()?.as_deref())?.as_deref(),
    ))
}

/// [`Boot::home`] for `INFINIDYSK_CONFIG_DIR` as [`config_dir_from_env`] checked it.
#[must_use]
pub fn home(setting: Option<&Path>) -> PathBuf {
    setting.map_or_else(|| DEFAULT_HOME.into(), Path::to_path_buf)
}

/// The raw `INFINIDYSK_CONFIG_DIR`; a value that is not UTF-8 is an error, not unset.
fn config_dir_var() -> anyhow::Result<Option<String>> {
    match std::env::var("INFINIDYSK_CONFIG_DIR") {
        Ok(value) => Ok(Some(value)),
        Err(std::env::VarError::NotPresent) => Ok(None),
        // The value is left out: it may hold a secret.
        Err(std::env::VarError::NotUnicode(_)) => {
            anyhow::bail!("INFINIDYSK_CONFIG_DIR must be valid UTF-8")
        }
    }
}

/// `INFINIDYSK_CONFIG_DIR` (`value`): an absolute folder, or `None` when unset.
fn config_dir_setting(value: Option<&str>) -> anyhow::Result<Option<PathBuf>> {
    let Some(value) = value else {
        return Ok(None);
    };
    let dir = Path::new(value);
    // An empty value is not absolute either.
    if !dir.is_absolute() {
        anyhow::bail!("INFINIDYSK_CONFIG_DIR must be an absolute path");
    }
    Ok(Some(dir.to_path_buf()))
}

/// Bytes a path cannot carry raw in a `sqlite:` URL: sqlx percent-decodes the path and splits
/// parameters off at `?`.
const SQLITE_PATH: &percent_encoding::AsciiSet = &percent_encoding::CONTROLS.add(b'%').add(b'?');

/// The `sqlite:` URL that opens `path`; [`sqlite_path`] turns it back into `path`.
pub(crate) fn sqlite_url(path: &Path) -> String {
    let encoded =
        percent_encoding::percent_encode(path.as_os_str().as_encoded_bytes(), SQLITE_PATH)
            .to_string();
    // sqlx and `sqlite_path` drop a leading `//`, which would make `//dir` relative.
    match encoded.strip_prefix("//") {
        Some(rest) => format!("sqlite:%2F/{rest}"),
        None => format!("sqlite:{encoded}"),
    }
}

/// The file of a `sqlite:` URL, decoded the way sqlx opens it; `None` for any other database.
pub(crate) fn sqlite_path(url: &str) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStringExt as _;
    url.strip_prefix("sqlite:").map(|p| {
        let encoded = p
            .trim_start_matches("//")
            .split('?')
            .next()
            .unwrap_or_default();
        std::ffi::OsString::from_vec(percent_encoding::percent_decode_str(encoded).collect()).into()
    })
}

/// `INFINIDYSK_LISTEN`, default `0.0.0.0:3000`.
pub fn listen_from_env() -> anyhow::Result<SocketAddr> {
    var("INFINIDYSK_LISTEN", SocketAddr::from(([0, 0, 0, 0], 3000)))
}

fn var<T>(key: &str, default: T) -> anyhow::Result<T>
where
    T: FromStr,
    T::Err: std::error::Error + Send + Sync + 'static,
{
    std::env::var(key).map_or(Ok(default), |v| {
        v.parse().with_context(|| format!("{key} is invalid"))
    })
}

/// How [`serve`] ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Exit {
    Stopped,
    /// The admin API asked for a restart, to apply settings read only at startup or a
    /// restore, or a restored database did not open and boot rolls it back.
    Restart,
    /// The admin API asked to install a downloaded release. The plan is in the update
    /// marker; see [`crate::update::swap`].
    Update,
}

/// The PostgreSQL server could not be reached at startup, or would not take a connection
/// yet. Nothing about this binary caused that, so a new version that meets it is not put
/// back.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct DatabaseUnreachable(String);

/// Serves until `cancel` fires, then unmounts and closes the database.
///
/// The body is one list of steps. The order of its statements is the start order and
/// the stop order below. A startup step that fails returns its error at once and stops
/// nothing that already runs; the process then ends.
///
/// # Start order
///
/// 1. `open`: the database, with a pending restore, the switch to PostgreSQL and the
///    import of a C# install. It can end `serve` before anything else starts.
/// 2. `load_settings`, then the repair jobs a crash interrupted are settled, also when
///    repairs are off.
/// 3. The database statistics, before any task writes. When `cancel` fired by then,
///    `serve` ends here. Then `start_providers`: provider usage and its task, the NNTP
///    client, the saved repair articles, the task that keeps idle connections warm.
/// 4. The task that refreshes the database statistics later.
/// 5. The segment cache, then the debrid accounts and the task that looks after them. A
///    stored suspension holds from here on. No service is waited for.
/// 6. The queue, restored, with its rules and categories. It does not run yet.
/// 7. The virtual filesystem and the handoff writer.
/// 8. The queue worker, then the torrent worker. Without torrent jobs it sleeps.
/// 9. Health checks, those of hosted files, then the playback damage recorder.
/// 10. Read recording, then the FUSE mount (Linux, when it is on).
/// 11. The task that saves read times, then metrics.
/// 12. The counter of C# STRM key uses, `WebDAV`, the live settings, the admin account,
///     the SAB API, the Arr client.
/// 13. Cleanup, the library, repairs (when they are on), the repair bucket connection (an
///     experiment; it does not wait for the bucket), backups, maintenance, Arr discovery,
///     the update check, the PostgreSQL migration worker.
/// 14. The admin API and the routes, then the HTTP server.
///
/// # Stop order
///
/// `cancel` is the exit signal. When it fires, the HTTP server takes no new connection
/// and lets open responses finish, and every task that holds `cancel` starts to end by
/// itself: the mount task unmounts, and the usage, metrics, update, warm, statistics and
/// repair tasks leave their loops. So the unmount starts with `cancel`, not at step 8.
/// `serve` then does this, in this order:
///
/// 1. Wait for the HTTP server, at most `DRAIN` after `cancel`. As soon as `cancel` fires,
///    active `WebDAV` / `/view` playback streams are cancelled and late playback opens are
///    refused with 503; after `SHUTDOWN_WRITE_GRACE`, stalled or trickling socket writes
///    are cut so their response bodies drop inside `DRAIN`. An unrelated response still
///    open after `DRAIN` is not waited for; its connection task goes on until the response
///    or the process ends.
/// 2. Fire `cancel`, `WebDAV` shutdown and the write cutoff, because the server can also
///    end without `cancel`.
/// 3. Wait for the repair task, at most `DRAIN`; abort it after that.
/// 4. Stop the torrent worker and its submissions and wait for them, at most `DRAIN`. A job
///    goes on at the next start from what is stored.
///    Abort the queue worker, the debrid task, health checks, Arr discovery, cleanup, the library,
///    maintenance, the update check, the warm task and the statistics task. An abort
///    asks; nothing waits for these tasks to end.
/// 5. Stop the PostgreSQL migration worker and wait for it.
/// 6. Save the uses of the C# STRM key, at most `DRAIN`.
/// 7. Wait for the metrics task, then for the usage task. Each writes once more.
/// 8. Wait for the mount task (Linux). It ends when the unmount is done.
/// 9. Seal tracked read sessions, verify none remains open, and save the last read times
///    (clearing the recording marker only when every tracked read ended and saved cleanly),
///    at most `DRAIN`. Then save what reads of hosted files showed, at most `DRAIN`.
/// 10. Close the provider connections, at most `DRAIN`.
/// 11. Close the database.
pub async fn serve(
    listener: TcpListener,
    boot: &Boot,
    vars: impl IntoIterator<Item = (String, String)>,
    cancel: CancellationToken,
) -> anyhow::Result<Exit> {
    serve_with(listener, boot, vars, cancel, || {}).await
}

/// [`serve`], and calls `ready` once when startup is done: the database is open and
/// migrated, the settings are loaded, the providers, the queue and sign-in have started,
/// and the HTTP server is about to accept. A new version is then past the point where the
/// old one comes back. The mount may still fail after it; that is no startup error.
pub async fn serve_with(
    listener: TcpListener,
    boot: &Boot,
    vars: impl IntoIterator<Item = (String, String)>,
    cancel: CancellationToken,
    ready: impl FnOnce() + Send,
) -> anyhow::Result<Exit> {
    Box::pin(serve_with_primary(
        listener, boot, vars, cancel, ready, None,
    ))
    .await
}

/// [`serve_with`], attaching `primary` so the process's single-threaded Tokio runtime acts
/// as shard 0 of [`IoRuntime`] and spills overflow NNTP shards only under saturation.
pub async fn serve_with_primary(
    listener: TcpListener,
    boot: &Boot,
    vars: impl IntoIterator<Item = (String, String)>,
    cancel: CancellationToken,
    ready: impl FnOnce() + Send,
    primary: Option<PrimaryHooks>,
) -> anyhow::Result<Exit> {
    Box::pin(run(listener, boot, vars, cancel, |_| ready(), primary)).await
}

/// [`serve_with_primary`], whose `ready` also gets the torrent jobs.
pub(crate) async fn run(
    listener: TcpListener,
    boot: &Boot,
    vars: impl IntoIterator<Item = (String, String)>,
    cancel: CancellationToken,
    ready: impl FnOnce(&Arc<Torrents>) + Send,
    primary: Option<PrimaryHooks>,
) -> anyhow::Result<Exit> {
    #[cfg(debug_assertions)]
    crate::update::hooks::start().await?;
    let vars: Vec<(String, String)> = vars.into_iter().collect();
    let debrid_endpoints = Box::new(debrid::endpoints(&vars)?);
    let Opened {
        overrides,
        initial_admin,
        default_cache_dir,
        replaced,
        file,
        cutover_error,
        listener,
        db,
    } = match open(listener, boot, &vars, &cancel).await? {
        ControlFlow::Continue(opened) => opened,
        ControlFlow::Break(exit) => return Ok(exit),
    };
    debrid::warn_simulator(&vars);
    crate::release_notes::record_version(&db)
        .await
        .context("recording the running version")?;
    let (store, settings, tuning) = load_settings(&db, &overrides, &default_cache_dir).await?;
    // Before any task can read or claim these jobs, also when repairs are off.
    db.resume_par2(infinidysk_db::now_ms())
        .await
        .context("settling interrupted repair jobs")?;
    // After a migration adds an index, SQLite reads every index of that table here and
    // holds the write lock. On a large library that can take longer than `BUSY_TIMEOUT`,
    // and a startup write that times out ends the process. So nothing else may write yet.
    if let Err(error) = db.optimize().await {
        warn!(reason = %error, "could not refresh database statistics");
    }
    if cancel.is_cancelled() {
        db.close().await;
        return Ok(Exit::Stopped);
    }

    let Providers {
        quotas,
        quota_task,
        bandwidth,
        proxy,
        client,
        repairs,
        warm_task,
    } = start_providers(&db, &settings, boot, &cancel, primary.as_ref()).await?;
    let optimize_task = spawn_optimize(db.clone(), cancel.clone());
    let now = infinidysk_db::now_ms();
    // `cache_pins` skips expired rows and the pin monitor purges them later.
    if let Err(error) = db.expire_cache_pins(now).await {
        warn!(reason = %error, "could not remove expired cache pins at startup");
    }
    let pin_rows = db.cache_pins(now).await?;
    let cache = build_cache(&tuning, &client, !pin_rows.is_empty()).await;
    let notifications = Arc::new(Notifications::new(cancel.clone()));
    notifications.configure(&settings.notification_destinations);
    // Before the queue, the filesystem and the mount: all of them use its accounts.
    let debrid = Arc::new(
        // Boxed to keep the future of `serve` small.
        Box::pin(Debrid::start(
            db.clone(),
            &settings,
            store.locked_debrid_accounts(),
            *debrid_endpoints,
        ))
        .await
        .context("setting up debrid accounts")?,
    );
    let debrid_task = spawn_named("debrid", Arc::clone(&debrid).run());
    let queue_events = Arc::clone(&notifications);
    let queue = Arc::new(
        Queue::new(db.clone(), Arc::clone(&client))
            .with_import_observer(move |job| queue_events.emit_import(job)),
    );
    queue.restore().await.context("loading the queue pause")?;
    queue.set_concurrency(settings.queue.concurrency.into());
    db.set_nzb_retention_days(settings.queue.nzb_retention_days);
    let (cleanup, history_days) = watch::channel(settings.queue.history_retention_days);
    set_rules(&queue, &settings);
    // Subscribed before anything is added, so the first forget covers it.
    let remote = if settings.rclone_rc.enabled {
        Some((
            crate::rclone_rc::RcClient::new(&settings.rclone_rc)?,
            db.subscribe_listings(),
        ))
    } else {
        None
    };
    add_categories(&queue, &settings).await;

    let (arr_tx, arr_rx) = watch::channel(arr_instances(&settings.arr_instances));
    let (health_tx, health_rx) = watch::channel(health_settings(&settings.health));
    let (fault_tx, fault_rx) = mpsc::unbounded_channel::<FaultReport>();
    let vfs = build_vfs(
        &db,
        &client,
        &cache,
        &tuning,
        &settings,
        debrid.accounts(),
        fault_tx,
    );
    let pins = crate::pins::Pins::restore(&cache, &vfs, pin_rows).await;
    crate::metrics::warn_memory_budget(&tuning, settings.performance.preset);
    let handoff = Arc::new(crate::handoff::Writer::new(
        Arc::clone(&vfs),
        (boot.uid, boot.gid),
        &settings,
    ));
    queue.set_handoff(Arc::clone(&handoff) as _);
    queue.set_metadata_sink({
        let vfs = Arc::clone(&vfs);
        move |id, epoch, meta| vfs.cache_import(id, epoch, meta)
    });
    client.set_check_streaming({
        let sessions = Arc::clone(vfs.sessions());
        move || sessions.has_open_usenet()
    });
    let analyzes = crate::probe::available(&boot.ffprobe).await;
    let worker = start_worker(&queue, health_rx.clone(), analyzes);
    let torrents = crate::torrents::start(&queue, debrid.accounts(), &vfs, &handoff)
        .await
        .context("loading the torrent jobs")?;
    let config = Arc::new(RwLock::new(store));
    let sab =
        Sab::new(Arc::clone(&queue), Arc::clone(&config)).context("building the NZB fetcher")?;
    let discovery = Arc::new(
        Discovery::new(
            Arc::clone(&config),
            Arc::clone(&sab.probes),
            Arc::clone(&queue),
        )
        .context("building the Arr client")?
        .with_torrents(Arc::clone(&torrents)),
    );
    // Before health and the webhooks: both ask which Arrs can get torrents.
    discovery.restore().await;
    let qbit = Arc::new(crate::qbit::Qbit::new(
        Arc::clone(&torrents),
        Arc::clone(&queue),
        Arc::clone(&config),
        Arc::clone(&discovery),
    ));
    let categories = Arc::clone(&discovery);
    let torrent_clients = Arc::clone(&discovery);
    let health_events = Arc::clone(&notifications);
    let health_queue = Arc::clone(&queue);
    let health = Health::new(db.clone(), Arc::clone(&client), arr_rx, health_rx)
        .context("setting up health checks")?
        .with_action_observer(move |item, actionable| {
            let event = if actionable {
                config::NotificationEvent::ActionNeeded
            } else {
                config::NotificationEvent::HealthRecovered
            };
            health_events.emit_file(event, item.id.0, health_queue.file_report_name(item));
        })
        .with_category_owner(move |arr, folder| categories.owns_folder(arr, folder))
        .with_torrent_clients(move |arr| torrent_clients.has_torrent_client(arr));
    let (health, busy) = gate_health(health, &queue, &vfs, analyzes, boot);
    let health_task = {
        let health = Arc::clone(&health);
        spawn_named("health", async move { health.run().await })
    };
    let checks = Arc::new(debrid::checks::Checks::new(
        Arc::clone(&debrid),
        db.clone(),
        health_tx.subscribe(),
        {
            let (queue, sessions) = (Arc::clone(&queue), Arc::clone(vfs.sessions()));
            move || sessions.has_open() || !queue.active().is_empty()
        },
        Arc::clone(&notifications),
    ));
    let checks_task = spawn_named("hosted-health", Arc::clone(&checks).run());
    // Playback damage, batched per file so a broken stretch costs one blob rewrite.
    spawn_named(
        "playback-damage",
        record_playback_damage(fault_rx, Arc::clone(&health), db.clone()),
    );
    let mut experiments = infinidysk_core::experiments().to_vec();
    experiments.retain(|name| !config::promoted_experiment(name));
    if !experiments.is_empty() {
        tracing::warn!(?experiments, "experiments on");
    }
    trace_reads(boot, &vfs);
    let unread = crate::metrics::unread::Unread::load(&db, replaced)
        .await
        .context("loading read recording")?;
    // Install before FUSE mounts so even the first lookup gets the right directory modes.
    if settings.webdav.client_delete {
        vfs.set_remover(crate::client_delete::remover(crate::client_delete::Parts {
            db: db.clone(),
            config: Arc::clone(&config),
            discovery: Arc::clone(&discovery),
        }));
    }
    // Installed before FUSE mounts so the first legacy symlink lookup resolves cleanly.
    let (path_source, paths) = crate::upgrade::imported_paths(&db).await?;
    let (imported_paths, imported_paths_saver) = paths.unzip();
    if let Some(uses) = imported_paths {
        let aliases = crate::upgrade::imported_aliases(&db).await?;
        vfs.set_aliased_legacy_paths(Some(uses), aliases);
    }
    let fuse = fuse_enabled(settings.mount.fuse);
    // Just before the first delivery path that serves reads: FUSE here, else `WebDAV`
    // below. A start that stops earlier read nothing, so its recording marker must not
    // cost the next start its floor.
    if fuse {
        unread
            .record(&db)
            .await
            .context("starting read recording")?;
    }
    let (mount_tx, mount_rx) = watch::channel(Err(if fuse {
        crate::healthcheck::MOUNTING.to_owned()
    } else {
        fuse_off_reason(settings.mount.fuse).to_owned()
    }));
    #[cfg(not(target_os = "linux"))]
    drop(mount_tx);
    #[cfg(target_os = "linux")]
    let invalidator = Arc::new(infinidysk_mount::Invalidator::default());
    #[cfg(target_os = "linux")]
    let mount = fuse.then(|| {
        spawn_named(
            "mount",
            infinidysk_mount::run(
                Arc::clone(&vfs),
                Arc::clone(&invalidator),
                mount_config(&settings, &tuning, boot),
                mount_tx,
                cancel.clone(),
            ),
        )
    });
    let maintenance_live = Arc::new(crate::maintenance::Tracker::default());
    let healthcheck = Arc::new(crate::healthcheck::Healthcheck::new(
        db.clone(),
        mount_rx.clone(),
        fuse.then(|| settings.mount.dir.clone().into()),
        worker.abort_handle(),
    ));
    let unread_saver = crate::metrics::unread::UnreadSaver::start(
        db.clone(),
        Arc::clone(&unread),
        Arc::clone(vfs.sessions()),
    );
    let metrics = Arc::new(Metrics::new(
        &boot.metrics_path,
        Sources {
            torrents: Arc::clone(&torrents),
            checks: Arc::clone(&checks),
            notifications: Arc::clone(&notifications),
            client: Arc::clone(&client),
            vfs: Arc::clone(&vfs),
            queue: Arc::clone(&queue),
            health: Arc::clone(&health),
            cache: Arc::clone(&cache),
            maintenance: Arc::clone(&maintenance_live),
            debrid: Arc::clone(debrid.accounts()),
            mount: mount_rx.clone(),
        },
        Arc::clone(&unread),
    ));
    let sab = sab.with_metrics(Arc::clone(&metrics));
    let metrics_task = {
        let metrics = Arc::clone(&metrics);
        let cancel = cancel.clone();
        spawn_named("metrics", async move { metrics.run(cancel).await })
    };

    let (legacy_strm, legacy_strm_saver) = crate::upgrade::legacy_strm(&db).await.unzip();
    let (altmount_strm, altmount_strm_saver) = crate::upgrade::altmount_strm(&db).await.unzip();
    let dav = Arc::new(WebDav {
        vfs: Arc::clone(&vfs),
        queue: Arc::clone(&queue),
        access: std::sync::RwLock::new(Access {
            legacy_strm,
            altmount_strm,
            ..access(&settings)
        }),
    });
    let updates = Arc::new(crate::update::Updates::new(settings.update.check));
    let live = Live {
        notifications,
        updates: Arc::clone(&updates),
        client: Arc::clone(&client),
        dav: Arc::clone(&dav),
        cache: Arc::clone(&cache),
        arr: arr_tx.clone(),
        health: health_tx,
        applied: Mutex::new(Box::new(Applied {
            providers: settings.providers.clone(),
            route: settings.network.provider_proxy.route().cloned(),
            proxy,
            limit: download_limit(&settings),
            performance: settings.performance.clone(),
        })),
        quotas,
        bandwidth,
        cleanup,
        mount_dir: settings.mount.dir.clone(),
        fuse: settings.mount.fuse,
        epoch_times: settings.mount.epoch_times,
        tuning,
        default_cache_dir,
        experiments: settings.experiments.clone(),
        par2_repair: settings.health.par2_repair,
        rclone_rc: settings.rclone_rc.clone(),
        handoff: Arc::clone(&handoff),
    };
    let auth = Auth::start(&db, &config, initial_admin).await?;
    let cleanup_task = spawn_named(
        "cleanup",
        crate::cleanup::run(
            db.clone(),
            Arc::clone(&config),
            history_days,
            Arc::clone(&discovery),
            arr_tx.subscribe(),
            Arc::clone(&handoff),
            Arc::clone(&queue),
        ),
    );
    let library = Arc::new(
        crate::library::Library::load(crate::library::Parts {
            path_source,
            db: db.clone(),
            vfs: Arc::clone(&vfs),
            handoff: Arc::clone(&handoff),
            dav: Arc::clone(&dav),
            config: Arc::clone(&config),
            discovery: Arc::clone(&discovery),
            mount_dir: settings.mount.dir.clone(),
            busy: Box::new(busy),
        })
        .await,
    );
    let library_task = spawn_named("library", Arc::clone(&library).run());
    let repair_task = if infinidysk_core::experiment("par2-repair") {
        let publisher = crate::repair::Publisher::new(Arc::clone(&repairs), Arc::clone(&vfs))?;
        #[cfg(target_os = "linux")]
        let publisher = if fuse {
            publisher.with_mount(invalidator)
        } else {
            publisher
        };
        Some(spawn_named(
            "repair",
            Arc::clone(&repairs).run(
                Arc::clone(&client),
                publisher,
                Arc::clone(&health),
                cancel.clone(),
            ),
        ))
    } else {
        None
    };
    // Rereads the bound bucket marker in the background; independent of `par2-repair`.
    repairs
        .bucket()
        .start(&settings.par2_bucket, cancel.clone());
    // Uploads, then idle trim of verified local copies; neither needs `par2-repair`.
    let bucket_task = infinidysk_core::experiment(crate::repair::bucket::EXPERIMENT).then(|| {
        let copies = crate::repair::bucket::copy::follow(
            Arc::clone(&repairs),
            repairs.bucket_changes(),
            cancel.clone(),
        );
        let trim = crate::repair::bucket::idle::follow(
            Arc::clone(&repairs),
            Arc::clone(&vfs),
            repairs.bucket_changes(),
            cancel.clone(),
            crate::repair::bucket::trim::Room::STORE,
        );
        spawn_named("repair-bucket", async move {
            tokio::join!(copies, trim);
        })
    });
    let restart = Arc::new(AtomicBool::new(false));
    let backups = Arc::new(
        crate::backup::Backups::new(crate::backup::Parts {
            db: db.clone(),
            repairs: Arc::clone(&repairs),
            config: Arc::clone(&config),
            // After a cutover the database is PostgreSQL, whatever the boot URL says.
            live: if db.is_postgres() {
                None
            } else {
                sqlite_path(&boot.database_url)
            },
            config_dir: boot.config_dir.clone(),
            owner: (boot.uid, boot.gid),
            tracker: Arc::clone(&maintenance_live),
        })
        .await,
    );
    let maintenance = crate::maintenance::Maintenance::load(crate::maintenance::Parts {
        repairs: Arc::clone(&repairs),
        client: Arc::clone(&client),
        health: Arc::clone(&health),
        db: db.clone(),
        vfs: Arc::clone(&vfs),
        handoff,
        config: Arc::clone(&config),
        library: Arc::clone(&library),
        discovery: Arc::clone(&discovery),
        queue: Arc::clone(&queue),
        metrics: Arc::clone(&metrics),
        mount_dir: settings.mount.dir.clone(),
        live: maintenance_live,
        backups: Arc::clone(&backups),
    })
    .await;
    let maintenance_task = spawn_named("maintenance", Arc::clone(&maintenance).run());
    let discovery_task = spawn_named(
        "arr-discovery",
        crate::arr::run(
            Arc::clone(&discovery),
            arr_tx.subscribe(),
            arr_tx.subscribe(),
            remote,
        ),
    );
    let update_task = {
        let updates = Arc::clone(&updates);
        let cancel = cancel.clone();
        spawn_named("updates", async move { updates.run(cancel).await })
    };
    let updater = Arc::new(crate::update::api::Updater::new(&boot.home, db.is_postgres()).await);
    let database = crate::database::Migrator::new(
        db.clone(),
        boot,
        &boot.home,
        file,
        crate::database::LIMITS,
        cutover_error,
    );
    database.resume().await;
    let admin = Arc::new(Admin {
        pins,
        config: Arc::clone(&config),
        queue: Arc::clone(&queue),
        client: Arc::clone(&client),
        debrid,
        qbit,
        checks,
        torrents: Arc::clone(&torrents),
        vfs: Arc::clone(&vfs),
        health,
        repairs,
        live,
        space_preview: admin::SpacePreview::default(),
        metrics,
        arr: discovery,
        tests: crate::provider_test::Tests::load(db.clone())
            .await
            .context("loading provider speeds")?,
        mount: mount_rx,
        library,
        maintenance,
        backups,
        updates,
        updater: Arc::clone(&updater),
        database: Arc::clone(&database),
        leftovers: Arc::new(crate::upgrade::leftovers::Leftovers::new(
            boot.config_dir.clone(),
            sqlite_path(&boot.database_url).as_deref(),
            &boot.metrics_path,
            boot.log_dir.clone(),
        )),
        cancel: cancel.clone(),
        restart: Arc::clone(&restart),
        api_docs: boot.api_docs,
    });
    let pin_task = spawn_named("pins", crate::pins::Pins::run(Arc::clone(&admin)));
    let webdav_stop = infinidysk_webdav::Shutdown::new();
    let app = routes(sab, healthcheck, admin, auth, dav, webdav_stop.clone()).await;
    // Before routing, so probe calls reach the SAB route.
    let app = axum::middleware::map_request(probe_path).layer(app);
    let app = axum::middleware::map_request(crate::listener::refuse_http2).layer(app);

    if !fuse {
        unread
            .record(&db)
            .await
            .context("starting read recording")?;
    }
    drop(unread);
    info!(addr = %listener.local_addr()?, "listening");
    ready(&torrents);
    let write_cutoff = crate::listener::WriteCutoff::new();
    let listener = crate::listener::Listener::new(listener, crate::listener::WRITE_TIMEOUT)
        .with_cutoff(write_cutoff.clone());
    let server = axum::serve(listener, crate::listener::WithPeer(app))
        .with_graceful_shutdown(cancel.clone().cancelled_owned());
    let served = tokio::select! {
        served = server.into_future() => {
            served.context("serving HTTP")
        }
        () = async {
            cancel.cancelled().await;
            // End active WebDAV / STRM playback right away so connections drain inside
            // `DRAIN`, while letting normal API replies (such as update/restart 202) flush.
            webdav_stop.trigger();
            tokio::time::sleep(SHUTDOWN_WRITE_GRACE).await;
            // Cut stalled or trickling playback socket writes before `DRAIN` ends so their
            // bodies (and tracked read sessions) drop before final unread accounting runs,
            // without truncating unrelated HTTP responses.
            write_cutoff.trigger();
            tokio::time::sleep(DRAIN.saturating_sub(SHUTDOWN_WRITE_GRACE)).await;
        } => {
            warn!(reason = "open responses did not finish in time", "closing open connections");
            Ok(())
        }
    };
    // Stop. Keep this order; it is the stop order in the doc comment.
    cancel.cancel();
    webdav_stop.trigger();
    write_cutoff.trigger();
    if let Some(mut task) = repair_task
        && tokio::time::timeout(DRAIN, &mut task).await.is_err()
    {
        task.abort();
        warn!(
            reason = "repair finalization is still pending",
            "repair will reconcile after restart"
        );
    }
    if let Some(task) = bucket_task {
        task.abort();
        let _ = task.await;
    }
    pin_task.abort();
    if tokio::time::timeout(DRAIN, torrents.stop()).await.is_err() {
        warn!(
            reason = "a torrent job did not stop in time",
            "it goes on after the next start"
        );
    }
    worker.abort();
    debrid_task.abort();
    checks_task.abort();
    health_task.abort();
    discovery_task.abort();
    cleanup_task.abort();
    library_task.abort();
    maintenance_task.abort();
    update_task.abort();
    warm_task.abort();
    optimize_task.abort();
    database.stop().await;
    // The HTTP server has stopped, so no HTTP request counts another STRM use.
    if let Some(saver) = legacy_strm_saver {
        saver.finish(DRAIN).await;
    }
    if let Some(saver) = altmount_strm_saver {
        saver.finish(DRAIN).await;
    }
    let _ = metrics_task.await;
    let _ = quota_task.await;
    #[cfg(target_os = "linux")]
    if let Some(mount) = mount {
        let _ = mount.await;
    }
    // Nothing reads files anymore (HTTP and FUSE stopped): save legacy path uses and last
    // read times before the database closes.
    if let Some(saver) = imported_paths_saver {
        saver.finish(DRAIN).await;
    }
    unread_saver.finish(DRAIN, served.is_ok()).await;
    if tokio::time::timeout(DRAIN, vfs.save_hosted_reads())
        .await
        .is_err()
    {
        warn!("saving what reads of torrent files showed did not finish in time");
    }
    client.close(DRAIN).await;
    db.close().await;
    info!("stopped");
    // A restart asked for at the same time wins; the next start drops the planned update.
    served.map(|()| {
        if restart.load(Ordering::Relaxed) {
            Exit::Restart
        } else if updater.installing() {
            Exit::Update
        } else {
            Exit::Stopped
        }
    })
}

/// What [`open`] leaves for the rest of startup.
struct Opened {
    /// Settings supplied through the environment.
    overrides: Vec<config::Override>,
    initial_admin: Option<crate::auth::InitialAdmin>,
    /// The disk cache folder when none is saved: `cache` in the config folder.
    default_cache_dir: String,
    /// Whether a restore replaced the database at this start.
    replaced: bool,
    /// The boot file as the switch to PostgreSQL left it.
    file: crate::database::BootFile,
    /// Why a requested switch to PostgreSQL did not happen.
    cutover_error: Option<String>,
    listener: TcpListener,
    db: Db,
}

/// Opens the database and finishes what must happen before anything uses it: a pending
/// restore, a switch to PostgreSQL and the import of a C# install. Breaks with how
/// [`serve`] must end when a restore rolls back or `cancel` fired on the way; the
/// database is closed then.
async fn open(
    listener: TcpListener,
    boot: &Boot,
    vars: &[(String, String)],
    cancel: &CancellationToken,
) -> anyhow::Result<ControlFlow<Exit, Opened>> {
    // Input is checked before a pending restore moves anything, so a bad variable does
    // not roll back a restore that neither database failed.
    let overrides = config::parse_overrides(vars.iter().cloned())?;
    check_endpoints(&config::check_supplied(&overrides)?.providers)?;
    let initial_admin = crate::auth::InitialAdmin::from_vars(vars)?;
    let pending = crate::backup::boot::apply_pending(boot)?;
    let default_cache_dir = boot.home.join("cache").display().to_string();
    let db = match Db::connect(&boot.database_url).await {
        Ok(db) => db,
        Err(error) => {
            // Only a server that is down or busy excuses a new version. A URL, TLS or login
            // failure can be its fault, so that still puts the old version back.
            let unreachable = matches!(
                &error,
                infinidysk_db::Error::PostgresConnect(failure) if failure.is_unreachable()
            );
            // Only text leaves here: the URL can hold a password.
            let reason = crate::database::reason(&error.into(), &boot.database_url);
            if pending.swapped() {
                warn!(%reason, "the restored database did not open; putting the previous one back");
                crate::backup::boot::begin_roll_back(boot, pending, &reason)?;
                return Ok(ControlFlow::Break(Exit::Restart));
            }
            let error = if unreachable {
                anyhow::Error::new(DatabaseUnreachable(reason))
            } else {
                anyhow::anyhow!(reason)
            };
            return Err(error.context("opening the database"));
        }
    };
    // Past `finish` a restore no longer rolls back, so its settings must load first.
    // Providers are built after `finish`, so their endpoints are checked here too.
    if pending.swapped()
        && let Err(error) =
            ConfigStore::load_overrides(db.clone(), &overrides, default_cache_dir.clone())
                .await
                .map_err(anyhow::Error::from)
                .and_then(|store| Ok(check_endpoints(&store.settings().providers)?))
    {
        db.close().await;
        let reason = format!("{:#}", error.context("loading settings"));
        warn!(%reason, "the restored database did not open; putting the previous one back");
        crate::backup::boot::begin_roll_back(boot, pending, &reason)?;
        return Ok(ControlFlow::Break(Exit::Restart));
    }
    // `finish` records the switch; startup below also starts read recording over, in
    // case recording it failed.
    let replaced = pending.replaced();
    crate::backup::boot::finish(&db, boot, pending).await?;
    let booted = crate::database::serve_cutover(
        listener,
        db,
        boot,
        &boot.home,
        crate::database::LIMITS,
        cancel,
    )
    .await
    .context("switching to PostgreSQL")?;
    let (listener, db) = (booted.listener, booted.db);
    if cancel.is_cancelled() {
        db.close().await;
        return Ok(ControlFlow::Break(Exit::Stopped));
    }
    let listener =
        crate::upgrade::serve_import(listener, &db, &boot.config_dir, &default_cache_dir, cancel)
            .await
            .context("serving the C# import")?;
    if cancel.is_cancelled() {
        db.close().await;
        return Ok(ControlFlow::Break(Exit::Stopped));
    }
    crate::upgrade::fill_handoff_jobs_migrated(&db, &boot.config_dir).await;
    Ok(ControlFlow::Continue(Opened {
        overrides,
        initial_admin,
        default_cache_dir,
        replaced,
        file: booted.file,
        cutover_error: booted.error,
        listener,
        db,
    }))
}

/// Loads the settings, stores the secrets a fresh install lacks, and turns the saved
/// experiments on. Returns the store, its settings and the tuning in effect.
async fn load_settings(
    db: &Db,
    overrides: &[config::Override],
    default_cache_dir: &str,
) -> anyhow::Result<(ConfigStore, Box<Settings>, Tuning)> {
    let mut store =
        ConfigStore::load_overrides(db.clone(), overrides, default_cache_dir.to_owned())
            .await
            .context("loading settings")?;
    store
        .generate_missing_secrets()
        .await
        .context("storing generated secrets")?;
    crate::maintenance::schedule_dead_links(db, &mut store).await;
    // Keep the startup snapshot out of the server future as settings grow.
    let settings = Box::new(store.settings().clone());
    // ponytail: the PAR2 setting still uses the switch it had as an experiment, which is
    // read once per process. Pass it to each part when it should apply without a restart.
    let mut on = settings.experiments.clone();
    on.extend(
        settings
            .health
            .par2_repair
            .then(|| "par2-repair".to_owned()),
    );
    infinidysk_core::enable_experiments(&on);
    let tuning = effective_tuning(&settings.performance, default_cache_dir);
    Ok((store, settings, tuning))
}

/// The provider side, as [`start_providers`] leaves it.
struct Providers {
    quotas: Arc<Quotas>,
    /// Saves provider usage. Ends by itself once `cancel` fires.
    quota_task: JoinHandle<()>,
    bandwidth: Arc<Bandwidth>,
    proxy: ProviderRoute,
    client: Arc<Client>,
    repairs: Arc<crate::repair::Repairs>,
    /// Keeps idle provider connections open.
    warm_task: JoinHandle<()>,
}

/// Loads provider usage and starts its task, builds the NNTP client, restores the saved
/// repair articles and starts the task that keeps idle connections warm.
async fn start_providers(
    db: &Db,
    settings: &Settings,
    boot: &Boot,
    cancel: &CancellationToken,
    primary: Option<&PrimaryHooks>,
) -> anyhow::Result<Providers> {
    let quotas = Arc::new(
        Quotas::load(db.clone())
            .await
            .context("loading provider usage")?,
    );
    quotas.configure(&settings.providers);
    let quota_task = {
        let quotas = Arc::clone(&quotas);
        let cancel = cancel.clone();
        spawn_named("quotas", async move { quotas.run(cancel).await })
    };
    let bandwidth = Arc::new(Bandwidth::new(download_limit(settings)));
    let proxy = provider_proxy(&settings.network.provider_proxy)
        .context("configuring the provider proxy")?;
    let config = IoRuntimeConfig::default();
    let (io_runtime, mode) = match primary {
        Some(hooks) => (
            IoRuntime::with_primary(hooks, tokio::runtime::Handle::current(), config)
                .context("starting the co-located NNTP I/O runtime")?,
            "primary-overflow",
        ),
        None => (
            IoRuntime::new(config).context("starting the dedicated NNTP I/O runtime")?,
            "dedicated-shards",
        ),
    };
    info!(
        mode,
        min_shards = config.min_shards,
        max_shards = config.max_shards,
        "started NNTP I/O runtime"
    );
    warn_without_source(settings);
    let client = Arc::new(Client::with_io_runtime(
        providers(&settings.providers, &proxy, &quotas, &bandwidth)?,
        Some(Arc::new(io_runtime)),
    ));
    let repairs = crate::repair::install(&client, db.clone(), boot.config_dir.join("repairs"));
    repairs
        .restore_embedded()
        .await
        .context("restoring saved repair articles")?;
    let warm_task = {
        let client = Arc::clone(&client);
        let cancel = cancel.clone();
        spawn_named("provider-warm", async move {
            let mut tick = tokio::time::interval(IDLE_TIMEOUT / 2);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    () = cancel.cancelled() => break,
                    _ = tick.tick() => client.warm().await,
                }
            }
        })
    };
    Ok(Providers {
        quotas,
        quota_task,
        bandwidth,
        proxy,
        client,
        repairs,
        warm_task,
    })
}

/// Starts the task that refreshes stale query planner statistics every
/// [`OPTIMIZE_EVERY`]. Startup has just refreshed them, so the first time is later.
fn spawn_optimize(db: Db, cancel: CancellationToken) -> JoinHandle<()> {
    spawn_named("db-optimize", async move {
        let first = tokio::time::Instant::now() + OPTIMIZE_EVERY;
        let mut tick = tokio::time::interval_at(first, OPTIMIZE_EVERY);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                () = cancel.cancelled() => break,
                _ = tick.tick() => {
                    let _writing = db.write_permit().await;
                    if let Err(error) = db.optimize().await {
                        warn!(reason = %error, "could not refresh database statistics");
                    }
                }
            }
        }
    })
}

/// Builds the segment cache and makes the NNTP client fill it.
async fn build_cache(tuning: &Tuning, client: &Client, restoring: bool) -> Arc<Cache> {
    let cache = Arc::new(Cache::new(
        tuning.memory_cache_enabled,
        u64::from(tuning.memory_cache_mb) * MB,
    ));
    cache
        .configure_for_start(&cache_config(tuning), restoring)
        .await;
    {
        // Imports read a release's first segments; playback usually starts there. A
        // stream's abandoned read-ahead arrives anyway, and seeks often come back to it.
        let cache = Arc::clone(&cache);
        client.set_sink(Box::new(move |id, workload, body, drained| {
            if workload == Workload::Queue || (drained && workload == Workload::Stream) {
                cache.insert(id, body);
            }
        }));
    }
    cache
}

/// What a failed read reports: the file, the version it read, the segment and the fault.
type FaultReport = (ItemId, Option<ReadVersion>, usize, Fault);

/// Builds the virtual filesystem. Failed reads go to `fault_tx`.
fn build_vfs(
    db: &Db,
    client: &Arc<Client>,
    cache: &Arc<Cache>,
    tuning: &Tuning,
    settings: &Settings,
    accounts: &Arc<Accounts>,
    fault_tx: mpsc::UnboundedSender<FaultReport>,
) -> Arc<Vfs> {
    let vfs = Vfs::new(
        db.clone(),
        Arc::clone(client),
        Budget::new(
            usize::try_from(u64::from(tuning.read_ahead_memory_mb) * MB).unwrap_or(usize::MAX),
        ),
        read_ahead(&settings.performance),
        &settings.mount.dir,
    )
    .with_meta_cache_bytes(settings.performance.preset.meta_cache_bytes())
    .with_cache(Arc::clone(cache))
    .with_accounts(Arc::clone(accounts))
    .with_report(Arc::new(move |id, version, index, fault| {
        // Fails only at shutdown, when nobody records damage anymore.
        let _ = fault_tx.send((id, version, index, fault));
    }));
    // Repairs replace bytes under open readers, so every read must coordinate.
    let vfs = Arc::new(if infinidysk_core::experiment("par2-repair") {
        vfs.with_repair_publisher()
    } else {
        vfs
    });
    vfs.set_gap_tolerance(settings.health.degraded_tolerance);
    vfs
}

/// Gives the queue its first check and starts the queue worker.
fn start_worker(
    queue: &Arc<Queue>,
    settings: watch::Receiver<HealthSettings>,
    analyzes: bool,
) -> JoinHandle<()> {
    queue.set_verifier(Arc::new(FirstCheck { settings, analyzes }));
    if infinidysk_core::experiment("par2-repair") {
        queue.enable_par2();
    }
    let queue = Arc::clone(queue);
    spawn_named("queue", async move { queue.run().await })
}

/// Makes health checks give way to imports and streams. Also returns that test, whether
/// an import or a stream is running, for the library.
fn gate_health(
    health: Health,
    queue: &Arc<Queue>,
    vfs: &Arc<Vfs>,
    analyzes: bool,
    boot: &Boot,
) -> (Arc<Health>, impl Fn() -> bool + Send + Sync + use<>) {
    let importing = {
        let queue = Arc::clone(queue);
        move || !queue.active().is_empty()
    };
    // Health work, media analysis included, gives way for provider connections, which a
    // hosted file does not use. The library gives way for the sake of this host.
    let streaming = {
        let vfs = Arc::clone(vfs);
        move || vfs.sessions().has_open_usenet()
    };
    let playback = Arc::clone(vfs.sessions());
    let mut health = health
        .with_gates(importing.clone(), streaming.clone())
        .with_repair_delay(move |id, manual| playback.repair_delay(id, manual));
    let busy = {
        let (importing, vfs) = (importing.clone(), Arc::clone(vfs));
        move || importing() || vfs.sessions().has_open()
    };
    if analyzes {
        health = health.with_analyzer(crate::probe::analyzer(
            Arc::clone(vfs),
            boot.ffprobe.clone(),
            move || importing() || streaming(),
        ));
    }
    if infinidysk_core::experiment("par2-repair") {
        health = health.with_par2();
    }
    (Arc::new(health), busy)
}

/// Records the damage reads report, batched per file so a broken stretch costs one blob
/// rewrite. Runs until the runtime stops: `health` reaches the [`Vfs`] through its gates,
/// and the [`Vfs`] holds the sender.
async fn record_playback_damage(
    mut fault_rx: mpsc::UnboundedReceiver<FaultReport>,
    health: Arc<Health>,
    db: Db,
) {
    while let Some(first) = fault_rx.recv().await {
        let current = |v: &Option<ReadVersion>| v.as_ref().is_none_or(ReadVersion::is_current);
        let mut files = HashMap::new();
        let mut next = Some(first);
        while let Some((id, version, index, fault)) = next {
            if current(&version) {
                let entry = files
                    .entry(id)
                    .or_insert_with(|| (version.clone(), Vec::new(), Vec::new()));
                if !current(&entry.0) {
                    *entry = (version, Vec::new(), Vec::new());
                }
                match fault {
                    Fault::Missing => entry.1.push(index),
                    Fault::Corrupt => entry.2.push(index),
                }
            }
            next = fault_rx.try_recv().ok();
        }
        for (id, (version, missing, corrupt)) in files {
            // Publication pauses background work before taking item writers, so
            // the lease is awaited without the permit and taken under it without
            // waiting; a waiting pause never sits behind an item writer.
            let admitted = match &version {
                None => Some(None),
                Some(version) => loop {
                    let Some(waited) = version.read().await else {
                        break None;
                    };
                    drop(waited);
                    let writing = db.write_permit().await;
                    if let Some(lease) = version.try_read() {
                        break Some(Some((writing, lease)));
                    }
                },
            };
            let Some(_admitted) = admitted else {
                continue;
            };
            if let Err(error) = health.report(id, &missing, &corrupt).await {
                warn!(item = %id, reason = %error, "could not record playback damage");
            }
        }
    }
}

/// Traces the reads opened in the first [`Boot::trace_minutes`] minutes.
fn trace_reads(boot: &Boot, vfs: &Vfs) {
    if boot.trace_minutes > 0 {
        info!(minutes = boot.trace_minutes, "tracing new reads");
        vfs.sessions().set_tracing(Some(Tracing {
            until: Instant::now() + Duration::from_secs(u64::from(boot.trace_minutes) * 60),
            capacity: admin::TRACE_CAPACITY,
        }));
    }
}

/// How the FUSE mount is set up.
#[cfg(target_os = "linux")]
fn mount_config(settings: &Settings, tuning: &Tuning, boot: &Boot) -> infinidysk_mount::Config {
    infinidysk_mount::Config {
        mount_dir: settings.mount.dir.clone().into(),
        uid: boot.uid,
        gid: boot.gid,
        max_read: 1 << 20,
        max_readahead: tuning.fuse_max_readahead_kb * 1000,
        max_background: tuning.fuse_max_background,
        epoch_times: settings.mount.epoch_times,
    }
}

/// Every route of the one port: the SAB and qBittorrent APIs, Arr webhooks, the health check, the admin
/// API, sign-in, `WebDAV` and the UI.
async fn routes(
    sab: Sab,
    healthcheck: Arc<crate::healthcheck::Healthcheck>,
    admin: Arc<Admin>,
    auth: Arc<Auth>,
    dav: Arc<WebDav>,
    webdav_stop: infinidysk_webdav::Shutdown,
) -> axum::Router {
    let hooks = crate::arr::router(Arc::clone(&admin.arr));
    let qbit = crate::qbit::router(Arc::clone(&admin.qbit));
    let adoption = Arc::new(crate::upgrade::WebDavAdoption::load(Arc::clone(&admin)).await);
    sab::router(Arc::new(sab))
        .merge(hooks)
        .merge(qbit)
        .merge(crate::healthcheck::router(healthcheck))
        .merge(admin::router(admin, Arc::clone(&auth)))
        .merge(auth::router(auth))
        .merge(
            infinidysk_webdav::router_with_shutdown(dav, webdav_stop)
                .layer(axum::middleware::from_fn(mark_playback))
                .layer(axum::middleware::from_fn_with_state(
                    adoption,
                    crate::upgrade::adopt_webdav,
                )),
        )
        .layer(axum::middleware::from_fn(ui::serve))
}

/// Tags connections whose `WebDAV` / STRM `GET` returns a playback body so the shutdown
/// write cutoff ends stalled or trickling playback without cutting unrelated HTTP
/// responses early. Marks after the handler returns and before any byte is written, so a
/// shutdown `503` or a queued NZB download keeps the normal drain.
async fn mark_playback(request: Request, next: axum::middleware::Next) -> axum::response::Response {
    let mark = request
        .extensions()
        .get::<crate::listener::PlaybackMark>()
        .cloned();
    let response = next.run(request).await;
    if let Some(mark) = mark
        && response
            .extensions()
            .get::<infinidysk_webdav::PlaybackBody>()
            .is_some()
    {
        mark.mark();
    }
    response
}

/// Serves an Arr's probe calls: `…/infinidysk-probe-<nonce>/api` as the SAB API, and
/// `/qbittorrent/infinidysk-probe-<nonce>/api/v2/…` as the qBittorrent one.
pub(crate) async fn probe_path(mut req: Request) -> Request {
    let path = req.uri().path();
    let probe = crate::arr::nonce(path)
        .map(|nonce| (nonce, "/api".to_owned()))
        .or_else(|| crate::arr::torrent_nonce(path));
    if let Some((nonce, path)) = probe {
        let nonce = nonce.to_owned();
        let uri = match req.uri().query() {
            Some(query) => format!("{path}?{query}"),
            None => path,
        };
        if let Ok(uri) = uri.parse() {
            *req.uri_mut() = uri;
            req.extensions_mut().insert(Probe(nonce));
        }
    }
    req
}

fn set_rules(queue: &Queue, settings: &Settings) {
    queue.update_rules(|r| {
        r.check_percent = settings.health.import_check_percent;
        r.verify_article_offsets = settings.queue.verify_article_offsets;
        r.blocklist.clone_from(&settings.queue.extra_blocklist);
    });
}

/// Arr apps flag the SAB category folders as missing until something lands in them.
async fn add_categories(queue: &Queue, settings: &Settings) {
    let categories: Vec<&str> = settings.sab.categories().filter(|c| *c != "*").collect();
    if let Err(error) = queue.add_categories(&categories).await {
        warn!(reason = %error, "could not create the category folders");
    }
}

/// Enabled instances; health repairs through those whose profile supports it.
pub(crate) fn arr_instances(instances: &[config::ArrInstance]) -> Vec<Arr> {
    instances.iter().filter(|a| a.enabled).map(to_arr).collect()
}

pub(crate) fn to_arr(a: &config::ArrInstance) -> Arr {
    Arr {
        id: a.id,
        name: a.name.clone(),
        profile: match a.profile {
            config::ArrProfile::Sonarr => Profile::Sonarr,
            config::ArrProfile::Radarr => Profile::Radarr,
            config::ArrProfile::Lidarr => Profile::Lidarr,
            config::ArrProfile::Chaptarr => Profile::Chaptarr,
            config::ArrProfile::Whisparr => Profile::Whisparr,
            config::ArrProfile::Sportarr => Profile::Sportarr,
            config::ArrProfile::HolyArrs => Profile::HolyArrs,
            config::ArrProfile::Scryer => Profile::Scryer,
        },
        url: a.url.clone(),
        api_key: a.api_key.0.clone(),
    }
}

fn health_settings(h: &config::Health) -> HealthSettings {
    HealthSettings {
        enabled: h.enabled,
        sample_percent: h.check_percent,
        auto_repair: h.auto_repair,
        degraded_tolerance: h.degraded_tolerance,
        unowned_action: match h.unowned_action {
            config::UnownedAction::Delete => UnownedAction::Delete,
            config::UnownedAction::ActionNeeded => UnownedAction::ActionNeeded,
        },
        media_probe: h.media_probe,
    }
}

/// Counts an import at a 100 % sample as its files' first health check.
struct FirstCheck {
    settings: watch::Receiver<HealthSettings>,
    /// ffprobe is there to analyze good files.
    analyzes: bool,
}

impl Verifier for FirstCheck {
    fn verify<'a>(
        &'a self,
        articles: &'a dyn Articles,
        output: &'a Output,
        posted: Option<i64>,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<Option<infinidysk_db::FirstCheck>, import::Error>>
                + Send
                + 'a,
        >,
    > {
        let analyze = self.analyzes && self.settings.borrow().media_probe;
        Box::pin(async move {
            let name = output.path.last().map_or("", String::as_str);
            infinidysk_health::first_check(articles, &output.meta, name, posted, analyze)
                .await
                .map_err(|error| match error {
                    Unverified::Damaged(message) => import::Error::Missing(message),
                    Unverified::Inconclusive(error) => import::Error::Retry(error),
                })
        })
    }
}

/// Settings a save applies without a restart.
pub struct Live {
    pub(crate) notifications: Arc<Notifications>,
    /// The check for a newer release follows `update.check`.
    updates: Arc<crate::update::Updates>,
    client: Arc<Client>,
    dav: Arc<WebDav>,
    cache: Arc<Cache>,
    arr: watch::Sender<Vec<Arr>>,
    health: watch::Sender<HealthSettings>,
    /// Last applied, so saves that leave providers alone keep warm connections. Boxed
    /// to keep `serve`'s future small; `Live` lives in it.
    applied: Mutex<Box<Applied>>,
    quotas: Arc<Quotas>,
    bandwidth: Arc<Bandwidth>,
    /// Publishes the next daily history period and wakes NZB expiry on every save.
    cleanup: watch::Sender<Option<u32>>,
    /// What FUSE mounted; changing it needs a restart.
    mount_dir: String,
    /// `mount.fuse` as saved at startup.
    fuse: bool,
    epoch_times: bool,
    /// Tuning at startup, for the parts that need a restart.
    tuning: Tuning,
    /// The disk cache folder when none is saved: `cache` in the config folder.
    default_cache_dir: String,
    experiments: Vec<String>,
    par2_repair: bool,
    /// The rclone RC client is built at startup.
    rclone_rc: config::RcloneRc,
    handoff: Arc<crate::handoff::Writer>,
}

/// Settings in effect, for detecting changes on live apply.
struct Applied {
    providers: Vec<config::Provider>,
    /// The proxy settings while the proxy is on.
    route: Option<config::ProviderProxy>,
    proxy: ProviderRoute,
    /// The download limit in bytes per second.
    limit: Option<u64>,
    performance: config::Performance,
}

impl Applied {
    /// Applies provider, route, quota and download limit edits; returns whether the pools
    /// changed. Any of these edits first counts a new [`Quotas::invalidate`] generation,
    /// while `self` is locked, so a provider test sees it before the edit takes effect.
    /// Quota and limit edits keep the pools and their warm connections. Other provider
    /// edits replace the pools; a new route also closes the old ones.
    fn apply(
        &mut self,
        settings: &Settings,
        client: &Client,
        quotas: &Quotas,
        bandwidth: &Arc<Bandwidth>,
    ) -> anyhow::Result<bool> {
        let route = settings.network.provider_proxy.route();
        let new_route = self.route.as_ref() != route;
        let limit = download_limit(settings);
        if new_route || self.providers != settings.providers || self.limit != limit {
            quotas.invalidate();
        }
        quotas.configure(&settings.providers);
        bandwidth.set_limit(limit);
        self.limit = limit;
        // Quota edits apply through the shared usage counters, without new pools.
        let pools = |providers: &[config::Provider]| -> Vec<config::Provider> {
            providers
                .iter()
                .map(|p| config::Provider {
                    quota: None,
                    ..p.clone()
                })
                .collect()
        };
        if !new_route && pools(&self.providers) == pools(&settings.providers) {
            self.providers.clone_from(&settings.providers);
            return Ok(false);
        }
        let proxy = if new_route {
            provider_proxy(&settings.network.provider_proxy)
                .context("configuring the provider proxy")?
        } else {
            self.proxy.clone()
        };
        warn_without_source(settings);
        let next = providers(&settings.providers, &proxy, quotas, bandwidth)?;
        // Retire old pools on every rebuild so idle sockets close immediately,
        // queued admission waiters move to `next`, and in-flight sockets stay
        // counted against each provider's shared connection limit until they quit.
        client.retire(next);
        if new_route {
            // Nothing connects the old way after this.
            self.proxy.retire();
            info!(
                proxy = route.is_some(),
                "provider connections take the new route"
            );
        }
        self.providers.clone_from(&settings.providers);
        self.route = route.cloned();
        self.proxy = proxy;
        Ok(true)
    }
}

impl Live {
    pub async fn apply(&self, settings: &Settings) -> anyhow::Result<()> {
        self.notifications
            .configure(&settings.notification_destinations);
        self.updates.set_check(settings.update.check);
        let rebuilt = self
            .applied
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .apply(settings, &self.client, &self.quotas, &self.bandwidth)?;
        if rebuilt {
            let client = Arc::clone(&self.client);
            tokio::spawn(async move { client.warm_after_retire().await });
        }
        {
            // Replaced STRM keys and C#'s earlier form are the library converter's.
            let mut current = self
                .dav
                .access
                .write()
                .unwrap_or_else(PoisonError::into_inner);
            *current = Access {
                previous_strm: std::mem::take(&mut current.previous_strm),
                legacy_strm: current.legacy_strm.take(),
                altmount_strm: current.altmount_strm.take(),
                ..access(settings)
            };
        }
        self.arr
            .send_replace(arr_instances(&settings.arr_instances));
        self.health.send_replace(health_settings(&settings.health));
        self.dav
            .queue
            .set_concurrency(settings.queue.concurrency.into());
        self.dav
            .queue
            .db()
            .set_nzb_retention_days(settings.queue.nzb_retention_days);
        self.cleanup
            .send_replace(settings.queue.history_retention_days);
        set_rules(&self.dav.queue, settings);
        self.handoff.configure(settings);
        add_categories(&self.dav.queue, settings).await;
        let tuning = effective_tuning(&settings.performance, &self.default_cache_dir);
        self.dav
            .vfs
            .set_read_ahead(read_ahead(&settings.performance));
        self.dav
            .vfs
            .set_meta_cache_bytes(settings.performance.preset.meta_cache_bytes());
        self.dav
            .vfs
            .set_gap_tolerance(settings.health.degraded_tolerance);
        self.cache.configure(&cache_config(&tuning)).await;
        let performance_changed = {
            let mut applied = self.applied.lock().unwrap_or_else(PoisonError::into_inner);
            if applied.performance == settings.performance {
                false
            } else {
                applied.performance.clone_from(&settings.performance);
                true
            }
        };
        if performance_changed {
            crate::metrics::warn_memory_budget(&tuning, settings.performance.preset);
        }
        Ok(())
    }

    // ponytail: the shared read-ahead budget and FUSE knobs are fixed at startup;
    // resize them live if restarts for tuning become a nuisance.
    pub fn restart_required(&self, settings: &Settings) -> bool {
        let tuning = settings.performance.effective();
        settings.mount.dir != self.mount_dir
            || settings.mount.fuse != self.fuse
            || settings.mount.epoch_times != self.epoch_times
            || settings.webdav.client_delete != self.dav.vfs.can_remove()
            || tuning.read_ahead_memory_mb != self.tuning.read_ahead_memory_mb
            || tuning.fuse_max_readahead_kb != self.tuning.fuse_max_readahead_kb
            || tuning.fuse_max_background != self.tuning.fuse_max_background
            || settings.experiments != self.experiments
            || settings.health.par2_repair != self.par2_repair
            || ((settings.rclone_rc.enabled || self.rclone_rc.enabled)
                && settings.rclone_rc != self.rclone_rc)
    }

    pub const fn cache(&self) -> &Arc<Cache> {
        &self.cache
    }

    /// The route provider connections take now, and the provider generation. Read
    /// together under the lock every provider, route, quota and limit edit holds, so
    /// the route is the one of that generation. The generation also counts usage
    /// resets; see [`Quotas::invalidate`].
    pub(crate) fn route(&self) -> (u64, ProviderRoute) {
        let applied = self.applied.lock().unwrap_or_else(PoisonError::into_inner);
        (self.quotas.generation(), applied.proxy.clone())
    }

    /// Follows the provider generation; see [`Self::route`].
    pub(crate) fn provider_changes(&self) -> watch::Receiver<u64> {
        self.quotas.changes()
    }

    /// One download limit for playback and all provider tests, including detached pools.
    pub(crate) const fn bandwidth(&self) -> &Arc<Bandwidth> {
        &self.bandwidth
    }

    pub fn quotas(&self) -> &Quotas {
        &self.quotas
    }

    pub fn mount_dir(&self) -> &str {
        &self.mount_dir
    }

    /// The disk cache folder when none is saved.
    pub fn default_cache_dir(&self) -> &str {
        &self.default_cache_dir
    }

    /// Whether this process serves the built-in FUSE mount; not whether it is mounted.
    pub const fn fuse_enabled(&self) -> bool {
        fuse_enabled(self.fuse)
    }

    /// Checks that STRM files can be written in `dir`.
    pub async fn probe_strm_dir(&self, dir: &str) -> Result<(), String> {
        self.handoff.probe(dir).await
    }
}

const fn fuse_enabled(setting: bool) -> bool {
    setting && cfg!(target_os = "linux")
}

/// Why the built-in mount is not served.
const fn fuse_off_reason(setting: bool) -> &'static str {
    if setting {
        "FUSE mounts need Linux; use WebDAV"
    } else {
        "turned off in Settings → Mount"
    }
}

fn read_ahead(performance: &config::Performance) -> ReadAhead {
    if let Some(mb) = performance.read_ahead_mb {
        return ReadAhead::Fixed(u64::from(mb) * MB);
    }
    let bytes = u64::from(performance.preset.tuning().read_ahead_mb) * MB;
    match performance.preset {
        config::Preset::LowResources => ReadAhead::Fixed(bytes),
        config::Preset::Balanced | config::Preset::MaxPlayback => ReadAhead::Adaptive(bytes),
    }
}

/// [`config::Performance::effective`], with the disk cache in `default_cache_dir` unless a
/// folder is saved.
pub(crate) fn effective_tuning(
    performance: &config::Performance,
    default_cache_dir: &str,
) -> Tuning {
    let mut tuning = performance.effective();
    if performance.disk_cache_dir.is_none() {
        default_cache_dir.clone_into(&mut tuning.disk_cache_dir);
    }
    tuning
}

pub(crate) fn cache_config(tuning: &Tuning) -> CacheConfig {
    CacheConfig {
        memory_enabled: tuning.memory_cache_enabled,
        memory_bytes: u64::from(tuning.memory_cache_mb) * MB,
        disk: tuning.disk_cache_enabled.then(|| DiskConfig {
            dir: tuning.disk_cache_dir.clone().into(),
            max_bytes: u64::from(tuning.disk_cache_gb) * 1000 * MB,
            max_age: Duration::from_secs(u64::from(tuning.disk_cache_max_age_hours) * 3600),
        }),
    }
}

pub(crate) fn access(settings: &Settings) -> Access {
    let webdav = &settings.webdav;
    Access {
        auth: DavAuth::Basic {
            user: webdav.user.clone(),
            password: webdav.password.0.clone(),
        },
        download_key: Some(webdav.download_key.0.clone()),
        link_key: Some(settings.auth.session_key.0.clone()).filter(|k| !k.is_empty()),
        strm_key: Some(settings.imports.strm_key.0.clone()).filter(|k| !k.is_empty()),
        previous_strm: Vec::new(),
        legacy_strm: None,
        altmount_strm: None,
        trusted_proxies: settings
            .network
            .trusted_proxies
            .iter()
            .filter_map(|p| infinidysk_webdav::parse_proxy(p))
            .collect(),
    }
}

/// Bytes per second.
pub(crate) fn download_limit(settings: &Settings) -> Option<u64> {
    settings
        .network
        .download_limit_mb_per_s
        .map(|mb| u64::from(mb) * MB)
}

/// Builds the shared route for provider connections, direct when the proxy is disabled.
pub(crate) fn provider_proxy(
    proxy: &config::ProviderProxy,
) -> Result<ProviderRoute, infinidysk_nntp::Error> {
    let Some(proxy) = proxy.route() else {
        return Ok(ProviderRoute::default());
    };
    let credentials = (!proxy.username.is_empty()).then(|| Credentials {
        username: proxy.username.clone(),
        password: proxy.password.0.clone(),
    });
    let proxy = Proxy::new(proxy.host.clone(), proxy.port, credentials)?;
    Ok(ProviderRoute::new(Some(Arc::new(proxy))))
}

/// Whether nothing can be played. A debrid account is a source of its own, so an install
/// with one is complete without Usenet.
fn without_source(settings: &Settings) -> bool {
    !settings.providers.iter().any(|p| p.enabled)
        && !settings.debrid.accounts.iter().any(|a| a.enabled)
}

fn warn_without_source(settings: &Settings) {
    if without_source(settings) {
        warn!(
            reason = "no Usenet provider is enabled",
            "imports and playback stay unavailable until a provider is added"
        );
    }
}

pub(crate) fn providers(
    providers: &[config::Provider],
    proxy: &ProviderRoute,
    quotas: &Quotas,
    bandwidth: &Arc<Bandwidth>,
) -> anyhow::Result<Vec<Provider>> {
    let enabled: Vec<_> = providers.iter().filter(|p| p.enabled).collect();
    let primary = enabled.iter().map(|p| p.priority).min();
    let weight_large = infinidysk_core::experiment("weight-large");
    enabled
        .into_iter()
        .map(|p| {
            let config = PoolConfig {
                max_connections: p.max_connections.into(),
                pipeline_depth: pipeline_depth(p),
                idle_timeout: IDLE_TIMEOUT,
                min_connections: if Some(p.priority) == primary {
                    WARM_FLOOR.min(p.max_connections.into())
                } else {
                    0
                },
            };
            Ok(Provider {
                pool: Pool::with_own_downloads(
                    endpoint(p, proxy)?
                        .with_usage(quotas.usage(p.id))
                        .with_bandwidth(Arc::clone(bandwidth)),
                    config,
                )?
                .with_weight_large(weight_large),
                key: p.id.to_string(),
                name: if p.name.is_empty() {
                    p.hostname.clone()
                } else {
                    p.name.clone()
                },
                priority: p.priority,
                backbone: p.backbone.clone(),
            })
        })
        .collect::<Result<Vec<_>, infinidysk_nntp::Error>>()
        .context("configuring Usenet providers")
}

/// BODY requests in flight per connection; a `pipe<N>` experiment overrides it.
pub(crate) fn pipeline_depth(p: &config::Provider) -> usize {
    infinidysk_core::experiments()
        .iter()
        .find_map(|e| e.strip_prefix("pipe")?.parse().ok())
        .unwrap_or_else(|| p.pipeline_depth.into())
}

/// How to reach and log in to `p`, through `proxy` when set.
pub(crate) fn endpoint(
    p: &config::Provider,
    proxy: &ProviderRoute,
) -> Result<Endpoint, infinidysk_nntp::Error> {
    let credentials = (!p.username.is_empty()).then(|| Credentials {
        username: p.username.clone(),
        password: p.password.0.clone(),
    });
    let tls = if p.tls {
        TlsMode::Verified
    } else {
        TlsMode::Plain
    };
    Ok(Endpoint::new(
        p.hostname.clone(),
        p.port,
        tls,
        credentials,
        PROVIDER_TIMEOUT,
    )?
    .with_route(proxy.clone()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn either_source_alone_makes_an_install_complete() {
        let mut settings = Settings::default();
        assert!(without_source(&settings));
        settings.debrid.accounts = serde_json::from_value(serde_json::json!([
            {"name": "main", "service": "torbox", "token": "placeholder-token"}
        ]))
        .unwrap();
        assert!(!without_source(&settings));
        settings.debrid.accounts[0].enabled = false;
        assert!(without_source(&settings));
        settings.providers = vec![config::Provider::default()];
        settings.providers[0].enabled = true;
        assert!(!without_source(&settings));
    }

    #[test]
    fn adaptive_read_ahead_respects_explicit_limits_and_low_resources() {
        let mut performance = config::Performance::default();
        assert_eq!(read_ahead(&performance), ReadAhead::Adaptive(60 * MB));
        performance.read_ahead_mb = Some(60);
        assert_eq!(read_ahead(&performance), ReadAhead::Fixed(60 * MB));
        performance.read_ahead_mb = None;
        performance.preset = config::Preset::LowResources;
        assert_eq!(read_ahead(&performance), ReadAhead::Fixed(20 * MB));
        performance.preset = config::Preset::MaxPlayback;
        assert_eq!(read_ahead(&performance), ReadAhead::Adaptive(150 * MB));
    }

    const PG: &str = "postgres://u:p@127.0.0.1:1/x";

    #[tokio::test]
    async fn import_and_health_samples_are_routed_independently() {
        let path =
            std::env::temp_dir().join(format!("infinidysk-samples-{}.sqlite", ItemId::new()));
        let db = Db::connect(&format!("sqlite:{}", path.display()))
            .await
            .expect("connect");
        let queue = Queue::new(db.clone(), Arc::new(Client::new([])));

        for (health_percent, import_percent, verify) in [(5, 100, false), (100, 5, true)] {
            let settings = Settings {
                queue: config::Queue {
                    verify_article_offsets: verify,
                    ..config::Queue::default()
                },
                health: config::Health {
                    check_percent: health_percent,
                    import_check_percent: import_percent,
                    ..config::Health::default()
                },
                ..Settings::default()
            };
            set_rules(&queue, &settings);
            queue.update_rules(|rules| {
                assert_eq!(rules.check_percent, import_percent);
                assert_eq!(rules.verify_article_offsets, verify);
            });
            assert_eq!(
                health_settings(&settings.health).sample_percent,
                health_percent
            );
        }

        drop(queue);
        db.close().await;
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
    }

    #[tokio::test]
    async fn provider_edits_count_a_generation_and_only_real_edits_replace_pools() {
        let corpus = infinidysk_testkit::Corpus::generate(1025, 1, 100_000);
        let server = infinidysk_testkit::LoopbackServer::start(corpus.articles.clone())
            .await
            .expect("the loopback server starts");
        let db = Db::connect("sqlite::memory:").await.expect("connect");
        let quotas = Quotas::load(db).await.expect("load");
        let bandwidth = Arc::new(Bandwidth::new(None));
        let id = uuid::Uuid::now_v7();
        let mut settings = Settings {
            providers: vec![config::Provider {
                id,
                hostname: "127.0.0.1".to_owned(),
                port: server.addr().port(),
                tls: false,
                username: "user".to_owned(),
                password: config::Secret("pass".to_owned()),
                max_connections: 2,
                pipeline_depth: 1,
                enabled: true,
                ..config::Provider::default()
            }],
            ..Settings::default()
        };
        quotas.configure(&settings.providers);
        let client = Client::new(
            providers(
                &settings.providers,
                &ProviderRoute::default(),
                &quotas,
                &bandwidth,
            )
            .expect("loopback providers"),
        );
        let mut applied = Applied {
            providers: settings.providers.clone(),
            route: None,
            proxy: ProviderRoute::default(),
            limit: None,
            performance: settings.performance.clone(),
        };
        let mut apply = |settings: &Settings| {
            applied
                .apply(settings, &client, &quotas, &bandwidth)
                .expect("applies")
        };
        let changes = quotas.changes();
        let start = *changes.borrow();
        client.warm().await;
        let logins = server.logins();
        assert!(logins > 0, "the warm floor logged in");

        // Downloading, the same settings again and an unrelated edit count nothing.
        client
            .body(
                &corpus.articles[0].message_id,
                infinidysk_nntp::Workload::Stream,
                None,
            )
            .await
            .expect("the article downloads");
        assert!(quotas.usage(id).used() > 0);
        assert!(!apply(&settings));
        settings.webdav.user = "someone-else".to_owned();
        assert!(!apply(&settings));
        assert_eq!(*changes.borrow(), start);

        // Quota and download limit edits count, and keep the warm pool.
        settings.providers[0].quota = Some(config::Quota {
            gb: 1,
            period: config::QuotaPeriod::Block,
            reset_day: 1,
        });
        assert!(!apply(&settings));
        assert_eq!(quotas.usage(id).cap(), Some(1_000_000_000));
        assert_eq!(*changes.borrow(), start + 1);
        settings.network.download_limit_mb_per_s = Some(50);
        assert!(!apply(&settings));
        assert_eq!(*changes.borrow(), start + 2);
        assert!(!apply(&settings));
        assert_eq!(*changes.borrow(), start + 2);
        client.warm().await;
        assert_eq!(server.logins(), logins, "the same pool stays warm");

        // A real provider edit replaces the pool, which logs in anew.
        settings.providers[0].max_connections = 3;
        assert!(apply(&settings));
        assert_eq!(*changes.borrow(), start + 3);
        client.warm().await;
        assert!(server.logins() > logins, "the new pool logs in");

        // A proxy turned on and off again leaves a newer generation than before either.
        let before = *changes.borrow();
        settings.network.provider_proxy = config::ProviderProxy {
            enabled: true,
            host: "127.0.0.1".to_owned(),
            port: 9,
            ..config::ProviderProxy::default()
        };
        assert!(apply(&settings));
        settings.network.provider_proxy.enabled = false;
        assert!(apply(&settings));
        assert_eq!(*changes.borrow(), before + 2);
    }

    #[test]
    fn the_base_folder_follows_the_setting_then_the_sqlite_file() {
        let setting = Some(Path::new("/srv/infinidysk"));
        assert_eq!(
            base_dir(None, "sqlite:/config/infinidysk.sqlite"),
            Path::new("/config")
        );
        assert_eq!(
            base_dir(None, "sqlite:/data/infinidysk.sqlite"),
            Path::new("/data")
        );
        assert_eq!(base_dir(None, PG), Path::new("/config"));
        assert_eq!(base_dir(setting, PG), Path::new("/srv/infinidysk"));
        assert_eq!(
            base_dir(setting, "sqlite:/data/infinidysk.sqlite"),
            Path::new("/srv/infinidysk")
        );
    }

    #[test]
    fn the_setting_must_be_an_absolute_path() {
        assert!(config_dir_setting(None).expect("unset").is_none());
        assert_eq!(
            config_dir_setting(Some("/srv/infinidysk")).expect("absolute"),
            Some(PathBuf::from("/srv/infinidysk"))
        );
        for value in ["", "config", "./config"] {
            let error = config_dir_setting(Some(value)).expect_err(value);
            assert!(
                error.to_string().contains("INFINIDYSK_CONFIG_DIR"),
                "{error:#}"
            );
        }
    }

    #[test]
    fn prepare_creates_the_folder_and_leaves_nothing_behind() {
        let root = std::env::temp_dir().join(format!("infinidysk-home-{}", ItemId::new()));
        let dir = root.join("data");
        prepare(&dir).expect("prepared");
        assert_eq!(std::fs::read_dir(&dir).expect("created").count(), 0);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_saved_disk_cache_folder_wins_over_the_config_folder() {
        let saved = config::Performance {
            disk_cache_dir: Some("/fast/cache".to_owned()),
            ..config::Performance::default()
        };
        assert_eq!(
            effective_tuning(&saved, "/srv/infinidysk/cache").disk_cache_dir,
            "/fast/cache"
        );
        assert_eq!(
            effective_tuning(&config::Performance::default(), "/srv/infinidysk/cache")
                .disk_cache_dir,
            "/srv/infinidysk/cache"
        );
    }
}
