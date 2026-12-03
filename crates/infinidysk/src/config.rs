//! Settings: defaults, overlaid by values stored in the database, overlaid by
//! `INFINIDYSK__<SECTION>__<KEY>` environment variables. The environment layer is
//! authoritative and never written back; only differences from the defaults are stored.

use std::collections::HashSet;
use std::fmt;
use std::fmt::Write as _;
use std::ops::RangeInclusive;

use infinidysk_db::Db;
use infinidysk_nntp::catalog;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use utoipa::ToSchema;
use uuid::Uuid;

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
        /// The dotted setting path, like `mount.dir`.
        path: &'static str,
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
            Self::Invalid { path, .. } => Some(path),
            Self::Locked(path) | Self::Input { path, .. } => Some(path),
            Self::Db(_) | Self::Json(_) => None,
        }
    }
}

fn invalid(path: &'static str, message: String) -> Error {
    Error::Invalid { path, message }
}

const CHECK_PERCENT: RangeInclusive<u8> = 5..=100;
const QUEUE_CONCURRENCY: RangeInclusive<u8> = 1..=10;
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
    pub arr: ArrOptions,
    pub health: Health,
    pub queue: Queue,
    pub imports: Imports,
    pub metrics: Metrics,
    pub network: Network,
    pub maintenance: Maintenance,
    /// Experiments switched on, by name; they apply after a restart.
    #[serde(deserialize_with = "known_experiments")]
    pub experiments: Vec<String>,
}

/// An unfinished change users may switch on while it is measured.
#[derive(Debug, Serialize, ToSchema)]
pub struct Experiment {
    pub name: &'static str,
    pub title: &'static str,
    pub description: &'static str,
}

pub(crate) const IDLE_MEMORY_TRIM: &str = "idle-memory-trim";

pub const EXPERIMENTS: [Experiment; 4] = [
    Experiment {
        name: IDLE_MEMORY_TRIM,
        title: "Release unused memory when idle",
        description: "On Linux, return unused memory to the OS after two minutes without playback or other work. The log shows the observed drop in process memory in MB. Keeps the segment cache. The next playback may take slightly longer to start.",
    },
    Experiment {
        name: "par2-repair",
        title: "Repair original articles with PAR2",
        description: "Repairs damaged files with their PAR2 recovery data when Arr replacement cannot, and checks degraded files before they fail. Repairs are stored on disk. Kernel and throughput validation is still pending; back up your config before enabling. Applies after restart.",
    },
    Experiment {
        name: "win-floor",
        title: "Deeper read-ahead for large articles",
        description: "Files posted in articles of 2.1 MB or more may keep two articles per connection in flight, so one stream can use every connection. Faster sequential reads in testing; jumping backwards may start slower.",
    },
    Experiment {
        name: "weight-large",
        title: "Large articles use a whole connection",
        description: "Articles of 2.1 MB or more count as a full connection's pipeline, so a deep pipeline cannot stack them on one connection. Matters most with a high pipeline depth.",
    },
];

/// Keeps names from [`EXPERIMENTS`] once each; others (retired, or a typo) are dropped.
fn known_experiments<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    let names = Vec::<String>::deserialize(d)?;
    Ok(EXPERIMENTS
        .iter()
        .filter(|e| names.iter().any(|n| n == e.name))
        .map(|e| e.name.to_owned())
        .collect())
}

/// Maintenance jobs and the daily window they run in (`infinidysk-lab:docs/maintenance-policy.md`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(default)]
pub struct Maintenance {
    pub window: MaintenanceWindow,
    /// Jobs that run in the window, once each per window.
    #[serde(deserialize_with = "known_jobs")]
    pub scheduled: Vec<MaintenanceJob>,
    pub backup: BackupSettings,
    /// Remove unread downloads: a download goes once none of its files was read through
    /// FUSE or `WebDAV` for this many days.
    pub unread_days: u16,
    /// Remove unread downloads: the category folders under `/content` it may remove from,
    /// matched case-insensitively as literal folder names; empty means every folder no Arr
    /// downloads into.
    pub unread_categories: Vec<String>,
}

impl Default for Maintenance {
    fn default() -> Self {
        Self {
            window: MaintenanceWindow::default(),
            scheduled: vec![MaintenanceJob::RemoveDeadLinks],
            backup: BackupSettings::default(),
            unread_days: 30,
            unread_categories: Vec::new(),
        }
    }
}

pub const UNREAD_DAYS: RangeInclusive<u16> = 7..=u16::MAX;

/// Where backups go and how many the backup job keeps.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(default)]
pub struct BackupSettings {
    /// Absolute folder; empty means `backups` beside the database.
    pub dir: String,
    /// Scheduled and manual backups kept; pinned, uploaded and added ones are extra.
    pub keep: u16,
}

impl Default for BackupSettings {
    fn default() -> Self {
        Self {
            dir: String::new(),
            keep: 3,
        }
    }
}

pub const BACKUP_KEEP: RangeInclusive<u16> = 1..=100;

/// Daily, in server time, as `HH:MM`. An end at or before the start ends the next day.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(default)]
pub struct MaintenanceWindow {
    pub start: String,
    pub end: String,
}

impl Default for MaintenanceWindow {
    fn default() -> Self {
        Self {
            start: "03:00".to_owned(),
            end: "06:00".to_owned(),
        }
    }
}

impl MaintenanceWindow {
    /// `(start, end)` in minutes after midnight; `None` when either is not `HH:MM` or
    /// they are equal.
    #[must_use]
    pub fn minutes(&self) -> Option<(u16, u16)> {
        let (start, end) = (Self::time(&self.start)?, Self::time(&self.end)?);
        (start != end).then_some((start, end))
    }

