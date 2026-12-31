//! Source-neutral settings carried over by any importer (C# 1.x, altmount, or future
//! sources). The binary maps these once into `crate::config::Settings`.

use uuid::Uuid;

/// A Usenet provider from an imported install. No `Debug`: it holds the password.
pub struct Provider {
    /// Stable provider id when the source has a UUID; nil mints a new one.
    pub provider_id: Uuid,
    pub kind: ProviderKind,
    pub host: String,
    pub port: i64,
    pub use_ssl: bool,
    pub skip_tls_verification: bool,
    pub user: String,
    pub pass: String,
    pub max_connections: i64,
    pub priority: i64,
    pub pipelining_depth: Option<i64>,
    pub nickname: Option<String>,
    pub storage_group: String,
    pub byte_limit: Option<i64>,
    /// Bytes already counted against `byte_limit` in the source install.
    pub quota_used: u64,
    /// Quota reset period in hours when the source specifies one (e.g. ~720h = monthly).
    pub quota_period_hours: Option<i64>,
    /// Per-provider proxy URL (dropped with a note: infinidysk uses one app-wide SOCKS5 proxy).
    pub proxy_url: Option<String>,
    /// Per-provider retention limit in days (dropped with a note).
    pub retention_days: Option<i64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProviderKind {
    Disabled,
    /// Shares the load with the other pooled providers.
    Pooled,
    /// Asked only after the pooled providers miss.
    Backup,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArrKind {
    Radarr,
    Sonarr,
    Lidarr,
    Chaptarr,
    Whisparr,
    Sportarr,
}

/// An Arr instance from an imported install. No `Debug`: it holds the API key.
pub struct ArrInstance {
    pub name: Option<String>,
    pub host: String,
    pub api_key: String,
    pub enabled: bool,
}

/// A debrid login from an imported install. No `Debug`: it holds the token.
#[derive(Clone)]
pub struct DebridAccount {
    /// The same in every attempt of one import, because files that an earlier attempt wrote
    /// name it.
    pub id: Uuid,
    pub service: DebridService,
    pub name: String,
    pub token: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DebridService {
    TorBox,
    RealDebrid,
}

/// An Arr that added torrents through an imported install, and needs a login here.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TorrentClient {
    pub name: String,
    /// The [`DebridAccount`] its torrents went to; `None` when that is not clear.
    pub account: Option<Uuid>,
}
