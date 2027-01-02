//! Settings: defaults, overlaid by values stored in the database, overlaid by
//! `INFINIDYSK__<SECTION>__<KEY>` environment variables. The environment layer is
//! authoritative and never written back; only differences from the defaults are stored.

use std::borrow::Cow;
use std::collections::HashSet;
use std::fmt;
use std::fmt::Write as _;
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};

use infinidysk_db::Db;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use utoipa::ToSchema;
use uuid::Uuid;

mod arr;
mod auth;
mod debrid;
mod experiments;
mod health;
mod imports;
mod maintenance;
mod metrics;
mod mount;
mod network;
mod notifications;
mod par2_bucket;
mod performance;
mod providers;
mod queue;
mod rclone_rc;
mod sab;
mod update;
mod webdav;

pub use self::arr::{ArrInstance, ArrOptions, ArrProfile};
pub use self::auth::{Auth, AuthMode, Oidc};
pub use self::debrid::{Debrid, DebridAccount, DebridService, TorrentClient, Torrents};
pub(crate) use self::debrid::{MAX_CLIENTS as MAX_TORRENT_CLIENTS, check_token};
pub(crate) use self::experiments::promoted_experiment;
pub use self::experiments::{EXPERIMENTS, Experiment};
use self::experiments::{known_experiments, move_opt_ins};
pub use self::health::{Health, UnownedAction};
pub use self::imports::{ImportStrategy, Imports, LibraryDir};
pub use self::maintenance::{
    BACKUP_KEEP, BackupSettings, Maintenance, MaintenanceJob, MaintenanceWindow, UNREAD_DAYS,
};
pub use self::metrics::Metrics;
pub use self::mount::Mount;
use self::network::PROXY_DEFAULT_PORT;
pub use self::network::{Network, ProviderProxy};
pub use self::notifications::{NotificationDestination, NotificationEvent};
pub(crate) use self::par2_bucket::Destination;
pub use self::par2_bucket::Par2Bucket;
use self::par2_bucket::{
    DESTINATION as BUCKET_DESTINATION, KEY_ID as BUCKET_KEY_ID, SECRET as BUCKET_SECRET,
};
pub use self::performance::{Performance, Preset, Tuning};
use self::providers::first_day;
pub use self::providers::{Provider, Quota, QuotaPeriod};
pub use self::queue::{NzbUserAgent, Queue};
pub use self::rclone_rc::RcloneRc;
pub use self::sab::Sab;
pub use self::update::UpdateSettings;
pub use self::webdav::WebDav;