    /// `HH:MM` in minutes after midnight.
    fn time(value: &str) -> Option<u16> {
        let (h, m) = value.split_once(':')?;
        if h.len() != 2 || m.len() != 2 {
            return None;
        }
        let (h, m): (u16, u16) = (h.parse().ok()?, m.parse().ok()?);
        (h < 24 && m < 60).then_some(h * 60 + m)
    }

    /// Each end on its own. Whether they differ is checked once both are known, since a
    /// variable can set one end and the saved settings the other.
    fn check_times(&self) -> Result<(), Error> {
        for (path, value) in [
            ("maintenance.window.start", &self.start),
            ("maintenance.window.end", &self.end),
        ] {
            if Self::time(value).is_none() {
                return Err(invalid(
                    path,
                    "The window start and end must each be HH:MM".to_owned(),
                ));
            }
        }
        Ok(())
    }
}

/// A maintenance job, in the order the window runs them.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, ToSchema,
)]
#[serde(rename_all = "kebab-case")]
pub enum MaintenanceJob {
    /// Writes a checked copy of the SQLite library database and prunes old copies.
    BackupDatabase,
    /// Deletes downloads nothing in the library folders points to.
    RemoveUnlinked,
    /// Deletes downloads in category folders no Arr uses whose files nobody read for a
    /// while.
    RemoveUnreadDownloads,
    /// Removes library links and STRM files whose download is gone, and has the Arr
    /// search for it again.
    RemoveDeadLinks,
    /// Rewrites the SQLite databases without their unused space; always scheduled.
    CompactDatabase,
}

impl MaintenanceJob {
    pub const ALL: [Self; 5] = [
        Self::BackupDatabase,
        Self::RemoveUnlinked,
        Self::RemoveUnreadDownloads,
        Self::RemoveDeadLinks,
        Self::CompactDatabase,
    ];

    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            Self::BackupDatabase => "backup-database",
            Self::RemoveUnlinked => "remove-unlinked",
            Self::RemoveUnreadDownloads => "remove-unread-downloads",
            Self::RemoveDeadLinks => "remove-dead-links",
            Self::CompactDatabase => "compact-database",
        }
    }

    /// Runs in every window; not part of the `scheduled` setting.
    #[must_use]
    pub const fn always_scheduled(self) -> bool {
        matches!(self, Self::CompactDatabase)
    }

    #[must_use]
    pub const fn has_dry_run(self) -> bool {
        matches!(
            self,
            Self::RemoveUnlinked | Self::RemoveUnreadDownloads | Self::RemoveDeadLinks
        )
    }
}

/// Drops job ids this build does not know (stored by a newer one) and jobs that are
/// always scheduled.
fn known_jobs<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<MaintenanceJob>, D::Error> {
    let ids = Vec::<Value>::deserialize(d)?;
    Ok(ids
        .into_iter()
        .filter_map(|id| serde_json::from_value::<MaintenanceJob>(id).ok())
        .filter(|job| !job.always_scheduled())
        .collect())
}

/// How finished jobs reach the Arrs (`infinidysk-lab:docs/strm-support-proposal.md` §4).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(default)]
pub struct Imports {
    pub strategy: ImportStrategy,
    /// STRM mode: where each job's STRM files are written for the Arrs to import.
    pub strm_dir: String,
    /// Signs STRM playback URLs, one key per item.
    pub strm_key: Secret,
    /// Folders holding the Arrs' libraries, walked when pointers change form.
    pub library_dirs: Vec<LibraryDir>,
}

/// A folder of an Arr's library.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(from = "StoredLibraryDir")]
pub struct LibraryDir {
    /// As seen from here.
    pub path: String,
    /// As the Arrs see it; empty when that is `path`.
    pub arr_path: String,
}

/// Builds before `arr_path` stored a bare path string.
#[derive(Deserialize)]
#[serde(untagged)]
enum StoredLibraryDir {
    Path(String),
    Dir {
        #[serde(default)]
        path: String,
        #[serde(default)]
        arr_path: String,
    },
}

impl From<StoredLibraryDir> for LibraryDir {
    fn from(stored: StoredLibraryDir) -> Self {
        match stored {
            StoredLibraryDir::Path(path) => Self {
                path,
                arr_path: String::new(),
            },
            StoredLibraryDir::Dir { path, arr_path } => Self { path, arr_path },
        }
    }
}

impl LibraryDir {
    #[must_use]
    pub fn arr_path(&self) -> &str {
        if self.arr_path.is_empty() {
            &self.path
        } else {
            &self.arr_path
        }
    }
}