/// What every non-empty secret looks like outside the process. Saving it back keeps the
/// stored secret.
pub const MASK: &str = "********";
const ENV_PREFIX: &str = "INFINIDYSK__";
/// The disk cache folder when none is saved, for callers that know no config folder.
pub const DEFAULT_CACHE_DIR: &str = "/config/cache";

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("config storage failed")]
    Db(#[from] infinidysk_db::Error),
    #[error("config is malformed")]
    Json(#[from] serde_json::Error),
    #[error("{message}")]
    Invalid {
        /// The dotted setting path, like `mount.dir` or `notification_destinations.2.name`.
        path: Cow<'static, str>,
        message: String,
    },
    #[error("{0} is set by an environment variable and cannot be changed here")]
    Locked(String),
    /// Deployment or request input that cannot be used. `reason` is fixed text, so no
    /// input value reaches the message.
    #[error("{path}: {reason}")]
    Input {
        /// The variable as it was set, or the dotted setting path like `providers[0].id`.
        path: String,
        reason: &'static str,
    },
}

impl Error {
    /// The dotted setting path the error is about.
    #[must_use]
    pub fn path(&self) -> Option<&str> {
        match self {
            Self::Invalid { path, .. } => Some(path.as_ref()),
            Self::Locked(path) | Self::Input { path, .. } => Some(path),
            Self::Db(_) | Self::Json(_) => None,
        }
    }
}

fn invalid(path: impl Into<Cow<'static, str>>, message: String) -> Error {
    Error::Invalid {
        path: path.into(),
        message,
    }
}

const CHECK_PERCENT: RangeInclusive<u8> = 5..=100;
const QUEUE_CONCURRENCY: RangeInclusive<u8> = 1..=10;
const HISTORY_RETENTION_DAYS: RangeInclusive<u32> = 1..=3650;
const NZB_RETENTION_DAYS: RangeInclusive<u32> = 0..=3650;
const READ_AHEAD_MB: RangeInclusive<u32> = 1..=1250;
const MEMORY_CACHE_MB: RangeInclusive<u32> = 16..=65_536;
const DISK_CACHE_GB: RangeInclusive<u32> = 1..=100_000;
const DISK_CACHE_MAX_AGE_HOURS: RangeInclusive<u32> = 1..=8760;
const READ_AHEAD_MEMORY_MB: RangeInclusive<u32> = 64..=65_536;
const FUSE_MAX_READAHEAD_KB: RangeInclusive<u32> = 128..=65_536;
const FUSE_MAX_BACKGROUND: RangeInclusive<u16> = 1..=1024;
const MAX_CONNECTIONS: RangeInclusive<u16> = 1..=u16::MAX;
const PIPELINE_DEPTH: RangeInclusive<u8> = 1..=16;
const PORT: RangeInclusive<u16> = 1..=u16::MAX;
const QUOTA_GB: RangeInclusive<u32> = 1..=u32::MAX;
const RESET_DAY: RangeInclusive<u8> = 1..=31;
/// Up to 100 Gbit/s.
const DOWNLOAD_LIMIT_MB_PER_S: RangeInclusive<u32> = 1..=12_500;

fn check<T: PartialOrd + fmt::Display + Copy>(
    path: &'static str,
    what: &str,
    value: T,
    range: &RangeInclusive<T>,
) -> Result<(), Error> {
    if range.contains(&value) {
        Ok(())
    } else {
        Err(invalid(
            path,
            format!("{what} must be {}-{}", range.start(), range.end()),
        ))
    }
}

fn reset<T: PartialOrd + fmt::Display>(
    field: &str,
    value: &mut T,
    range: &RangeInclusive<T>,
    default: T,
) {
    if !range.contains(value) {
        reset_warning(field, &*value, &default);
        *value = default;
    }
}

/// An override outside `range` falls back to the preset's value.
fn reset_override<T: PartialOrd + fmt::Display + Copy>(
    field: &str,
    value: &mut Option<T>,
    range: &RangeInclusive<T>,
    preset: T,
) {
    if let Some(v) = *value
        && !range.contains(&v)
    {
        reset_warning(field, &v, &preset);
        *value = None;
    }
}

fn reset_warning(field: &str, value: &dyn fmt::Display, default: &dyn fmt::Display) {
    tracing::warn!(
        field,
        %value,
        %default,
        "stored setting is out of range; using the default"
    );
}

/// A password or key. `Debug` never prints it.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(transparent)]
pub struct Secret(pub String);

impl Secret {
    fn masked(&self) -> Self {
        if self.0.is_empty() {
            Self::default()
        } else {
            Self(MASK.to_owned())
        }
    }

    pub(crate) fn restore(&mut self, current: &Self) {
        if self.0 == MASK {
            self.0.clone_from(&current.0);
        }
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&self.masked().0, f)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(default)]
pub struct Settings {
    pub sab: Sab,
    pub auth: Auth,
    pub webdav: WebDav,
    pub rclone_rc: RcloneRc,
    pub mount: Mount,
    pub performance: Performance,
    pub providers: Vec<Provider>,
    pub arr_instances: Vec<ArrInstance>,
    /// At most 32 destinations. Each enabled subscription has its own delivery queue.
    pub notification_destinations: Vec<NotificationDestination>,
    pub arr: ArrOptions,
    pub health: Health,
    pub queue: Queue,
    pub imports: Imports,
    pub metrics: Metrics,
    pub network: Network,
    pub maintenance: Maintenance,
    pub update: UpdateSettings,
    /// S3-compatible storage for PAR2 repairs and recovery data.
    pub par2_bucket: Par2Bucket,
    pub debrid: Debrid,
    pub torrents: Torrents,
    /// Experiments switched on, by name; they apply after a restart.
    #[serde(deserialize_with = "known_experiments")]
    pub experiments: Vec<String>,
}

impl Settings {
    /// The folder finished downloads are handed off in, as the Arrs see it; no slash at the
    /// end.
    #[must_use]
    pub fn completed_dir(&self) -> String {
        match self.imports.strategy {
            ImportStrategy::Symlinks => {
                format!(
                    "{}/completed-symlinks",
                    self.mount.dir.trim_end_matches('/')
                )
            }
            ImportStrategy::Strm => self.imports.strm_dir.trim_end_matches('/').to_owned(),
        }
    }

    /// A copy safe to return from the API or log: every non-empty secret is [`MASK`].
    #[must_use]
    pub fn masked(&self) -> Self {
        let mut out = self.clone();
        out.sab.unread_api_key = out.sab.unread_api_key.masked();
        out.sab.api_key = out.sab.api_key.masked();
        out.auth.api_key = out.auth.api_key.masked();
        out.auth.session_key = out.auth.session_key.masked();
        out.auth.oidc.client_secret = out.auth.oidc.client_secret.masked();
        out.webdav.password = out.webdav.password.masked();
        out.webdav.download_key = out.webdav.download_key.masked();
        out.rclone_rc.password = out.rclone_rc.password.masked();
        out.network.provider_proxy.password = out.network.provider_proxy.password.masked();
        out.imports.strm_key = out.imports.strm_key.masked();
        out.par2_bucket.mask();
        out.debrid.mask();
        out.torrents.mask();
        for p in &mut out.providers {
            p.password = p.password.masked();
        }
        for d in &mut out.notification_destinations {
            d.mask();
        }
        for a in &mut out.arr_instances {
            a.api_key = a.api_key.masked();
        }
        out
    }

    /// Replaces [`MASK`] placeholders with the secrets in `current`. `owned_clients`: a
    /// variable defines the torrent clients.
    fn restore_secrets(&mut self, current: &Self, owned_clients: bool) -> Result<(), Error> {
        for (i, d) in self.notification_destinations.iter_mut().enumerate() {
            d.restore_at(current, Some(i))?;
        }
        self.sab.unread_api_key.restore(&current.sab.unread_api_key);
        self.sab.api_key.restore(&current.sab.api_key);
        self.auth.api_key.restore(&current.auth.api_key);
        self.auth.session_key.restore(&current.auth.session_key);
        self.auth
            .oidc
            .client_secret
            .restore(&current.auth.oidc.client_secret);
        self.webdav.password.restore(&current.webdav.password);
        self.webdav
            .download_key
            .restore(&current.webdav.download_key);
        self.rclone_rc.password.restore(&current.rclone_rc.password);
        self.network
            .provider_proxy
            .password
            .restore(&current.network.provider_proxy.password);
        self.imports.strm_key.restore(&current.imports.strm_key);
        self.par2_bucket.restore(&current.par2_bucket);
        for p in &mut self.providers {
            if let Some(c) = current.providers.iter().find(|c| c.id == p.id) {
                p.password.restore(&c.password);
            }
        }
        for a in &mut self.arr_instances {
            if let Some(c) = current.arr_instances.iter().find(|c| c.id == a.id) {
                a.check_edit(c)?;
                a.api_key.restore(&c.api_key);
            }
        }
        self.debrid.restore(&current.debrid)?;
        self.torrents
            .follow(&current.torrents, &self.debrid.accounts, owned_clients)
    }

    /// On load: resets out-of-range numbers and a blank manual category to their defaults,
    /// so a value an older build or a hand edit stored does not stop startup.
    fn reset_invalid(&mut self) {
        let d = Self::default();
        reset(
            "health.check_percent",
            &mut self.health.check_percent,
            &CHECK_PERCENT,
            d.health.check_percent,
        );
        reset(
            "health.import_check_percent",
            &mut self.health.import_check_percent,
            &CHECK_PERCENT,
            d.health.import_check_percent,
        );
        reset(
            "queue.concurrency",
            &mut self.queue.concurrency,
            &QUEUE_CONCURRENCY,
            d.queue.concurrency,
        );
        if let Some(days) = &mut self.queue.history_retention_days {
            reset(
                "queue.history_retention_days",
                days,
                &HISTORY_RETENTION_DAYS,
                Queue::HISTORY_DAYS,
            );
        }
        reset(
            "queue.nzb_retention_days",
            &mut self.queue.nzb_retention_days,
            &NZB_RETENTION_DAYS,
            d.queue.nzb_retention_days,
        );
        if self.sab.manual_category.trim().is_empty() {
            reset_warning(
                "sab.manual_category",
                &format!("{:?}", self.sab.manual_category),
                &d.sab.manual_category,
            );
            self.sab.manual_category = d.sab.manual_category;
        }
        if self.maintenance.window.minutes().is_none() {
            let w = &self.maintenance.window;
            reset_warning(
                "maintenance.window",
                &format!("{}-{}", w.start, w.end),
                &format!(
                    "{}-{}",
                    d.maintenance.window.start, d.maintenance.window.end
                ),
            );
            self.maintenance.window = d.maintenance.window;
        }
        if self.maintenance.insufficient_budget() {
            reset_warning(
                "maintenance.recovery_download_mb",
                &self.maintenance.recovery_download_mb,
                &0,
            );
            self.maintenance.recovery_download_mb = 0;
        }
        reset(
            "maintenance.backup.keep",
            &mut self.maintenance.backup.keep,
            &BACKUP_KEEP,
            d.maintenance.backup.keep,
        );
        reset(
            "maintenance.unread_days",
            &mut self.maintenance.unread_days,
            &UNREAD_DAYS,
            d.maintenance.unread_days,
        );
        self.performance.reset_invalid();
        if let Some(limit) = self.network.download_limit_mb_per_s
            && !DOWNLOAD_LIMIT_MB_PER_S.contains(&limit)
        {
            reset_warning("network.download_limit_mb_per_s", &limit, &"no limit");
            self.network.download_limit_mb_per_s = None;
        }
        let pd = Provider::default();
        for (i, p) in self.providers.iter_mut().enumerate() {
            let f = format!("providers[{i}].");
            reset(
                &format!("{f}max_connections"),
                &mut p.max_connections,
                &MAX_CONNECTIONS,
                pd.max_connections,
            );
            reset(
                &format!("{f}pipeline_depth"),
                &mut p.pipeline_depth,
                &PIPELINE_DEPTH,
                pd.pipeline_depth,
            );
            reset(&format!("{f}port"), &mut p.port, &PORT, pd.port);
            if let Some(q) = p.quota
                && !QUOTA_GB.contains(&q.gb)
            {
                reset_warning(&format!("{f}quota.gb"), &q.gb, &"no quota");
                p.quota = None;
            }
            if let Some(q) = &mut p.quota {
                reset(
                    &format!("{f}quota.reset_day"),
                    &mut q.reset_day,
                    &RESET_DAY,
                    first_day(),
                );
            }
        }
    }

    /// Checks every field and fills the provider fields that come from the catalog.
    pub fn validate(&mut self) -> Result<(), Error> {
        self.validate_in(DEFAULT_CACHE_DIR)
    }

    /// [`Self::validate`], with the disk cache in `default_cache_dir` when none is saved.
    pub(crate) fn validate_in(&mut self, default_cache_dir: &str) -> Result<(), Error> {
        self.check_values()?;
        for holy in self
            .arr_instances
            .iter()
            .filter(|a| a.enabled && a.profile == ArrProfile::HolyArrs)
        {
            if self.imports.strategy != ImportStrategy::Symlinks
                || self.imports.library_dirs.is_empty()
            {
                return Err(invalid(
                    "arr_instances",
                    "HolyArrs requires symlink imports and a mapped library folder".into(),
                ));
            }
            if self
                .arr_instances
                .iter()
                .any(|a| a.enabled && a.id != holy.id && a.same_endpoint(holy))
            {
                return Err(invalid(
                    "arr_instances",
                    "Only one enabled entry can use each HolyArrs endpoint".into(),
                ));
            }
        }
        // A mount over the config folder would hide its files once it mounts.
        if let Some(config_dir) = std::path::Path::new(default_cache_dir).parent()
            && config_dir.starts_with(&self.mount.dir)
        {
            return Err(invalid(
                "mount.dir",
                format!(
                    "Mount dir must not contain the config folder {}",
                    config_dir.display()
                ),
            ));
        }
        self.rclone_rc.validate()?;
        self.network.provider_proxy.validate()?;
        self.par2_bucket.validate()?;
        self.performance
            .validate(&self.mount.dir, default_cache_dir)?;
        if self.maintenance.window.minutes().is_none() {
            return Err(invalid(
                "maintenance.window",
                "The window needs a start and a different end, each HH:MM".to_owned(),
            ));
        }
        let backup_dir = &self.maintenance.backup.dir;
        if !backup_dir.is_empty() && std::path::Path::new(backup_dir).starts_with(&self.mount.dir) {
            return Err(invalid(
                "maintenance.backup.dir",
                "Backup folder must be outside the mount".to_owned(),
            ));
        }
        let inside = |a: &str, b: &str| std::path::Path::new(a).starts_with(b);
        // The mount and the STRM directory may sit inside a library folder (one `/data`
        // for everything); library walks skip them.
        for (i, dir) in self.imports.library_dirs.iter().enumerate() {
            let path = dir.path.as_str();
            let clash = [
                (self.mount.dir.as_str(), "is inside the mount"),
                (
                    self.imports.strm_dir.as_str(),
                    "is inside the completed STRM directory",
                ),
            ]
            .into_iter()
            .find(|(other, _)| inside(path, other))
            .map(|(_, what)| what)
            .or_else(|| {
                self.imports
                    .library_dirs
                    .iter()
                    .enumerate()
                    .any(|(j, o)| i != j && (inside(path, &o.path) || inside(&o.path, path)))
                    .then_some("overlaps another library folder")
            });
            if let Some(what) = clash {
                return Err(invalid(
                    "imports.library_dirs",
                    format!("Library folder {} {what}", i + 1),
                ));
            }
        }
        self.torrents.validate(&self.debrid.accounts)?;
        self.auth.oidc.check_required()?;
        if self.imports.strategy == ImportStrategy::Strm && self.network.public_url.is_empty() {
            return Err(invalid(
                "imports.strategy",
                "STRM files need a public URL, the address media servers play them from".to_owned(),
            ));
        }
        Ok(())
    }

    /// Checks and normalizes each setting that is valid or not on its own, whatever the
    /// other settings hold: ranges, single paths and addresses, and the provider and Arr
    /// lists. A variable that fails here fails with any saved settings, so startup runs
    /// this before a pending restore moves files (see [`check_supplied`]).
    pub(crate) fn check_values(&mut self) -> Result<(), Error> {
        self.performance.check_ranges()?;
        self.auth.oidc.check_values()?;
        self.rclone_rc.check_values()?;
        self.network.provider_proxy.check_values()?;
        self.par2_bucket.check_values()?;
        if let Some(dir) = &self.performance.disk_cache_dir
            && !std::path::Path::new(dir).is_absolute()
        {
            return Err(invalid(
                "performance.disk_cache_dir",
                "Disk cache dir must be an absolute path".to_owned(),
            ));
        }
        if !self.mount.dir.starts_with('/') {
            return Err(invalid(
                "mount.dir",
                "Mount dir must be an absolute path".to_owned(),
            ));
        }
        if self.webdav.user.trim().is_empty() {
            return Err(invalid(
                "webdav.user",
                "WebDAV user must not be empty".to_owned(),
            ));
        }
        if self.sab.manual_category.trim().is_empty() {
            return Err(invalid(
                "sab.manual_category",
                "Default category must not be empty".to_owned(),
            ));
        }
        // The SAB API would treat the shared key as the regular one and record no consent.
        if !self.sab.unread_api_key.0.is_empty() && self.sab.unread_api_key == self.sab.api_key {
            return Err(invalid(
                "sab.unread_api_key",
                "Unread cleanup key must differ from the API key".to_owned(),
            ));
        }
        check(
            "health.check_percent",
            "Check percent",
            self.health.check_percent,
            &CHECK_PERCENT,
        )?;
        check(
            "health.import_check_percent",
            "Import check percent",
            self.health.import_check_percent,
            &CHECK_PERCENT,
        )?;
        check(
            "queue.concurrency",
            "Concurrency",
            self.queue.concurrency,
            &QUEUE_CONCURRENCY,
        )?;
        if let Some(days) = self.queue.history_retention_days {
            check(
                "queue.history_retention_days",
                "Completed download history days",
                days,
                &HISTORY_RETENTION_DAYS,
            )?;
        }
        check(
            "queue.nzb_retention_days",
            "NZB retention days",
            self.queue.nzb_retention_days,
            &NZB_RETENTION_DAYS,
        )?;
        self.queue.extra_blocklist = self
            .queue
            .extra_blocklist
            .iter()
            .map(|g| g.trim().to_owned())
            .filter(|g| !g.is_empty())
            .collect();
        self.maintenance.scheduled.sort_unstable();
        self.maintenance.scheduled.dedup();
        if self.maintenance.insufficient_budget() {
            return Err(invalid(
                "maintenance.recovery_download_mb",
                format!(
                    "Set a budget of at least {} MB or use 0 to turn off downloads.",
                    maintenance::MIN_RECOVERY_MB
                ),
            ));
        }
        check(
            "maintenance.backup.keep",
            "Copies to keep",
            self.maintenance.backup.keep,
            &BACKUP_KEEP,
        )?;
        let backup_dir = self.maintenance.backup.dir.trim();
        if !backup_dir.is_empty() && !backup_dir.starts_with('/') {
            return Err(invalid(
                "maintenance.backup.dir",
                "Backup folder must be an absolute path".to_owned(),
            ));
        }
        self.maintenance.backup.dir = backup_dir.to_owned();
        check(
            "maintenance.unread_days",
            "Unread for (days)",
            self.maintenance.unread_days,
            &UNREAD_DAYS,
        )?;
        // Each entry is one literal folder name: checked before duplicates go, never split.
        for (index, name) in self.maintenance.unread_categories.iter_mut().enumerate() {
            let trimmed = name.trim();
            if trimmed.is_empty() {
                return Err(invalid(
                    "maintenance.unread_categories",
                    format!("Category {} must not be empty", index + 1),
                ));
            }
            *name = trimmed.to_owned();
        }
        let mut seen = std::collections::HashSet::new();
        self.maintenance
            .unread_categories
            .retain(|name| seen.insert(name.to_lowercase()));
        let strm_dir = self.imports.strm_dir.trim();
        if !strm_dir.starts_with('/') {
            return Err(invalid(
                "imports.strm_dir",
                "STRM directory must be an absolute path".to_owned(),
            ));
        }
        self.imports.strm_dir = strm_dir.to_owned();
        self.imports
            .library_dirs
            .retain(|d| !d.path.trim().is_empty());
        for (i, dir) in self.imports.library_dirs.iter_mut().enumerate() {
            for path in [&mut dir.path, &mut dir.arr_path] {
                let trimmed = path.trim();
                if !trimmed.is_empty() && !trimmed.starts_with('/') {
                    return Err(invalid(
                        "imports.library_dirs",
                        format!("Library folder {} must be an absolute path", i + 1),
                    ));
                }
                *path = if trimmed == "/" {
                    trimmed.to_owned()
                } else {
                    trimmed.trim_end_matches('/').to_owned()
                };
            }
        }
        self.network
            .trusted_proxies
            .retain(|p| !p.trim().is_empty());
        for (i, proxy) in self.network.trusted_proxies.iter_mut().enumerate() {
            if infinidysk_webdav::parse_proxy(proxy).is_none() {
                return Err(invalid(
                    "network.trusted_proxies",
                    format!("Trusted proxy {} is not an IP address or CIDR range", i + 1),
                ));
            }
            *proxy = proxy.trim().to_owned();
        }
        let url = self.network.public_url.trim().trim_end_matches('/');
        let host = url
            .strip_prefix("https://")
            .or_else(|| url.strip_prefix("http://"));
        if !url.is_empty()
            && host.is_none_or(|h| {
                h.is_empty()
                    || h.starts_with('/')
                    || h.contains(|c: char| c.is_whitespace() || c == '?' || c == '#')
            })
        {
            return Err(invalid(
                "network.public_url",
                "Public URL must be an http:// or https:// address without a query".to_owned(),
            ));
        }
        self.network.public_url = url.to_owned();
        if let Some(limit) = self.network.download_limit_mb_per_s {
            check(
                "network.download_limit_mb_per_s",
                "Download limit MB/s",
                limit,
                &DOWNLOAD_LIMIT_MB_PER_S,
            )?;
        }
        let mut ids = HashSet::new();
        for (i, p) in self.providers.iter_mut().enumerate() {
            if !ids.insert(p.id) {
                return Err(invalid(
                    "providers",
                    format!("Duplicate provider id {}", p.id),
                ));
            }
            p.resolve(&Provider::label(i))?;
        }
        ids.clear();
        // Bound the number of workers and the work each observer does inline.
        if self.notification_destinations.len() > 32 {
            return Err(invalid(
                "notification_destinations",
                "Configure at most 32 notification destinations".into(),
            ));
        }
        for (i, d) in self.notification_destinations.iter().enumerate() {
            if !ids.insert(d.id) {
                return Err(invalid(
                    "notification_destinations",
                    "Duplicate destination id".into(),
                ));
            }
            d.validate_at(Some(i))?;
        }
        ids.clear();
        for (i, a) in self.arr_instances.iter().enumerate() {
            if !ids.insert(a.id) {
                return Err(invalid(
                    "arr_instances",
                    format!("Duplicate Arr instance id {}", a.id),
                ));
            }
            a.validate(&ArrInstance::label(i))?;
        }
        self.debrid.check_values()?;
        self.torrents.check_values()
    }
}

/// One setting an `INFINIDYSK__…` variable fixes.
#[derive(Clone)]
pub(crate) struct Override {
    path: Vec<String>,
    value: Value,
}

/// Whether any parsed environment override sets `target` or a parent object containing it.
pub(crate) fn overrides_path(overrides: &[Override], target: &[&str]) -> bool {
    overrides
        .iter()
        .any(|o| o.path.len() <= target.len() && o.path.iter().zip(target).all(|(a, b)| a == b))
}

/// Server secrets [`ConfigStore::generate_missing_secrets`] fills when empty.
const GENERATED: [[&str; 2]; 6] = [
    ["sab", "api_key"],
    ["auth", "api_key"],
    ["auth", "session_key"],
    ["webdav", "password"],
    ["webdav", "download_key"],
    ["imports", "strm_key"],
];

/// The variable that fixes the setting at a dotted `path`.
pub(crate) fn variable(path: &str) -> String {
    format!(
        "{ENV_PREFIX}{}",
        path.replace('.', "__").to_ascii_uppercase()
    )
}

fn input(path: impl Into<String>, reason: &'static str) -> Error {
    Error::Input {
        path: path.into(),
        reason,
    }
}

/// A variable that names a setting, before its value is decoded.
struct Named {
    name: String,
    path: Vec<String>,
    raw: String,
    /// `raw` is the path of a file that holds the value.
    file: bool,
}

/// The text of a startup input `name`, given directly or read from the file `name_FILE`
/// names. A file loses one terminal LF or CRLF; errors never show the file's content.
pub(crate) fn supplied_text(
    name: &str,
    direct: Option<String>,
    file: Option<String>,
) -> Result<Option<String>, Error> {
    let bad = |reason| input(name, reason);
    match (direct, file) {
        (Some(_), Some(_)) => Err(bad("set the variable or its _FILE, not both")),
        (direct, None) => Ok(direct),
        (None, Some(path)) => {
            if !std::path::Path::new(&path).is_absolute() {
                return Err(bad("_FILE needs an absolute path"));
            }
            let mut text = std::fs::read_to_string(path)
                .map_err(|_| bad("_FILE must be a readable UTF-8 file"))?;
            if text.ends_with('\n') {
                text.pop();
                if text.ends_with('\r') {
                    text.pop();
                }
            }
            Ok(Some(text))
        }
    }
}

/// The setting path `rest` (a name without [`ENV_PREFIX`]) names, and whether it is the
/// `_FILE` form. The exact name wins over the `_FILE` reading.
fn setting_path(defaults: &Value, rest: &str) -> Option<(Vec<String>, bool)> {
    let path =
        |rest: &str| -> Vec<String> { rest.split("__").map(str::to_ascii_lowercase).collect() };
    let exact = path(rest);
    if lookup(defaults, &exact).is_some() {
        return Some((exact, false));
    }
    let cut = rest.len().checked_sub("_FILE".len())?;
    let stem = rest
        .get(..cut)
        .filter(|_| rest[cut..].eq_ignore_ascii_case("_FILE"))?;
    let stem = path(stem);
    lookup(defaults, &stem).is_some().then_some((stem, true))
}

/// Parses the `INFINIDYSK__…` variables in `vars`. A name that is not a setting, two
/// names for one setting, a value of the wrong JSON kind or type, an unknown property,
/// and an empty generated key are errors. Ranges and other value rules are left to
/// [`Settings::validate`].
pub(crate) fn parse_overrides(
    vars: impl IntoIterator<Item = (String, String)>,
) -> Result<Vec<Override>, Error> {
    let defaults = serde_json::to_value(Settings::default())?;
    let mut named = Vec::new();
    let mut extra_experiments = String::new();
    for (name, raw) in vars {
        if name == "INFINIDYSK_EXPERIMENTS" {
            extra_experiments = raw;
            continue;
        }
        let Some(rest) = name.strip_prefix(ENV_PREFIX) else {
            continue;
        };
        let Some((path, file)) = setting_path(&defaults, rest) else {
            return Err(input(name, "not a setting"));
        };
        named.push(Named {
            name,
            path,
            raw,
            file,
        });
    }
    named.sort_by(|a, b| (&a.path, &a.name).cmp(&(&b.path, &b.name)));
    // Compares paths, never string prefixes: `auth` is not a prefix of `authors`.
    if let Some(pair) = named
        .windows(2)
        .find(|pair| pair[1].path.starts_with(&pair[0].path))
    {
        let reason = if pair[0].path == pair[1].path && pair[0].file != pair[1].file {
            "set the variable or its _FILE, not both"
        } else {
            "sets the same setting as another variable"
        };
        return Err(input(pair[1].name.clone(), reason));
    }

    let mut env = Vec::with_capacity(named.len());
    let mut tree = defaults.clone();
    for Named {
        name,
        path,
        raw,
        file,
    } in named
    {
        let raw = if file {
            supplied_text(&name, None, Some(raw))?.unwrap_or_default()
        } else {
            raw
        };
        let default = lookup(&defaults, &path).unwrap_or(&Value::Null);
        let mut value = decode_text(&name, &path, default, raw)?;
        for list in ENV_LISTS {
            let Some(below) = list.strip_prefix(path.join(".").as_str()) else {
                continue;
            };
            // The variable can hold the list itself or the object around it.
            let entries = if below.is_empty() {
                Some(&mut value)
            } else {
                below.strip_prefix('.').and_then(|key| value.get_mut(key))
            };
            if let Some(entries) = entries.and_then(Value::as_array_mut) {
                resolve_env_ids(list, entries)?;
            }
        }
        set(&mut tree, &path, value.clone());
        env.push(Override { path, value });
    }
    check_lists(&tree)?;
    reject_readarr(&tree)?;
    let settings = decode_settings(tree)?;
    let decoded = serde_json::to_value(&settings)?;
    for o in &env {
        let known = lookup(&decoded, &o.path).unwrap_or(&Value::Null);
        check_input(&o.path.join("."), &o.value, known)?;
    }
    if let Some(o) = env.iter().find(|o| o.path == ["experiments"]) {
        // Counted, not named: the entries are free text and could hold a secret.
        let names = o.value.as_array().into_iter().flatten();
        let dropped = names
            .filter_map(Value::as_str)
            .filter(|name| !promoted_experiment(name))
            .filter(|name| !EXPERIMENTS.iter().any(|e| e.name == *name))
            .count();
        if dropped > 0 {
            tracing::warn!(
                variable = "INFINIDYSK__EXPERIMENTS",
                dropped,
                "ignoring experiments this version does not have"
            );
        }
    }
    // A generated secret a variable owns is never generated: a new one on every start
    // would break clients that saved the old one.
    for secret in GENERATED {
        let Some(o) = env
            .iter()
            .find(|o| o.path == secret || o.path == [secret[0]])
        else {
            continue;
        };
        let path = secret.map(str::to_owned);
        if lookup(&decoded, &path).and_then(Value::as_str) != Some("") {
            continue;
        }
        let reason = if o.path == path {
            "must not be empty when a variable sets it"
        } else if lookup(&o.value, &path[1..]).is_none() {
            "is left out of the object a variable sets for its parent; add it to that \
             object, since a secret a variable owns is never generated"
        } else {
            "must not be empty in the object a variable sets for its parent"
        };
        return Err(input(path.join("."), reason));
    }
    // Before client_delete, INFINIDYSK__WEBDAV controlled only the login. Keep all
    // three fields locked (including the default user) without masking the opt-in.
    if let Some(index) = env
        .iter()
        .position(|o| o.path == ["webdav"] && o.value.get("client_delete").is_none())
    {
        env.remove(index);
        env.extend(["user", "password", "download_key"].map(|field| Override {
            path: vec!["webdav".into(), field.into()],
            value: decoded["webdav"][field].clone(),
        }));
    }
    experiments::apply_promoted(&mut env, &extra_experiments);
    Ok(env)
}

/// The JSON value of a variable's text: text settings stay verbatim, so a numeric
/// password is not read as a number; everything else is JSON of the setting's kind.
fn decode_text(name: &str, path: &[String], default: &Value, raw: String) -> Result<Value, Error> {
    if default.is_string() {
        return Ok(Value::String(raw));
    }
    let parsed = serde_json::from_str::<Value>(&raw);
    // The optional disk cache folder also takes a plain path.
    if default.is_null() && path == ["performance", "disk_cache_dir"] {
        return Ok(parsed.unwrap_or(Value::String(raw)));
    }
    let value = parsed.map_err(|_| input(name, "expected a JSON value"))?;
    match default {
        Value::Array(_) if !value.is_array() => Err(input(name, "expected a JSON list")),
        Value::Object(_) if !value.is_object() => Err(input(name, "expected a JSON object")),
        _ => Ok(value),
    }
}

/// Lists whose entries have an id. An entry of a variable that leaves it out gets one
/// from its name, the same at every start.
const ENV_LISTS: [&str; 5] = [
    "providers",
    "arr_instances",
    "notification_destinations",
    "debrid.accounts",
    "torrents.clients",
];

/// The namespace and key format are persistent: quotas and Arr webhooks use these IDs.
fn resolve_env_ids(list: &str, entries: &mut [Value]) -> Result<(), Error> {
    const NAMESPACE: Uuid = uuid::uuid!("13428296-ca9c-44e3-8440-2056062debab");
    for (index, entry) in entries.iter_mut().enumerate() {
        let Value::Object(entry) = entry else {
            return Err(input(format!("{list}[{index}]"), "expected a JSON object"));
        };
        if let Some(id) = entry.get("id") {
            if id.as_str().is_none_or(|id| Uuid::parse_str(id).is_err()) {
                return Err(input(format!("{list}[{index}].id"), "expected a UUID"));
            }
            continue;
        }
        let fields: &[&str] = match list {
            "providers" => &["name", "profile", "hostname"],
            // The username is what an app keeps when its name here changes.
            "torrents.clients" => &["username"],
            _ => &["name"],
        };
        let Some((field, key)) = fields.iter().find_map(|&field| {
            let key = entry.get(field)?.as_str()?;
            (!key.is_empty()).then_some((field, key))
        }) else {
            // No valid entry lacks all its identity fields. Let settings validation
            // report the missing or mistyped field rather than asking for a UUID.
            continue;
        };
        let key = if field == "hostname" {
            key.to_ascii_lowercase()
        } else {
            key.to_owned()
        };
        let id = Uuid::new_v5(&NAMESPACE, format!("{list}/{field}/{key}").as_bytes());
        entry.insert("id".to_owned(), Value::String(id.to_string()));
    }
    Ok(())
}

/// Checks the list entries decoding would drop without a word: a library folder without
/// a path and a maintenance job that cannot be scheduled. Values are never shown.
pub(crate) fn check_lists(tree: &Value) -> Result<(), Error> {
    let at = |section: &str, key: &str| tree.get(section).and_then(|s| s.get(key));
    if let Some(Value::Array(dirs)) = at("imports", "library_dirs") {
        for (index, dir) in dirs.iter().enumerate() {
            let blank = match dir {
                Value::String(path) => path.trim().is_empty(),
                Value::Object(dir) => match dir.get("path") {
                    None => true,
                    Some(Value::String(path)) => path.trim().is_empty(),
                    Some(_) => false,
                },
                _ => false,
            };
            if blank {
                return Err(input(
                    format!("imports.library_dirs[{index}]"),
                    "needs a folder path",
                ));
            }
        }
    }
    if let Some(Value::Array(jobs)) = at("maintenance", "scheduled") {
        for (index, job) in jobs.iter().enumerate() {
            let known = MaintenanceJob::ALL
                .iter()
                .any(|j| !j.always_scheduled() && job.as_str() == Some(j.id()));
            if !known {
                return Err(input(
                    format!("maintenance.scheduled[{index}]"),
                    "not a maintenance job that can be scheduled",
                ));
            }
        }
    }
    Ok(())
}

/// Decodes `tree`; an error names the failing setting, never the value or the parser text.
pub(crate) fn decode_settings(tree: Value) -> Result<Settings, Error> {
    serde_path_to_error::deserialize(tree).map_err(|error| {
        let mut path = String::new();
        let mut last = "";
        for segment in error.path() {
            match segment {
                serde_path_to_error::Segment::Seq { index } => {
                    // Writing to a String cannot fail.
                    let _ = write!(path, "[{index}]");
                }
                serde_path_to_error::Segment::Map { key } if identifier(key) => {
                    if !path.is_empty() {
                        path.push('.');
                    }
                    path.push_str(key);
                    last = key;
                }
                _ => break,
            }
        }
        let reason = if last == "id" {
            "expected a UUID"
        } else {
            "wrong type or missing value"
        };
        input(path, reason)
    })
}

fn identifier(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

/// Checks that every member of `supplied` exists, spelled exactly, in `decoded`, its
/// typed form, and that no list or object stands where the type is not one. Serde would
/// read a list as a struct by position and a one-member object as an enum.
pub(crate) fn check_input(path: &str, supplied: &Value, decoded: &Value) -> Result<(), Error> {
    match (supplied, decoded) {
        (Value::Object(supplied), Value::Object(known)) => {
            for (name, child) in supplied {
                let field = match (identifier(name), path.is_empty()) {
                    (false, _) => path.to_owned(),
                    (true, true) => name.clone(),
                    (true, false) => format!("{path}.{name}"),
                };
                let kept = known
                    .get(name)
                    .ok_or_else(|| input(field.clone(), "unknown property"))?;
                check_input(&field, child, kept)?;
            }
        }
        (Value::Array(supplied), Value::Array(known)) => {
            for (index, (child, kept)) in supplied.iter().zip(known).enumerate() {
                check_input(&format!("{path}[{index}]"), child, kept)?;
            }
        }
        (Value::Array(_) | Value::Object(_), _) => {
            return Err(input(path, "wrong JSON type"));
        }
        _ => {}
    }
    Ok(())
}

/// Effective settings plus the layers they came from.
pub struct ConfigStore {
    db: Db,
    stored: Map<String, Value>,
    env: Vec<Override>,
    settings: Settings,
    /// The disk cache folder when none is saved; validation checks it against the mount.
    default_cache_dir: String,
    /// Changes on every load and save, so a conditional write sees any write between.
    revision: Uuid,
}

impl ConfigStore {
    /// Loads stored settings and overlays `vars` (normally `std::env::vars()`).
    pub async fn load(
        db: Db,
        vars: impl IntoIterator<Item = (String, String)>,
    ) -> Result<Self, Error> {
        Self::load_in(db, vars, DEFAULT_CACHE_DIR.to_owned()).await
    }

    /// [`Self::load`], checking the disk cache in `default_cache_dir` when none is saved.
    pub(crate) async fn load_in(
        db: Db,
        vars: impl IntoIterator<Item = (String, String)>,
        default_cache_dir: String,
    ) -> Result<Self, Error> {
        let env = parse_overrides(vars)?;
        Self::load_overrides(db, &env, default_cache_dir).await
    }

    /// [`Self::load_in`] with variables [`parse_overrides`] already parsed.
    pub(crate) async fn load_overrides(
        db: Db,
        env: &[Override],
        default_cache_dir: String,
    ) -> Result<Self, Error> {
        let mut env = env.to_vec();
        let stored = Self::stored_sections(&db).await?;
        let settings = effective(&stored, &env, &default_cache_dir)?;
        if let Some(old) = stored.get(DECYPHARR_MIXED_MOUNT) {
            check_mixed_mount(old.as_str().unwrap_or_default(), &settings.mount.dir).await?;
        }
        // Freeze generated ids and catalog fields so env-defined lists round-trip through saves.
        let resolved = serde_json::to_value(&settings)?;
        for o in &mut env {
            if let Some(v) = lookup(&resolved, &o.path) {
                o.value = v.clone();
            }
        }
        Ok(Self {
            db,
            stored,
            env,
            settings,
            default_cache_dir,
            revision: Uuid::new_v4(),
        })
    }

    async fn stored_sections(db: &Db) -> Result<Map<String, Value>, Error> {
        let mut stored = Map::new();
        for (key, value) in db.config().await? {
            stored.insert(key, serde_json::from_str(&value)?);
        }
        Ok(stored)
    }

    /// A fresh destination's default mount may cover its config directory.
    /// Validate the imported settings directly, without any runtime overrides.
    pub(crate) async fn save_import(
        db: Db,
        settings: Settings,
        default_cache_dir: &str,
    ) -> Result<(), Error> {
        let mut store = Self {
            stored: Self::stored_sections(&db).await?,
            db,
            env: Vec::new(),
            settings: settings.clone(),
            default_cache_dir: default_cache_dir.to_owned(),
            revision: Uuid::new_v4(),
        };
        store.save(settings).await?;
        store.generate_missing_secrets().await
    }

    /// The token of the settings as they are now; a successful save replaces it.
    pub const fn revision(&self) -> Uuid {
        self.revision
    }

    pub const fn settings(&self) -> &Settings {
        &self.settings
    }

    /// Fills every empty server secret (API keys, session key, `WebDAV` password and
    /// download key, STRM key) with a random one and stores it.
    pub async fn generate_missing_secrets(&mut self) -> Result<(), Error> {
        let mut next = self.settings.clone();
        let mut changed = false;
        for secret in [
            &mut next.sab.api_key,
            &mut next.auth.api_key,
            &mut next.auth.session_key,
            &mut next.webdav.password,
            &mut next.webdav.download_key,
            &mut next.imports.strm_key,
        ] {
            if secret.0.is_empty() {
                secret.0 = Uuid::new_v4().simple().to_string();
                changed = true;
            }
        }
        if changed {
            // An unchanged RC password is not entered, so it binds no env URL.
            if !next.rclone_rc.password.0.is_empty() {
                next.rclone_rc.password = Secret(MASK.to_owned());
            }
            if !next.network.provider_proxy.password.0.is_empty() {
                next.network.provider_proxy.password = Secret(MASK.to_owned());
            }
            next.par2_bucket.mask();
            self.save(next).await?;
        }
        Ok(())
    }

    /// Dotted paths fixed by environment variables.
    pub fn locked(&self) -> impl Iterator<Item = String> + '_ {
        self.env.iter().map(|o| o.path.join("."))
    }

    /// The setting a variable fixes, when one defines the debrid accounts.
    pub(crate) fn locked_debrid_accounts(&self) -> Option<String> {
        self.env
            .iter()
            .find(|o| overrides_path(std::slice::from_ref(o), &["debrid", "accounts"]))
            .map(|o| o.path.join("."))
    }

    fn env_sets<const N: usize>(&self, path: [&str; N]) -> bool {
        env_sets(&self.env, path)
    }

    /// Whether a variable sets `path` or an object above it.
    fn env_owns<const N: usize>(&self, path: [&str; N]) -> bool {
        overrides_path(&self.env, &path)
    }

    /// A bucket key entered while variables set part of its destination is stored with
    /// the destination it was entered for, so a later startup sends it only there.
    fn bind_entered_bucket_keys(&self, tree: &mut Value, new: &Par2Bucket, entered: [bool; 2]) {
        let [key_id, secret] = [BUCKET_KEY_ID, BUCKET_SECRET];
        let key_id = entered[0] && !self.env_owns(key_id);
        let secret = entered[1] && !self.env_owns(secret);
        if !(key_id || secret) {
            return;
        }
        let effective = serde_json::to_value(new).unwrap_or(Value::Null);
        for path in BUCKET_DESTINATION {
            if self.env_owns(path)
                && let Some(value) = effective.get(path[1])
            {
                set(tree, &path.map(str::to_owned), value.clone());
            }
        }
    }

    /// The bucket keys about to be stored stay with the destination they were stored
    /// for, also when environment variables hide part of either.
    fn check_stored_bucket(&self, tree: &Value, entered: [bool; 2]) -> Result<(), Error> {
        let stored = Par2Bucket::from_tree(&Value::Object(self.stored.clone()));
        let next = Par2Bucket::from_tree(tree);
        let key_id_kept = !entered[0] || self.env_owns(BUCKET_KEY_ID);
        // A secret cannot outlive the key ID it was entered for. Never copy a
        // variable's credential into the database to make that pairing persist.
        if entered[1]
            && !self.env_owns(BUCKET_SECRET)
            && self.env_owns(BUCKET_KEY_ID)
            && next.access_key_id != self.settings.par2_bucket.access_key_id
        {
            return Err(invalid("par2_bucket.secret_access_key",
                "Set the secret access key in the environment alongside the access key ID, or enter both keys here".to_owned()));
        }
        if key_id_kept
            && !next.access_key_id.0.is_empty()
            && next.access_key_id == stored.access_key_id
            && next.destination() != stored.destination()
        {
            return Err(bucket_binding_error(
                BUCKET_KEY_ID,
                "par2_bucket.access_key_id",
            ));
        }
        let secret_kept = !entered[1] || self.env_owns(BUCKET_SECRET);
        if secret_kept
            && !next.secret_access_key.0.is_empty()
            && next.secret_access_key == stored.secret_access_key
            && (next.destination() != stored.destination()
                || next.access_key_id != stored.access_key_id)
        {
            return Err(bucket_binding_error(
                BUCKET_SECRET,
                "par2_bucket.secret_access_key",
            ));
        }
        Ok(())
    }

    /// The proxy password about to be stored stays with the proxy it was stored for,
    /// also when environment variables hide either of them.
    fn check_stored_proxy(&self, tree: &Value, password_entered: bool) -> Result<(), Error> {
        let stored = Value::Object(self.stored.clone());
        let password = |tree: &Value| {
            lookup(tree, &PROXY_PASSWORD.map(str::to_owned))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned()
        };
        let current = password(tree);
        let replaced = password_entered && !self.env_sets(PROXY_PASSWORD);
        if current.is_empty()
            || replaced
            || current != password(&stored)
            || proxy_destination(tree) == proxy_destination(&stored)
        {
            return Ok(());
        }
        Err(if self.env_sets(PROXY_PASSWORD) {
            invalid(
                "network.provider_proxy.host",
                "INFINIDYSK__NETWORK__PROVIDER_PROXY__PASSWORD hides a saved proxy password \
                 that belongs to the saved proxy. Keep that address, or remove the variable \
                 and clear the saved password first"
                    .to_owned(),
            )
        } else {
            invalid(
                "network.provider_proxy.password",
                "The proxy address changed: enter its password, or clear it".to_owned(),
            )
        })
    }

    /// The RC password about to be stored stays with the server it was stored for, also
    /// when environment variables hide either of them.
    fn check_stored_rc(&self, tree: &Value, password_entered: bool) -> Result<(), Error> {
        let stored = Value::Object(self.stored.clone());
        let text = |tree: &Value, path: [&str; 2]| {
            let path = path.map(str::to_owned);
            lookup(tree, &path)
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned()
        };
        let password = text(tree, RC_PASSWORD);
        let replaced = password_entered && !self.env_sets(RC_PASSWORD);
        if password.is_empty()
            || replaced
            || password != text(&stored, RC_PASSWORD)
            || RcloneRc::origin(&text(tree, RC_URL)) == RcloneRc::origin(&text(&stored, RC_URL))
        {
            return Ok(());
        }
        Err(if self.env_sets(RC_PASSWORD) {
            invalid(
                "rclone_rc.url",
                "INFINIDYSK__RCLONE_RC__PASSWORD hides a saved RC password that belongs to \
                 the saved RC URL. Keep that URL, or remove the variable and clear the \
                 saved password first"
                    .to_owned(),
            )
        } else {
            invalid(
                "rclone_rc.password",
                "The RC URL points somewhere new: enter its password, or clear it".to_owned(),
            )
        })
    }

    /// Validates and persists `new`. [`MASK`] secrets keep their current value.
    pub async fn save(&mut self, mut new: Settings) -> Result<(), Error> {
        let (rc, current_rc) = (&new.rclone_rc, &self.settings.rclone_rc);
        let rc_password_entered = rc.password.0 != MASK && !rc.password.0.is_empty();
        // An env password goes wherever the URL points, however the request sends it.
        if (rc.password.0 == MASK || self.env_sets(RC_PASSWORD))
            && !current_rc.password.0.is_empty()
            && !rc.url.trim().is_empty()
            && RcloneRc::origin(&rc.url) != RcloneRc::origin(&current_rc.url)
        {
            return Err(if self.env_sets(RC_PASSWORD) {
                invalid(
                    "rclone_rc.url",
                    "The RC password comes from INFINIDYSK__RCLONE_RC__PASSWORD, so it \
                     only goes to the current RC server. Set INFINIDYSK__RCLONE_RC__URL \
                     to point it somewhere new"
                        .to_owned(),
                )
            } else {
                invalid(
                    "rclone_rc.password",
                    "The RC URL points somewhere new: enter its password, or clear it".to_owned(),
                )
            });
        }
        let (proxy, current_proxy) = (
            &new.network.provider_proxy,
            &self.settings.network.provider_proxy,
        );
        let proxy_password_entered = proxy.password.0 != MASK && !proxy.password.0.is_empty();
        // A kept or env password goes only to the proxy it was given for.
        if (proxy.password.0 == MASK || self.env_sets(PROXY_PASSWORD))
            && !current_proxy.password.0.is_empty()
            && proxy.destination() != current_proxy.destination()
        {
            return Err(if self.env_sets(PROXY_PASSWORD) {
                invalid(
                    "network.provider_proxy.host",
                    "The proxy password comes from \
                     INFINIDYSK__NETWORK__PROVIDER_PROXY__PASSWORD, so it only goes to the \
                     current proxy. Set the proxy's host and port variables to point it \
                     somewhere new"
                        .to_owned(),
                )
            } else {
                invalid(
                    "network.provider_proxy.password",
                    "The proxy address changed: enter its password, or clear it".to_owned(),
                )
            });
        }
        let bucket = &new.par2_bucket;
        bucket.check_kept_keys(
            &self.settings.par2_bucket,
            self.env_owns(BUCKET_KEY_ID),
            self.env_owns(BUCKET_SECRET),
        )?;
        let bucket_entered = [&bucket.access_key_id, &bucket.secret_access_key]
            .map(|key| key.0 != MASK && !key.0.is_empty());
        new.restore_secrets(&self.settings, self.env_owns(["torrents", "clients"]))?;
        new.validate_in(&self.default_cache_dir)?;
        if new.mount.dir != self.settings.mount.dir
            && let Some(old) = self.stored.get(DECYPHARR_MIXED_MOUNT)
        {
            check_mixed_mount(old.as_str().unwrap_or_default(), &new.mount.dir).await?;
        }
        let mut tree = serde_json::to_value(&new)?;
        let current = serde_json::to_value(&self.settings)?;
        let stored = move_opt_ins(&self.stored, &self.env);
        for o in &self.env {
            if lookup(&tree, &o.path) != lookup(&current, &o.path) {
                return Err(Error::Locked(o.path.join(".")));
            }
            match lookup(&stored, &o.path) {
                Some(v) => set(&mut tree, &o.path, v.clone()),
                None => remove(&mut tree, &o.path),
            }
        }
        // A password entered for an env-set URL is stored with that URL, so a later
        // startup sends it only there.
        if rc_password_entered && self.env_sets(RC_URL) && !self.env_sets(RC_PASSWORD) {
            let path = RC_URL.map(str::to_owned);
            set(&mut tree, &path, Value::String(new.rclone_rc.url.clone()));
        }
        self.check_stored_rc(&tree, rc_password_entered)?;
        // A password entered for an env-set proxy address is stored with that address.
        if proxy_password_entered
            && !self.env_sets(PROXY_PASSWORD)
            && (self.env_sets(PROXY_HOST) || self.env_sets(PROXY_PORT))
        {
            let proxy = &new.network.provider_proxy;
            set(
                &mut tree,
                &PROXY_HOST.map(str::to_owned),
                Value::String(proxy.host.clone()),
            );
            set(
                &mut tree,
                &PROXY_PORT.map(str::to_owned),
                Value::from(proxy.port),
            );
        }
        self.check_stored_proxy(&tree, proxy_password_entered)?;
        self.bind_entered_bucket_keys(&mut tree, &new.par2_bucket, bucket_entered);
        self.check_stored_bucket(&tree, bucket_entered)?;

        let defaults = serde_json::to_value(Settings::default())?;
        let mut next = Map::new();
        if let Value::Object(sections) = tree {
            for (key, value) in sections {
                if let Some(v) = diff(value, defaults.get(&key)) {
                    next.insert(key, v);
                }
            }
        }
        let set: Vec<(&str, String)> = next
            .iter()
            .filter(|(k, v)| self.stored.get(*k) != Some(v))
            .map(|(k, v)| (k.as_str(), v.to_string()))
            .collect();
        let set: Vec<(&str, &str)> = set.iter().map(|(k, v)| (*k, v.as_str())).collect();
        // Keys the current build does not know stay, so a downgrade does not lose them.
        let remove: Vec<&str> = self
            .stored
            .keys()
            .filter(|k| defaults.get(k).is_some() && !next.contains_key(*k))
            .map(String::as_str)
            .collect();
        self.db.write_config(&set, &remove).await?;

        for (k, v) in &self.stored {
            if defaults.get(k).is_none() {
                next.insert(k.clone(), v.clone());
            }
        }
        self.settings = effective(&next, &self.env, &self.default_cache_dir)?;
        self.stored = next;
        self.revision = Uuid::new_v4();
        Ok(())
    }
}

/// The settings `env` gives a fresh installation, checked as startup checks them.
/// Checks each variable's value on its own ([`Settings::check_values`]), without saved
/// settings. A failure here fails with any database, so startup runs it before a
/// pending restore swaps one in; checks that need saved settings run after the swap.
/// Returns those settings, with providers resolved, for checks outside this module.
pub(crate) fn check_supplied(env: &[Override]) -> Result<Settings, Error> {
    let mut tree = serde_json::to_value(Settings::default())?;
    for o in env {
        set(&mut tree, &o.path, o.value.clone());
    }
    let mut settings: Settings = serde_json::from_value(tree)?;
    settings.check_values()?;
    // A default end is valid, so only a supplied end can fail here.
    let window = &settings.maintenance.window;
    window.check_times()?;
    // A variable at or above an end owns it; saved settings can supply only the other.
    let owns = |end: &str| {
        let target = ["maintenance", "window", end];
        env.iter()
            .any(|o| o.path.len() <= target.len() && o.path.iter().zip(target).all(|(a, b)| a == b))
    };
    if owns("start") && owns("end") && window.minutes().is_none() {
        return Err(invalid(
            "maintenance.window",
            "The window needs a start and a different end, each HH:MM".to_owned(),
        ));
    }
    Ok(settings)
}

pub(crate) fn fresh(env: &[Override], default_cache_dir: &str) -> Result<Settings, Error> {
    effective(&Map::new(), env, default_cache_dir)
}

/// The settings startup would use once `settings` is saved and `env` applies on top,
/// checked as startup checks them. A one-time import runs it before it saves, so a
/// variable that clashes with an imported setting fails before the import is done.
pub(crate) fn check_saved_with(
    settings: &Settings,
    env: &[Override],
    default_cache_dir: &str,
) -> Result<Settings, Error> {
    let stored = match serde_json::to_value(settings)? {
        Value::Object(map) => map,
        _ => Map::new(),
    };
    effective(&stored, env, default_cache_dir)
}

// Mixed installs keep the source mount for debrid even after symlink retirement.
pub(crate) const DECYPHARR_MIXED_MOUNT: &str = "upgrade.decypharr_mixed_mount";

// A mount directory may be created at startup. Resolve its longest existing
// prefix, failing closed on dangling symlinks and inaccessible directories.
pub(crate) fn resolve_mount_blocking(path: &Path) -> std::io::Result<PathBuf> {
    for ancestor in path.ancestors() {
        match std::fs::symlink_metadata(ancestor) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
            Ok(_) => {
                let base = std::fs::canonicalize(ancestor)?;
                let suffix = path.strip_prefix(ancestor).map_err(std::io::Error::other)?;
                return Ok(base.join(suffix));
            }
        }
    }
    Err(std::io::ErrorKind::NotFound.into())
}