impl Default for Imports {
    fn default() -> Self {
        Self {
            strategy: ImportStrategy::default(),
            strm_dir: "/data/completed-downloads".to_owned(),
            strm_key: Secret::default(),
            library_dirs: Vec::new(),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum ImportStrategy {
    /// Symlinks into the mount, for Plex and anything else on the mount host.
    #[default]
    Symlinks,
    /// STRM files with playback URLs, for Emby, Jellyfin and Kodi without the mount.
    Strm,
}

/// Import queue choices; everything else is fixed by `infinidysk-lab:docs/import-policy.md`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(default)]
pub struct Queue {
    /// Jobs importing at once, 1 to 10.
    pub concurrency: u8,
    /// Filename globs (`*`, `?`) dropped from imports on top of the built-in list.
    pub extra_blocklist: Vec<String>,
    /// Days an NZB is kept after nothing uses it anymore; 0 deletes it at once.
    pub nzb_retention_days: u32,
}

impl Default for Queue {
    fn default() -> Self {
        Self {
            concurrency: 2,
            extra_blocklist: Vec::new(),
            nzb_retention_days: 30,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(default)]
pub struct Network {
    /// Reverse proxies (addresses or CIDR ranges) whose `X-Forwarded-For` names the
    /// client; every local range by default.
    pub trusted_proxies: Vec<String>,
    /// URL Arrs and browsers use to reach this app, such as the reverse-proxy address;
    /// empty when not set.
    pub public_url: String,
    /// Cap on the total download speed from all providers together; `None` for no
    /// limit. Serving files to players is not limited.
    pub download_limit_mb_per_s: Option<u32>,
    /// SOCKS5 proxy for every Usenet provider connection.
    pub provider_proxy: ProviderProxy,
}

/// The SOCKS5 proxy every Usenet provider connection goes through while `enabled`, at
/// every priority level. It looks up provider names itself. Other traffic, such as Arr
/// and webhook calls, never uses it. A configured proxy that fails is never bypassed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(default)]
pub struct ProviderProxy {
    pub enabled: bool,
    /// Host name or IP address of the proxy.
    pub host: String,
    pub port: u16,
    /// Proxy login; empty for none. SOCKS5 sends it to the proxy unencrypted.
    pub username: String,
    pub password: Secret,
}

/// The usual SOCKS port.
const PROXY_DEFAULT_PORT: u16 = 1080;

impl Default for ProviderProxy {
    fn default() -> Self {
        Self {
            enabled: false,
            host: String::new(),
            port: PROXY_DEFAULT_PORT,
            username: String::new(),
            password: Secret::default(),
        }
    }
}

impl ProviderProxy {
    /// The proxy provider connections take; `None` while it is off.
    pub(crate) const fn route(&self) -> Option<&Self> {
        if self.enabled { Some(self) } else { None }
    }

    /// Where a saved password goes: the host, compared without case, and the port.
    pub(crate) fn destination(&self) -> (String, u16) {
        (self.host.trim().to_ascii_lowercase(), self.port)
    }

    /// Trims and checks each field on its own, on or off.
    pub(crate) fn check_values(&mut self) -> Result<(), Error> {
        self.host = self.host.trim().to_owned();
        self.username = self.username.trim().to_owned();
        if !self.host.is_empty() && !proxy_host_ok(&self.host) {
            return Err(invalid(
                "network.provider_proxy.host",
                "Enter the proxy's host name or IP address, without a scheme or port".to_owned(),
            ));
        }
        if self.port == 0 {
            return Err(invalid(
                "network.provider_proxy.port",
                "Port must be 1 to 65535".to_owned(),
            ));
        }
        // RFC 1929 sends each with a one-byte length.
        if self.username.len() > 255 {
            return Err(invalid(
                "network.provider_proxy.username",
                "The proxy username can be at most 255 bytes".to_owned(),
            ));
        }
        if self.password.0 != MASK && self.password.0.len() > 255 {
            return Err(invalid(
                "network.provider_proxy.password",
                "The proxy password can be at most 255 bytes".to_owned(),
            ));
        }
        Ok(())
    }

    /// What the proxy needs while it is on. Runs after [`Self::check_values`], on the
    /// settings in effect, so a variable that turns it on may rely on a saved host.
    pub(crate) fn validate(&self) -> Result<(), Error> {
        if !self.enabled {
            return Ok(());
        }
        if self.host.is_empty() {
            return Err(invalid(
                "network.provider_proxy.host",
                "Enter the proxy's host name or IP address".to_owned(),
            ));
        }
        if self.username.is_empty() != self.password.0.is_empty() {
            let path = if self.username.is_empty() {
                "network.provider_proxy.username"
            } else {
                "network.provider_proxy.password"
            };
            return Err(invalid(
                path,
                "Enter both a proxy username and password, or neither".to_owned(),
            ));
        }
        Ok(())
    }
}

/// A host name or an IP address, nothing around it. A name may end in one dot.
fn proxy_host_ok(host: &str) -> bool {
    let name = host.trim_suffix('.');
    host.parse::<std::net::IpAddr>().is_ok()
        || (host.len() <= 253
            && !name.split('.').any(str::is_empty)
            && !host.contains(|c: char| {
                c.is_whitespace() || c.is_control() || matches!(c, '/' | '@' | ':' | '[' | ']')
            }))
}

impl Default for Network {
    fn default() -> Self {
        Self {
            trusted_proxies: [
                "127.0.0.0/8",
                "10.0.0.0/8",
                "172.16.0.0/12",
                "192.168.0.0/16",
                "169.254.0.0/16",
                "::1/128",
                "fc00::/7",
                "fe80::/10",
            ]
            .map(str::to_owned)
            .into(),
            public_url: String::new(),
            download_limit_mb_per_s: None,
            provider_proxy: ProviderProxy::default(),
        }
    }
}

/// Health monitoring choices; everything else is fixed by `infinidysk-lab:docs/health-policy.md`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(default)]
#[allow(clippy::struct_excessive_bools, reason = "independent user toggles")]
pub struct Health {
    /// Run routine checks. Rechecks, playback reports and repairs run regardless.
    pub enabled: bool,
    /// Share of segments each health check probes, 5 to 100; at least 5 segments.
    pub check_percent: u8,
    /// Share of segments an import probes, 5 to 100; at least 5 segments.
    pub import_check_percent: u8,
    /// Ask the Arr that imported a broken file for a replacement.
    pub auto_repair: bool,
    /// Keep serving files with a few small gaps instead of replacing them.
    pub degraded_tolerance: bool,
    /// What happens to a broken file not imported by an Arr.
    pub unowned_action: UnownedAction,
    /// Analyze each good media file once with ffprobe, when it is installed.
    pub media_probe: bool,
}

impl Default for Health {
    fn default() -> Self {
        Self {
            enabled: true,
            check_percent: infinidysk_core::media::SAMPLE_PERCENT,
            import_check_percent: infinidysk_core::media::SAMPLE_PERCENT,
            auto_repair: true,
            degraded_tolerance: true,
            unowned_action: UnownedAction::Delete,
            media_probe: true,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum UnownedAction {
    #[default]
    Delete,
    ActionNeeded,
}

/// How we work with the Arr instances; the rules are fixed by `infinidysk-lab:docs/import-policy.md` §10.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(default)]
pub struct ArrOptions {
    /// Clear downloads whose import is stuck for a known reason from the Arr queues.
    pub queue_management: bool,
}

impl Default for ArrOptions {
    fn default() -> Self {
        Self {
            queue_management: true,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(default)]
pub struct Metrics {
    /// Serve Prometheus metrics at `/metrics`, behind the admin API key
    /// (`Authorization: Bearer <key>`).
    pub prometheus: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(default)]
pub struct Sab {
    pub api_key: Secret,
    pub categories: Vec<String>,
    /// Category for NZBs submitted without one, or with `*`.
    pub manual_category: String,
}

impl Default for Sab {
    fn default() -> Self {
        Self {
            api_key: Secret::default(),
            categories: ["audio", "software", "tv", "movies"]
                .map(str::to_owned)
                .into(),
            manual_category: "uncategorized".to_owned(),
        }
    }
}

impl Sab {
    /// Categories offered to download clients: the manual category first.
    pub fn categories(&self) -> impl Iterator<Item = &str> {
        std::iter::once(self.manual_category.as_str())
            .chain(self.categories.iter().map(String::as_str))
            .map(str::trim)
            .filter(|c| !c.is_empty())
    }
}

/// Sign-in choices and admin API secrets; the admin login itself lives in the accounts table.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(default)]
pub struct Auth {
    /// `X-Api-Key` for scripts calling the admin API; separate from the SAB key.
    pub api_key: Secret,
    /// Signs UI session cookies; changing it logs everyone out.
    pub session_key: Secret,
    /// Who must sign in to the web UI and admin API.
    pub mode: AuthMode,
    /// Sign in with the admin username and password. Turning it off takes effect only
    /// while SSO is set up.
    pub local_login: bool,
    /// Single sign-on through one OIDC provider.
    pub oidc: Oidc,
}

impl Default for Auth {
    fn default() -> Self {
        Self {
            api_key: Secret::default(),
            session_key: Secret::default(),
            mode: AuthMode::default(),
            local_login: true,
            oidc: Oidc::default(),
        }
    }
}

impl Auth {
    /// Username and password sign-in is accepted; always while SSO is off.
    #[must_use]
    pub fn password_login(&self) -> bool {
        self.local_login || !self.oidc.enabled()
    }
}

/// SSO through one OIDC provider; on while `issuer` is set.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(default)]
pub struct Oidc {
    /// Issuer URL exactly as the provider publishes it; empty turns SSO off.
    pub issuer: String,
    pub client_id: String,
    pub client_secret: Secret,
    /// Callback registered at the provider. Empty means `network.public_url`, else the
    /// address the browser used, plus `/auth/oidc/callback`.
    pub redirect_uri: String,
    /// Space-separated; `openid` is always requested.
    pub scopes: String,
    /// ID-token claim shown as the username; then `preferred_username`, `email`, `sub`.
    pub username_claim: String,
    /// Shown on the sign-in page as "Sign in with <name>"; empty shows `SSO`.
    pub display_name: String,
}

impl Default for Oidc {
    fn default() -> Self {
        Self {
            issuer: String::new(),
            client_id: String::new(),
            client_secret: Secret::default(),
            redirect_uri: String::new(),
            scopes: "openid profile email".to_owned(),
            username_claim: "preferred_username".to_owned(),
            display_name: String::new(),
        }
    }
}

impl Oidc {
    #[must_use]
    pub fn enabled(&self) -> bool {
        !self.issuer.is_empty()
    }

    /// The provider name the sign-in page shows.
    #[must_use]
    pub fn display_name(&self) -> &str {
        if self.display_name.is_empty() {
            "SSO"
        } else {
            &self.display_name
        }
    }

    /// Trims the fields and checks the ones that are valid or not on their own: the
    /// display name, and the issuer when one is set (it turns SSO on).
    fn check_values(&mut self) -> Result<(), Error> {
        self.issuer = self.issuer.trim().to_owned();
        self.client_id = self.client_id.trim().to_owned();
        self.redirect_uri = self.redirect_uri.trim().to_owned();
        self.username_claim = self.username_claim.trim().to_owned();
        self.display_name = self
            .display_name
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        self.scopes = self.scopes.split_whitespace().collect::<Vec<_>>().join(" ");
        if self.display_name.chars().count() > MAX_DISPLAY_NAME
            || self.display_name.chars().any(char::is_control)
        {
            return Err(invalid(
                "auth.oidc.display_name",
                format!("Display name must be plain text of at most {MAX_DISPLAY_NAME} characters"),
            ));
        }
        if self.enabled() && !issuer_ok(&self.issuer) {
            return Err(invalid(
                "auth.oidc.issuer",
                "Issuer must be an https:// address without a query (http:// only on this machine)"
                    .to_owned(),
            ));
        }
        Ok(())
    }

    /// Trims and checks every field.
    pub(crate) fn validate(&mut self) -> Result<(), Error> {
        self.check_values()?;
        self.check_required()
    }

    /// The fields SSO needs, checked only while it is on, so clearing the issuer alone
    /// always turns SSO off. Runs after [`Self::check_values`].
    fn check_required(&self) -> Result<(), Error> {
        if !self.enabled() {
            return Ok(());
        }
        if self.client_id.is_empty() {
            return Err(invalid(
                "auth.oidc.client_id",
                "SSO needs the client ID from your identity provider".to_owned(),
            ));
        }
        if self.client_secret.0.is_empty() {
            return Err(invalid(
                "auth.oidc.client_secret",
                "SSO needs the client secret from your identity provider".to_owned(),
            ));
        }
        if !self.redirect_uri.is_empty() && !redirect_ok(&self.redirect_uri) {
            return Err(invalid(
                "auth.oidc.redirect_uri",
                "Redirect URI must be an http:// or https:// address without a fragment".to_owned(),
            ));
        }
        Ok(())
    }
}

/// Fits the sign-in button on a phone screen.
const MAX_DISPLAY_NAME: usize = 40;

/// `https://`, or `http://` to this machine ([`crate::oidc::secure`]), with no query or
/// fragment. The trailing slash stays: discovery compares the issuer exactly.
fn issuer_ok(issuer: &str) -> bool {
    reqwest::Url::parse(issuer).is_ok_and(|u| {
        crate::oidc::secure(u.scheme(), u.host_str().unwrap_or_default())
            && u.query().is_none()
            && u.fragment().is_none()
    })
}

fn redirect_ok(uri: &str) -> bool {
    reqwest::Url::parse(uri).is_ok_and(|u| {
        matches!(u.scheme(), "http" | "https") && u.host_str().is_some() && u.fragment().is_none()
    })
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum AuthMode {
    #[default]
    Required,
    /// Clients on loopback, private or link-local addresses skip sign-in.
    Local,
    Disabled,
}

/// `WebDAV` login, separate from the UI login.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(default)]
pub struct WebDav {
    pub user: String,
    pub password: Secret,
    /// `downloadKey` that `/view` links must carry.
    pub download_key: Secret,
}

impl Default for WebDav {
    fn default() -> Self {
        Self {
            user: "admin".to_owned(),
            password: Secret::default(),
            download_key: Secret::default(),
        }
    }
}

/// The RC server of an external rclone mount of the `WebDAV` root, told to forget cached
/// directory listings when they change. Applies after a restart.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(default)]
pub struct RcloneRc {
    pub enabled: bool,
    /// Base URL of the RC server: `https://`, or `http://` on loopback.
    pub url: String,
    /// The mounted VFS as rclone names it (e.g. `library:`); empty when it serves one.
    pub fs: String,
    pub user: String,
    pub password: Secret,
}

impl RcloneRc {
    /// The `vfs/forget` endpoint below [`Self::url`].
    pub(crate) fn forget_url(&self) -> Result<reqwest::Url, Error> {
        let bad = || {
            invalid(
                "rclone_rc.url",
                "Enter the RC base URL: HTTPS, or HTTP on loopback, without credentials, \
                 query, or fragment"
                    .to_owned(),
            )
        };
        let mut url = reqwest::Url::parse(&self.url).map_err(|_| bad())?;
        let host = url.host_str().ok_or_else(bad)?;
        if !crate::oidc::secure(url.scheme(), host)
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err(bad());
        }
        url.path_segments_mut()
            .map_err(|()| bad())?
            .pop_if_empty()
            .push("vfs")
            .push("forget");
        Ok(url)
    }

    /// Trims the fields and checks a URL that is set, whether or not RC is on.
    fn check_values(&mut self) -> Result<(), Error> {
        for field in [&mut self.url, &mut self.fs, &mut self.user] {
            *field = field.trim().to_owned();
        }
        if !self.url.is_empty() {
            self.forget_url()?;
        }
        Ok(())
    }

    /// The fields RC needs while it is on. Runs after [`Self::check_values`].
    fn validate(&self) -> Result<(), Error> {
        if !self.enabled {
            return Ok(());
        }
        if self.url.is_empty() {
            self.forget_url()?;
        }
        if self.user.contains(':') {
            return Err(invalid(
                "rclone_rc.user",
                "RC username must not contain a colon".to_owned(),
            ));
        }
        if self.user.is_empty() != self.password.0.is_empty() {
            let path = if self.user.is_empty() {
                "rclone_rc.user"
            } else {
                "rclone_rc.password"
            };
            return Err(invalid(
                path,
                "Enter both an RC username and password, or neither".to_owned(),
            ));
        }
        Ok(())
    }

    /// Scheme, host and port of a parseable RC URL.
    fn origin(url: &str) -> Option<reqwest::Url> {
        let mut url = reqwest::Url::parse(url.trim()).ok()?;
        url.set_path("");
        url.set_query(None);
        url.set_fragment(None);
        Some(url)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(default)]
pub struct Mount {
    /// Where the tree is mounted, as Sonarr/Radarr see it; completed downloads are reported
    /// under `<dir>/completed-symlinks`.
    pub dir: String,
    /// Serve the built-in FUSE mount at `dir`. Off leaves `dir` to an external mount.
    pub fuse: bool,
    /// Media files on the mount report 1970 dates, matching an rclone mount that used
    /// `--no-modtime`, so media servers that stored those dates do not rescan.
    pub epoch_times: bool,
}

impl Default for Mount {
    fn default() -> Self {
        Self {
            dir: "/mnt/infinidysk".to_owned(),
            fuse: true,
            epoch_times: false,
        }
    }
}

/// Streaming and cache tuning: a preset, plus overrides (`None` takes the preset's value).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(default)]
pub struct Performance {
    pub preset: Preset,
    /// Bytes each open file fetches ahead of the reader.
    pub read_ahead_mb: Option<u32>,
    pub memory_cache_enabled: Option<bool>,
    pub memory_cache_mb: Option<u32>,
    pub disk_cache_enabled: Option<bool>,
    pub disk_cache_dir: Option<String>,
    pub disk_cache_gb: Option<u32>,
    pub disk_cache_max_age_hours: Option<u32>,
    /// Decoded bytes all open files together may hold in flight.
    pub read_ahead_memory_mb: Option<u32>,
    pub fuse_max_readahead_kb: Option<u32>,
    pub fuse_max_background: Option<u16>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum Preset {
    #[default]
    Balanced,
    MaxPlayback,
    LowResources,
}

/// Concrete performance values: a preset with its overrides applied.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, ToSchema)]
pub struct Tuning {
    pub read_ahead_mb: u32,
    pub memory_cache_enabled: bool,
    pub memory_cache_mb: u32,
    pub disk_cache_enabled: bool,
    pub disk_cache_dir: String,
    pub disk_cache_gb: u32,
    pub disk_cache_max_age_hours: u32,
    pub read_ahead_memory_mb: u32,
    pub fuse_max_readahead_kb: u32,
    pub fuse_max_background: u16,
}

impl Preset {
    pub const ALL: [Self; 3] = [Self::Balanced, Self::MaxPlayback, Self::LowResources];

    #[must_use]
    pub fn tuning(self) -> Tuning {
        // Read-ahead memory = read-ahead x streams at full depth (10, ~13, 5).
        let (read_ahead_mb, memory_cache_mb, read_ahead_memory_mb, fuse_kb, fuse_background) =
            match self {
                Self::Balanced => (60, 600, 600, 5000, 64),
                Self::MaxPlayback => (150, 1250, 2000, 10_000, 128),
                Self::LowResources => (20, 150, 100, 1250, 32),
            };
        Tuning {
            read_ahead_mb,
            memory_cache_enabled: true,
            memory_cache_mb,
            disk_cache_enabled: false,
            disk_cache_dir: DEFAULT_CACHE_DIR.to_owned(),
            disk_cache_gb: 25,
            disk_cache_max_age_hours: 168,
            read_ahead_memory_mb,
            fuse_max_readahead_kb: fuse_kb,
            fuse_max_background: fuse_background,
        }
    }
}

impl Performance {
    #[must_use]
    pub fn effective(&self) -> Tuning {
        let base = self.preset.tuning();
        Tuning {
            read_ahead_mb: self.read_ahead_mb.unwrap_or(base.read_ahead_mb),
            memory_cache_enabled: self
                .memory_cache_enabled
                .unwrap_or(base.memory_cache_enabled),
            memory_cache_mb: self.memory_cache_mb.unwrap_or(base.memory_cache_mb),
            disk_cache_enabled: self.disk_cache_enabled.unwrap_or(base.disk_cache_enabled),
            disk_cache_dir: self.disk_cache_dir.clone().unwrap_or(base.disk_cache_dir),
            disk_cache_gb: self.disk_cache_gb.unwrap_or(base.disk_cache_gb),
            disk_cache_max_age_hours: self
                .disk_cache_max_age_hours
                .unwrap_or(base.disk_cache_max_age_hours),
            read_ahead_memory_mb: self
                .read_ahead_memory_mb
                .unwrap_or(base.read_ahead_memory_mb),
            fuse_max_readahead_kb: self
                .fuse_max_readahead_kb
                .unwrap_or(base.fuse_max_readahead_kb),
            fuse_max_background: self.fuse_max_background.unwrap_or(base.fuse_max_background),
        }
    }

    fn reset_invalid(&mut self) {
        let p = self.preset.tuning();
        reset_override(
            "performance.read_ahead_mb",
            &mut self.read_ahead_mb,
            &READ_AHEAD_MB,
            p.read_ahead_mb,
        );
        reset_override(
            "performance.memory_cache_mb",
            &mut self.memory_cache_mb,
            &MEMORY_CACHE_MB,
            p.memory_cache_mb,
        );
        reset_override(
            "performance.disk_cache_gb",
            &mut self.disk_cache_gb,
            &DISK_CACHE_GB,
            p.disk_cache_gb,
        );
        reset_override(
            "performance.disk_cache_max_age_hours",
            &mut self.disk_cache_max_age_hours,
            &DISK_CACHE_MAX_AGE_HOURS,
            p.disk_cache_max_age_hours,
        );
        reset_override(
            "performance.read_ahead_memory_mb",
            &mut self.read_ahead_memory_mb,
            &READ_AHEAD_MEMORY_MB,
            p.read_ahead_memory_mb,
        );
        reset_override(
            "performance.fuse_max_readahead_kb",
            &mut self.fuse_max_readahead_kb,
            &FUSE_MAX_READAHEAD_KB,
            p.fuse_max_readahead_kb,
        );
        reset_override(
            "performance.fuse_max_background",
            &mut self.fuse_max_background,
            &FUSE_MAX_BACKGROUND,
            p.fuse_max_background,
        );
    }

    /// The ranges of the effective tuning. A preset's own values are always in range, so
    /// this fails only on a value that is set, whichever preset is saved.
    fn check_ranges(&self) -> Result<(), Error> {
        let t = self.effective();
        check(
            "performance.read_ahead_mb",
            "Read-ahead",
            t.read_ahead_mb,
            &READ_AHEAD_MB,
        )?;
        check(
            "performance.memory_cache_mb",
            "Memory cache size",
            t.memory_cache_mb,
            &MEMORY_CACHE_MB,
        )?;
        check(
            "performance.disk_cache_gb",
            "Disk cache size",
            t.disk_cache_gb,
            &DISK_CACHE_GB,
        )?;
        check(
            "performance.disk_cache_max_age_hours",
            "Disk cache max age",
            t.disk_cache_max_age_hours,
            &DISK_CACHE_MAX_AGE_HOURS,
        )?;
        check(
            "performance.read_ahead_memory_mb",
            "Read-ahead memory",
            t.read_ahead_memory_mb,
            &READ_AHEAD_MEMORY_MB,
        )?;
        check(
            "performance.fuse_max_readahead_kb",
            "FUSE max readahead",
            t.fuse_max_readahead_kb,
            &FUSE_MAX_READAHEAD_KB,
        )?;
        check(
            "performance.fuse_max_background",
            "FUSE max background",
            t.fuse_max_background,
            &FUSE_MAX_BACKGROUND,
        )
    }

    /// The disk cache folder, checked against the mount. [`Self::check_ranges`] runs in
    /// [`Settings::check_values`].
    fn validate(&self, mount_dir: &str, default_cache_dir: &str) -> Result<(), Error> {
        let cache_dir = self.disk_cache_dir.as_deref().unwrap_or(default_cache_dir);
        let dir = std::path::Path::new(cache_dir);
        if !dir.is_absolute() {
            return Err(invalid(
                "performance.disk_cache_dir",
                "Disk cache dir must be an absolute path".to_owned(),
            ));
        }
        if dir.starts_with(mount_dir) {
            return Err(invalid(
                "performance.disk_cache_dir",
                "Disk cache dir must be outside the mount dir".to_owned(),
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(default)]
pub struct Provider {
    /// Stable across edits, so masked secrets can be matched back.
    pub id: Uuid,
    pub name: String,
    /// Catalog profile id. When set, `port` and `backbone` come from the profile server
    /// named by `hostname` (its first server when empty).
    pub profile: Option<String>,
    pub hostname: String,
    pub port: u16,
    pub tls: bool,
    pub username: String,
    pub password: Secret,
    pub max_connections: u16,
    /// BODY requests in flight per connection, `1..=16`; Auto-Tune Pipeline sets it.
    pub pipeline_depth: u8,
    /// Same number = one pool; higher numbers are asked only after lower ones miss.
    pub priority: u32,
    /// Catalog backbone id; a custom provider without one is its own group.
    pub backbone: Option<String>,
    /// Download cap; once used up, requests go to other providers until it resets.
    pub quota: Option<Quota>,
    pub enabled: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct Quota {
    /// Decimal gigabytes (10^9 bytes), as providers sell them.
    pub gb: u32,
    pub period: QuotaPeriod,
    /// Monthly: the day of the month usage resets, `1..=31`, at 00:00 UTC; shorter
    /// months reset on their last day.
    #[serde(default = "first_day")]
    pub reset_day: u8,
}

const fn first_day() -> u8 {
    1
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum QuotaPeriod {
    Monthly,
    /// A prepaid block: resets only by hand.
    Block,
}

impl Default for Provider {
    fn default() -> Self {
        Self {
            id: Uuid::now_v7(),
            name: String::new(),
            profile: None,
            hostname: String::new(),
            port: 563,
            tls: true,
            username: String::new(),
            password: Secret::default(),
            max_connections: 10,
            pipeline_depth: 4,
            priority: 0,
            backbone: None,
            quota: None,
            enabled: true,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ArrInstance {
    #[serde(default = "Uuid::now_v7")]
    pub id: Uuid,
    pub name: String,
    pub profile: ArrProfile,
    pub url: String,
    pub api_key: Secret,
    #[serde(default = "enabled")]
    pub enabled: bool,
}

const fn enabled() -> bool {
    true
}

/// Arr-specific behavior hangs off this, so new Arr types are additive.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum ArrProfile {
    Sonarr,
    Radarr,
    Lidarr,
    Chaptarr,
    Whisparr,
    Sportarr,
}

impl Settings {
    /// A copy safe to return from the API or log: every non-empty secret is [`MASK`].
    #[must_use]
    pub fn masked(&self) -> Self {
        let mut out = self.clone();
        out.sab.api_key = out.sab.api_key.masked();
        out.auth.api_key = out.auth.api_key.masked();
        out.auth.session_key = out.auth.session_key.masked();
        out.auth.oidc.client_secret = out.auth.oidc.client_secret.masked();
        out.webdav.password = out.webdav.password.masked();
        out.webdav.download_key = out.webdav.download_key.masked();
        out.rclone_rc.password = out.rclone_rc.password.masked();
        out.network.provider_proxy.password = out.network.provider_proxy.password.masked();
        out.imports.strm_key = out.imports.strm_key.masked();
        for p in &mut out.providers {
            p.password = p.password.masked();
        }
        for a in &mut out.arr_instances {
            a.api_key = a.api_key.masked();
        }
        out
    }

    /// Replaces [`MASK`] placeholders with the secrets in `current`.
    fn restore_secrets(&mut self, current: &Self) {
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
        for p in &mut self.providers {
            if let Some(c) = current.providers.iter().find(|c| c.id == p.id) {
                p.password.restore(&c.password);
            }
        }
        for a in &mut self.arr_instances {
            if let Some(c) = current.arr_instances.iter().find(|c| c.id == a.id) {
                a.api_key.restore(&c.api_key);
            }
        }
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
        for (i, a) in self.arr_instances.iter().enumerate() {
            if !ids.insert(a.id) {
                return Err(invalid(
                    "arr_instances",
                    format!("Duplicate Arr instance id {}", a.id),
                ));
            }
            a.validate(&ArrInstance::label(i))?;
        }
        Ok(())
    }
}

impl Provider {
    /// Names the provider at `index` in messages by its list position. The name and
    /// hostname are user input that can carry credentials, so messages leave them out.
    pub(crate) fn label(index: usize) -> String {
        format!("provider {}", index + 1)
    }

    /// Checks the provider and fills `port`, `backbone` and `name` from its profile.
    /// `label` names it in errors; see [`Provider::label`].
    pub(crate) fn resolve(&mut self, label: &str) -> Result<(), Error> {
        const P: &str = "providers";
        check(
            P,
            &format!("{label}: max connections"),
            self.max_connections,
            &MAX_CONNECTIONS,
        )?;
        check(
            P,
            &format!("{label}: pipeline depth"),
            self.pipeline_depth,
            &PIPELINE_DEPTH,
        )?;
        if let Some(quota) = &self.quota {
            check(P, &format!("{label}: quota GB"), quota.gb, &QUOTA_GB)?;
            check(
                P,
                &format!("{label}: quota reset day"),
                quota.reset_day,
                &RESET_DAY,
            )?;
        }
        if let Some(id) = &self.profile {
            let profile = catalog::profile(id)
                .ok_or_else(|| invalid(P, format!("{label}: unknown catalog profile")))?;
            let server = if self.hostname.is_empty() {
                profile.servers.first()
            } else {
                profile
                    .servers
                    .iter()
                    .find(|s| s.hostname.eq_ignore_ascii_case(&self.hostname))
            }
            .ok_or_else(|| {
                invalid(
                    P,
                    format!("{label}: hostname is not a {} server", profile.name),
                )
            })?;
            server.hostname.clone_into(&mut self.hostname);
            self.port = server.port;
            self.backbone = Some(server.backbone.to_owned());
            if self.name.is_empty() {
                profile.name.clone_into(&mut self.name);
            }
        } else {
            if self.hostname.is_empty()
                || self
                    .hostname
                    .contains(|c: char| c.is_whitespace() || c == '/' || c == '@')
            {
                return Err(invalid(P, format!("{label}: invalid hostname")));
            }
            check(P, &format!("{label}: port"), self.port, &PORT)?;
            if let Some(b) = &self.backbone
                && catalog::backbone(b).is_none()
            {
                return Err(invalid(
                    P,
                    format!("{label}: unknown backbone; pick one from the catalog or none"),
                ));
            }
            if self.name.is_empty() {
                self.name.clone_from(&self.hostname);
            }
        }
        Ok(())
    }
}

impl ArrInstance {
    /// Names the Arr instance at `index` in messages by its list position; its name is
    /// user input that can carry credentials.
    pub(crate) fn label(index: usize) -> String {
        format!("Arr instance {}", index + 1)
    }

    /// `label` names the instance in errors; see [`ArrInstance::label`].
    pub(crate) fn validate(&self, label: &str) -> Result<(), Error> {
        const A: &str = "arr_instances";
        if self.name.trim().is_empty() {
            return Err(invalid(A, "Arr instance name must not be empty".to_owned()));
        }
        let rest = self
            .url
            .strip_prefix("https://")
            .or_else(|| self.url.strip_prefix("http://"));
        if rest.is_none_or(str::is_empty) {
            return Err(invalid(
                A,
                format!("{label}: URL must start with http:// or https://"),
            ));
        }
        if self.api_key.0.is_empty() {
            return Err(invalid(A, format!("{label}: API key is required")));
        }
        Ok(())
    }
}

/// One setting an `INFINIDYSK__…` variable fixes.
#[derive(Clone)]
pub(crate) struct Override {
    path: Vec<String>,
    value: Value,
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
    for (name, raw) in vars {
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
        if let [list] = &path[..]
            && matches!(list.as_str(), "providers" | "arr_instances")
            && let Some(entries) = value.as_array_mut()
        {
            resolve_env_ids(list, entries)?;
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
        let dropped = o
            .value
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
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
        let fields: &[&str] = if list == "providers" {
            &["name", "profile", "hostname"]
        } else {
            &["name"]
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
        let mut stored = Map::new();
        for (key, value) in db.config().await? {
            stored.insert(key, serde_json::from_str(&value)?);
        }
        let settings = effective(&stored, &env, &default_cache_dir)?;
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
            self.save(next).await?;
        }
        Ok(())
    }

    /// Dotted paths fixed by environment variables.
    pub fn locked(&self) -> impl Iterator<Item = String> + '_ {
        self.env.iter().map(|o| o.path.join("."))
    }

    fn env_sets<const N: usize>(&self, path: [&str; N]) -> bool {
        env_sets(&self.env, path)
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
        new.restore_secrets(&self.settings);
        new.validate_in(&self.default_cache_dir)?;
        let mut tree = serde_json::to_value(&new)?;
        let current = serde_json::to_value(&self.settings)?;
        let stored = Value::Object(self.stored.clone());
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

fn effective(
    stored: &Map<String, Value>,
    env: &[Override],
    default_cache_dir: &str,
) -> Result<Settings, Error> {
    let defaults = serde_json::to_value(Settings::default())?;
    let mut tree = defaults.clone();
    merge(&mut tree, Value::Object(stored.clone()));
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
    settings.validate_in(default_cache_dir)?;
    check_rc_url_override(stored, env, &settings.rclone_rc)?;
    check_proxy_override(stored, env, &settings.network.provider_proxy)?;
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
                    error,
                    Error::Invalid {
                        path: "maintenance.window",
                        ..
                    }
                ),
                "{error}"
            );
        }
        // The saved start can differ, so the comparison waits for the saved settings.
        supplied(&[("INFINIDYSK__MAINTENANCE__WINDOW__END", "03:00")]).unwrap();
    }
}