pub(crate) async fn resolved_mount(path: &Path) -> Result<PathBuf, Error> {
    let path = path.to_owned();
    tokio::task::spawn_blocking(move || resolve_mount_blocking(&path))
        .await
        .map_err(std::io::Error::other)
        .flatten()
        .map_err(|_| {
            invalid(
                "mount.dir",
                "Could not resolve the mixed library mount paths".to_owned(),
            )
        })
}

pub(crate) fn paths_overlap(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

pub(crate) async fn mounts_overlap(source: &Path, dest: &Path) -> Result<bool, Error> {
    Ok(paths_overlap(source, dest)
        || paths_overlap(&resolved_mount(source).await?, &resolved_mount(dest).await?))
}

pub(crate) async fn check_mixed_mount(old: &str, destination: &str) -> Result<(), Error> {
    let source = Path::new(old);
    let dest = Path::new(destination);
    if old.is_empty()
        || dest
            .components()
            .any(|c| c == std::path::Component::ParentDir)
        || mounts_overlap(source, dest).await?
    {
        return Err(invalid(
            "mount.dir",
            "Mixed Decypharr libraries require separate mount paths. Check mount_path and INFINIDYSK__MOUNT__DIR".to_owned(),
        ));
    }
    Ok(())
}

fn effective(
    stored: &Map<String, Value>,
    env: &[Override],
    default_cache_dir: &str,
) -> Result<Settings, Error> {
    let defaults = serde_json::to_value(Settings::default())?;
    let mut tree = defaults.clone();
    merge(&mut tree, move_opt_ins(stored, env));
    // A stored value that a variable replaces is not in effect.
    for o in env {
        if let Some(value) = lookup(&defaults, &o.path) {
            set(&mut tree, &o.path, value.clone());
        }
    }
    reject_readarr(&tree)?;
    let mut saved: Settings = serde_json::from_value(tree)?;
    // A default end can equal a valid stored other end; it cannot equal both defaults.
    let sets = |end: &str| env.iter().any(|o| o.path == ["maintenance", "window", end]);
    let window = &mut saved.maintenance.window;
    if sets("start") != sets("end") && window.minutes().is_none() {
        let d = MaintenanceWindow::default();
        if sets("start") {
            window.start = d.end;
        } else {
            window.end = d.start;
        }
    }
    saved.reset_invalid();
    // Variables are checked as given, never reset.
    let mut tree = serde_json::to_value(&saved)?;
    for o in env {
        set(&mut tree, &o.path, o.value.clone());
    }
    let mut settings: Settings = serde_json::from_value(tree)?;
    if !overrides_path(env, &["torrents", "clients"]) {
        settings
            .torrents
            .drop_missing_accounts(&settings.debrid.accounts);
    }
    settings.validate_in(default_cache_dir)?;
    check_rc_url_override(stored, env, &settings.rclone_rc)?;
    check_proxy_override(stored, env, &settings.network.provider_proxy)?;
    check_bucket_override(stored, env, &settings.par2_bucket)?;
    Ok(settings)
}

const RC_URL: [&str; 2] = ["rclone_rc", "url"];
const RC_PASSWORD: [&str; 2] = ["rclone_rc", "password"];

const PROXY_HOST: [&str; 3] = ["network", "provider_proxy", "host"];
const PROXY_PORT: [&str; 3] = ["network", "provider_proxy", "port"];
const PROXY_PASSWORD: [&str; 3] = ["network", "provider_proxy", "password"];

fn env_sets<const N: usize>(env: &[Override], path: [&str; N]) -> bool {
    env.iter().any(|o| o.path == path)
}

/// A saved bucket key whose saved destination differs from the one in effect.
fn bucket_binding_error(key: [&str; 2], path: &'static str) -> Error {
    let variable = format!("INFINIDYSK__{}", key.join("__").to_ascii_uppercase());
    invalid(
        path,
        format!(
            "Variables point the bucket somewhere other than where its saved key was \
             entered for, so the saved key is not sent there. Set {variable} too, or remove \
             the variables and enter the key again"
        ),
    )
}

/// The saved bucket keys belong to the saved destination; variables that point the
/// bucket elsewhere stop startup instead of sending a saved key there.
fn check_bucket_override(
    stored: &Map<String, Value>,
    env: &[Override],
    bucket: &Par2Bucket,
) -> Result<(), Error> {
    let owns = |path: [&str; 2]| overrides_path(env, &path);
    if !BUCKET_DESTINATION.into_iter().any(owns) && !owns(BUCKET_KEY_ID) {
        return Ok(());
    }
    let saved = Par2Bucket::from_tree(&Value::Object(stored.clone()));
    if !owns(BUCKET_KEY_ID)
        && !bucket.access_key_id.0.is_empty()
        && saved.destination() != bucket.destination()
    {
        return Err(bucket_binding_error(BUCKET_KEY_ID, "par2_bucket.endpoint"));
    }
    if !owns(BUCKET_SECRET)
        && !bucket.secret_access_key.0.is_empty()
        && (saved.destination() != bucket.destination()
            || saved.access_key_id != bucket.access_key_id)
    {
        return Err(bucket_binding_error(BUCKET_SECRET, "par2_bucket.endpoint"));
    }
    Ok(())
}

/// The proxy host and port in a settings tree, as saved: an absent value is the default.
fn proxy_destination(tree: &Value) -> (String, u16) {
    let host = lookup(tree, &PROXY_HOST.map(str::to_owned))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let port = lookup(tree, &PROXY_PORT.map(str::to_owned))
        .and_then(Value::as_u64)
        .and_then(|port| u16::try_from(port).ok())
        .unwrap_or(PROXY_DEFAULT_PORT);
    (host, port)
}

/// The saved proxy password belongs to the saved proxy; an env address for another
/// proxy stops startup instead of sending it there.
fn check_proxy_override(
    stored: &Map<String, Value>,
    env: &[Override],
    proxy: &ProviderProxy,
) -> Result<(), Error> {
    if !(env_sets(env, PROXY_HOST) || env_sets(env, PROXY_PORT))
        || env_sets(env, PROXY_PASSWORD)
        || proxy.password.0.is_empty()
        || proxy_destination(&Value::Object(stored.clone())) == proxy.destination()
    {
        return Ok(());
    }
    Err(invalid(
        "network.provider_proxy.host",
        "INFINIDYSK__NETWORK__PROVIDER_PROXY__HOST or __PORT points to another proxy than \
         the saved one, so the saved proxy password is not sent there. Set \
         INFINIDYSK__NETWORK__PROVIDER_PROXY__PASSWORD too, or remove the variables and \
         clear the saved password"
            .to_owned(),
    ))
}

/// The saved RC password belongs to the saved RC URL; an env URL for another server
/// stops startup instead of sending it there.
fn check_rc_url_override(
    stored: &Map<String, Value>,
    env: &[Override],
    rc: &RcloneRc,
) -> Result<(), Error> {
    if !env_sets(env, RC_URL) || env_sets(env, RC_PASSWORD) || rc.password.0.is_empty() {
        return Ok(());
    }
    let saved = stored
        .get("rclone_rc")
        .and_then(|section| section.get("url"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    if RcloneRc::origin(saved) == RcloneRc::origin(&rc.url) {
        return Ok(());
    }
    Err(invalid(
        "rclone_rc.url",
        "INFINIDYSK__RCLONE_RC__URL points to another server than the saved RC URL, so \
         the saved RC password is not sent there. Set INFINIDYSK__RCLONE_RC__PASSWORD \
         too, or remove INFINIDYSK__RCLONE_RC__URL and clear the saved password"
            .to_owned(),
    ))
}

/// Readarr support was dropped; an instance left from before stops startup with what
/// to do, not a parse error.
fn reject_readarr(tree: &Value) -> Result<(), Error> {
    let Some(index) = tree["arr_instances"]
        .as_array()
        .and_then(|arrs| arrs.iter().position(|a| a["profile"] == "readarr"))
    else {
        return Ok(());
    };
    Err(invalid(
        "arr_instances",
        format!(
            "{} is a Readarr, which infinidysk no longer supports. Remove it first: in the \
             previous version under Settings > Automation > Arr instances, or from \
             INFINIDYSK__ARR_INSTANCES. Then upgrade and add Chaptarr.",
            ArrInstance::label(index)
        ),
    ))
}

fn lookup<'a>(tree: &'a Value, path: &[String]) -> Option<&'a Value> {
    path.iter().try_fold(tree, |node, key| node.get(key))
}

fn set(tree: &mut Value, path: &[String], value: Value) {
    let mut node = tree;
    for key in path {
        if !node.is_object() {
            *node = Value::Object(Map::new());
        }
        let Value::Object(map) = node else { return };
        node = map.entry(key.clone()).or_insert(Value::Null);
    }
    *node = value;
}

fn remove(tree: &mut Value, path: &[String]) {
    if let Some((last, parents)) = path.split_last()
        && let Some(Value::Object(map)) =
            parents.iter().try_fold(tree, |node, key| node.get_mut(key))
    {
        map.remove(last);
    }
}

/// Objects merge key by key; anything else replaces.
pub(crate) fn merge(base: &mut Value, over: Value) {
    match (base, over) {
        (Value::Object(base), Value::Object(over)) => {
            for (key, value) in over {
                match base.get_mut(&key) {
                    Some(slot) => merge(slot, value),
                    None => {
                        base.insert(key, value);
                    }
                }
            }
        }
        (slot, value) => *slot = value,
    }
}

/// The parts of `value` that differ from `default`; lists compare whole.
fn diff(value: Value, default: Option<&Value>) -> Option<Value> {
    match (value, default) {
        (Value::Object(map), Some(Value::Object(defaults))) => {
            let out: Map<String, Value> = map
                .into_iter()
                .filter_map(|(k, v)| {
                    let d = defaults.get(&k);
                    diff(v, d).map(|v| (k, v))
                })
                .collect();
            (!out.is_empty()).then_some(Value::Object(out))
        }
        (value, Some(default)) if &value == default => None,
        (value, _) => Some(value),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_downloads_require_opt_in_and_room_for_one_provider_transfer() {
        let mut settings = Settings::default();
        assert!(
            !settings
                .maintenance
                .scheduled
                .contains(&MaintenanceJob::FetchRecoveryData)
        );
        assert_eq!(settings.maintenance.recovery_download_mb, 0);
        settings.check_values().unwrap();
        settings.maintenance.recovery_download_mb = 35;
        assert!(matches!(
            settings.check_values(),
            Err(Error::Invalid { path, .. }) if path == "maintenance.recovery_download_mb"
        ));
        settings.maintenance.recovery_download_mb = 36;
        settings.check_values().unwrap();
    }

    #[tokio::test]
    async fn mixed_mount_rejects_aliases_even_before_the_destination_exists() {
        let root = std::env::temp_dir().join(Uuid::new_v4().to_string());
        let old = root.join("debrid");
        std::fs::create_dir_all(&old).unwrap();
        let alias = root.join("alias");
        std::os::unix::fs::symlink(&old, &alias).unwrap();
        let old = old.to_str().unwrap();
        for dest in [alias.clone(), alias.join("missing/new")] {
            assert!(matches!(
                check_mixed_mount(old, dest.to_str().unwrap()).await,
                Err(Error::Invalid { path, .. }) if path == "mount.dir"
            ));
        }
        check_mixed_mount(old, root.join("separate/new").to_str().unwrap())
            .await
            .unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }

    async fn temp_db() -> (Db, PathBuf) {
        let path =
            std::env::temp_dir().join(format!("infinidysk-bucket-{}.sqlite", Uuid::now_v7()));
        let db = Db::connect(&format!("sqlite:{}", path.display()))
            .await
            .unwrap();
        (db, path)
    }

    const OTHER: &str = "https://other.example.invalid";

    fn bucket_on() -> Par2Bucket {
        Par2Bucket {
            enabled: true,
            endpoint: "https://s3.example.invalid".into(),
            bucket: "repairs".into(),
            access_key_id: Secret("key-id".into()),
            secret_access_key: Secret("key-secret".into()),
            ..Par2Bucket::default()
        }
    }

    fn bucket_env(key: &str, value: &str) -> (String, String) {
        (format!("INFINIDYSK__PAR2_BUCKET__{key}"), value.to_owned())
    }

    #[tokio::test]
    async fn saved_bucket_keys_never_go_to_another_destination() {
        let (db, path) = temp_db().await;
        let mut store = ConfigStore::load(db.clone(), []).await.unwrap();
        let mut settings = store.settings().clone();
        settings.par2_bucket = bucket_on();
        store.save(settings).await.unwrap();
        let masked = store.settings().masked();
        assert_eq!(masked.par2_bucket.access_key_id.0, MASK);
        store.save(masked.clone()).await.unwrap();
        assert_eq!(store.settings().par2_bucket, bucket_on());

        let mut moved = masked.clone();
        moved.par2_bucket.endpoint = OTHER.into();
        let error = store.save(moved).await.unwrap_err();
        assert_eq!(error.path(), Some("par2_bucket.access_key_id"));
        let mut rotated = masked;
        rotated.par2_bucket.access_key_id = Secret("other-id".into());
        let error = store.save(rotated).await.unwrap_err();
        assert_eq!(error.path(), Some("par2_bucket.secret_access_key"));

        // A variable that points the saved keys elsewhere stops startup.
        for env in [
            vec![bucket_env("ENDPOINT", OTHER)],
            vec![bucket_env("PREFIX", "different/")],
            vec![bucket_env("REGION", "eu-central-1")],
            vec![bucket_env("ACCESS_KEY_ID", "env-id")],
        ] {
            let error = ConfigStore::load(db.clone(), env).await.err().unwrap();
            assert_eq!(error.path(), Some("par2_bucket.endpoint"));
            assert!(!error.to_string().contains("key-secret"));
        }
        ConfigStore::load(
            db.clone(),
            [bucket_env("ENDPOINT", "https://S3.example.invalid/")],
        )
        .await
        .expect("the same endpoint");
        ConfigStore::load(
            db.clone(),
            [
                bucket_env("ENDPOINT", OTHER),
                bucket_env("ACCESS_KEY_ID", "env-id"),
                bucket_env("SECRET_ACCESS_KEY", "env-secret"),
            ],
        )
        .await
        .expect("variables supply the keys for their endpoint");

        // Keys entered under a variable's endpoint are stored with that endpoint.
        db.write_config(&[], &["par2_bucket"]).await.unwrap();
        let mut env_id = ConfigStore::load(db.clone(), [bucket_env("ACCESS_KEY_ID", "env-id")])
            .await
            .unwrap();
        let mut mixed = env_id.settings().masked();
        mixed.par2_bucket.secret_access_key = Secret("entered".into());
        assert_eq!(
            env_id.save(mixed).await.unwrap_err().path(),
            Some("par2_bucket.secret_access_key")
        );
        assert_eq!(
            ConfigStore::load(db.clone(), [])
                .await
                .unwrap()
                .settings()
                .par2_bucket,
            Par2Bucket::default()
        );
        let mut store = ConfigStore::load(db.clone(), [bucket_env("ENDPOINT", OTHER)])
            .await
            .unwrap();
        let mut entered = store.settings().masked();
        entered.par2_bucket = Par2Bucket {
            endpoint: OTHER.into(),
            ..bucket_on()
        };
        store.save(entered).await.unwrap();
        let without_env = ConfigStore::load(db.clone(), []).await.unwrap();
        let saved = &without_env.settings().par2_bucket;
        assert_eq!(
            (saved.endpoint.as_str(), &saved.secret_access_key.0[..]),
            (OTHER, "key-secret")
        );
        db.close().await;
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
    }

    fn supplied(vars: &[(&str, &str)]) -> Result<Settings, Error> {
        let vars = vars.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned()));
        check_supplied(&parse_overrides(vars).unwrap())
    }

    #[test]
    fn a_variable_may_turn_on_the_proxy_before_saved_settings_load() {
        // The host and login may be saved; only per-field checks run this early.
        let on = supplied(&[("INFINIDYSK__NETWORK__PROVIDER_PROXY__ENABLED", "true")]);
        assert!(on.is_ok_and(|s| s.network.provider_proxy.enabled));
        let login = supplied(&[
            ("INFINIDYSK__NETWORK__PROVIDER_PROXY__ENABLED", "true"),
            ("INFINIDYSK__NETWORK__PROVIDER_PROXY__USERNAME", "user"),
        ]);
        assert!(login.is_ok());
        let bad = supplied(&[("INFINIDYSK__NETWORK__PROVIDER_PROXY__HOST", "socks5://x")]);
        assert_eq!(
            bad.err()
                .and_then(|e| e.path().map(str::to_owned))
                .as_deref(),
            Some("network.provider_proxy.host")
        );
    }

    #[test]
    fn equal_window_ends_fail_before_a_restore_only_when_variables_set_both() {
        let window = r#"{"start":"07:00","end":"07:00"}"#;
        for vars in [
            &[("INFINIDYSK__MAINTENANCE__WINDOW", window)][..],
            &[
                ("INFINIDYSK__MAINTENANCE__WINDOW__START", "07:00"),
                ("INFINIDYSK__MAINTENANCE__WINDOW__END", "07:00"),
            ],
        ] {
            let error = supplied(vars).expect_err("both ends are supplied");
            assert!(
                matches!(
                    &error,
                    Error::Invalid { path, .. } if path == "maintenance.window"
                ),
                "{error}"
            );
        }
        // The saved start can differ, so the comparison waits for the saved settings.
        supplied(&[("INFINIDYSK__MAINTENANCE__WINDOW__END", "03:00")]).unwrap();
    }
}
