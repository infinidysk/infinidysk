//! The keys of altmount's `config.yaml` the importer reads. altmount writes the file, so
//! unknown keys are ignored and missing ones take altmount's defaults.
//!
//! Credential-bearing structs intentionally omit `Debug` so secrets are never logged.

use serde::Deserialize;
use uuid::Uuid;

use crate::model::{ArrInstance, ArrKind, Provider, ProviderKind};

/// altmount's defaults for a Docker install, where its config folder is `/config`.
const DEFAULT_DATABASE: &str = "/config/altmount.db";
const DEFAULT_METADATA: &str = "/config/metadata";
const DEFAULT_WEBDAV_PORT: u16 = 8080;

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct Config {
    pub webdav: WebDav,
    pub api: Api,
    pub database: Database,
    pub metadata: Metadata,
    pub import: Import,
    pub health: Health,
    pub fuse: Fuse,
    pub mount_path: String,
    pub mount_type: String,
    pub sabnzbd: Sabnzbd,
    pub arrs: Arrs,
    pub par2_repair: Par2Repair,
    pub providers: Vec<ProviderConfig>,
}

/// No `Debug`: holds the `WebDAV` password.
#[derive(Default, Deserialize)]
#[serde(default)]
pub struct WebDav {
    pub port: u16,
    pub user: String,
    pub password: String,
    pub host: String,
}

/// No `Debug`: holds the optional API key override.
#[derive(Default, Deserialize)]
#[serde(default)]
pub struct Api {
    pub key_override: String,
}

/// No `Debug`: `dsn` holds PostgreSQL credentials.
#[derive(Default, Deserialize)]
#[serde(default)]
pub struct Database {
    /// `sqlite` (also when empty) or `postgres`.
    #[serde(rename = "type")]
    pub kind: String,
    pub path: String,
    pub dsn: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Metadata {
    pub root_path: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Import {
    /// `NONE`, `SYMLINK` or `STRM`.
    #[serde(rename = "import_strategy")]
    pub strategy: String,
    #[serde(rename = "import_dir")]
    pub dir: Option<String>,
    pub max_processor_workers: Option<i64>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Health {
    pub enabled: Option<bool>,
    pub library_dir: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Fuse {
    pub mount_path: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Sabnzbd {
    pub complete_dir: String,
    pub categories: Vec<SabCategory>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct SabCategory {
    pub name: String,
    pub dir: String,
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct Arrs {
    #[serde(rename = "radarr_instances")]
    pub radarr: Vec<ArrConfig>,
    #[serde(rename = "sonarr_instances")]
    pub sonarr: Vec<ArrConfig>,
    #[serde(rename = "lidarr_instances")]
    pub lidarr: Vec<ArrConfig>,
    #[serde(rename = "readarr_instances")]
    pub readarr: Vec<ArrConfig>,
    #[serde(rename = "whisparr_instances")]
    pub whisparr: Vec<ArrConfig>,
    #[serde(rename = "sportarr_instances")]
    pub sportarr: Vec<ArrConfig>,
}

/// No `Debug`: holds the Arr API key.
#[derive(Default, Deserialize)]
#[serde(default)]
pub struct ArrConfig {
    pub name: String,
    pub url: String,
    pub api_key: String,
    pub enabled: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Par2Repair {
    /// Empty means `patches` under the metadata root.
    pub patch_dir: String,
}

/// An altmount NNTP provider. No `Debug`: holds the password and optional proxy URL.
#[derive(Default, Deserialize)]
#[serde(default)]
pub struct ProviderConfig {
    pub id: String,
    pub name: String,
    pub host: String,
    pub port: i64,
    pub username: String,
    pub password: String,
    pub max_connections: i64,
    pub inflight_requests: Option<i64>,
    pub tls: bool,
    pub insecure_tls: bool,
    pub proxy_url: String,
    pub enabled: Option<bool>,
    pub is_backup_provider: Option<bool>,
    pub storage_group: String,
    pub max_article_age_days: Option<i64>,
    pub quota_bytes: Option<i64>,
    pub quota_period_hours: Option<i64>,
}

impl Config {
    pub fn parse(yaml: &str) -> Result<Self, serde_saphyr::Error> {
        serde_saphyr::from_str(yaml)
    }

    /// Whether altmount keeps its database in PostgreSQL.
    #[must_use]
    pub fn postgres(&self) -> bool {
        self.database.kind.eq_ignore_ascii_case("postgres")
    }

    #[must_use]
    pub fn database_path(&self) -> &str {
        non_empty(&self.database.path).unwrap_or(DEFAULT_DATABASE)
    }

    /// The DSN as written: trimming only detects a blank value, because a keyword DSN's
    /// last value may end in an escaped space (`password=p\ `).
    #[must_use]
    pub fn database_dsn(&self) -> Option<&str> {
        let dsn = self.database.dsn.as_str();
        (!dsn.trim().is_empty()).then_some(dsn)
    }

    #[must_use]
    pub fn metadata_root(&self) -> &str {
        non_empty(&self.metadata.root_path).unwrap_or(DEFAULT_METADATA)
    }

    /// Where repaired articles live, as altmount's path.
    #[must_use]
    pub fn patch_dir(&self) -> String {
        non_empty(&self.par2_repair.patch_dir).map_or_else(
            || format!("{}/patches", self.metadata_root().trim_end_matches('/')),
            str::to_owned,
        )
    }

    /// `NONE` when unset, as in altmount.
    #[must_use]
    pub fn strategy(&self) -> &str {
        non_empty(&self.import.strategy).unwrap_or("NONE")
    }

    /// The mount path altmount served (top-level `mount_path`, falling back to `fuse.mount_path`).
    #[must_use]
    pub fn mount_dir(&self) -> &str {
        non_empty(&self.mount_path)
            .or_else(|| non_empty(&self.fuse.mount_path))
            .unwrap_or("")
    }

    /// Origin altmount wrote into `.strm` files (`http://<host>:<port>`).
    #[must_use]
    pub fn strm_origin(&self) -> String {
        let host = non_empty(&self.webdav.host).unwrap_or("localhost");
        let port = if self.webdav.port == 0 {
            DEFAULT_WEBDAV_PORT
        } else {
            self.webdav.port
        };
        format_http_origin(host, port)
    }

    /// Validated public playback URL derived from `webdav.host`/`webdav.port` when a
    /// non-wildcard host was explicitly configured; `None` when unset or an unspecified bind.
    #[must_use]
    pub fn strm_public_url(&self) -> Option<String> {
        let host = non_empty(&self.webdav.host)?;
        let unbracketed = host
            .strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .unwrap_or(host);
        if unbracketed
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_unspecified())
        {
            return None;
        }
        let port = if self.webdav.port == 0 {
            DEFAULT_WEBDAV_PORT
        } else {
            self.webdav.port
        };
        Some(format_http_origin(host, port))
    }

    /// Non-default SABnzbd category names from `sabnzbd.categories`.
    #[must_use]
    pub fn sab_categories(&self) -> Vec<String> {
        let mut out = Vec::new();
        for cat in &self.sabnzbd.categories {
            let Some(name) = non_empty(&cat.name) else {
                continue;
            };
            if name.eq_ignore_ascii_case("default") || name == "*" {
                continue;
            }
            if !out.iter().any(|c: &String| c.eq_ignore_ascii_case(name)) {
                out.push(name.to_owned());
            }
        }
        out
    }

    /// Providers mapped into the source-neutral [`Provider`] model.
    #[must_use]
    pub fn model_providers(&self) -> Vec<Provider> {
        self.model_providers_with_quota(&[])
    }

    /// Providers mapped into the source-neutral [`Provider`] model with per-provider
    /// consumed quota bytes carried over from altmount's `system_stats` table.
    #[must_use]
    pub fn model_providers_with_quota(&self, quota_used: &[u64]) -> Vec<Provider> {
        self.providers
            .iter()
            .enumerate()
            .map(|(i, p)| {
                let kind = if p.enabled == Some(false) {
                    ProviderKind::Disabled
                } else if p.is_backup_provider == Some(true) {
                    ProviderKind::Backup
                } else {
                    ProviderKind::Pooled
                };
                Provider {
                    provider_id: Uuid::nil(),
                    kind,
                    host: p.host.trim().to_owned(),
                    port: p.port,
                    use_ssl: p.tls,
                    skip_tls_verification: p.insecure_tls,
                    user: p.username.clone(),
                    pass: p.password.clone(),
                    max_connections: p.max_connections,
                    priority: i64::from(kind == ProviderKind::Backup),
                    pipelining_depth: p.inflight_requests.filter(|&d| d > 0),
                    nickname: non_empty(&p.name)
                        .or_else(|| non_empty(&p.id))
                        .map(str::to_owned),
                    storage_group: p.storage_group.trim().to_owned(),
                    byte_limit: p.quota_bytes.filter(|&b| b > 0),
                    quota_used: quota_used.get(i).copied().unwrap_or(0),
                    quota_period_hours: p.quota_period_hours.filter(|&h| h > 0),
                    proxy_url: non_empty(&p.proxy_url).map(str::to_owned),
                    retention_days: p.max_article_age_days.filter(|&d| d > 0),
                }
            })
            .collect()
    }

    /// `(primary_pool_name, legacy_pool_name)` keys altmount writes in `system_stats`
    /// under `quota_used:<name>` and `quota_reset_at:<name>`.
    pub(super) fn provider_quota_keys(&self) -> Vec<(String, String)> {
        self.providers
            .iter()
            .map(|p| {
                let host_port = format!("{}:{}", p.host.trim(), p.port);
                let legacy = if p.username.is_empty() {
                    host_port
                } else {
                    format!("{host_port}+{}", p.username)
                };
                let primary = non_empty(&p.id).map_or_else(|| legacy.clone(), str::to_owned);
                (primary, legacy)
            })
            .collect()
    }

    /// Supported Arr instances mapped into the neutral [`ArrInstance`] list.
    /// Readarr is excluded (infinidysk dropped Readarr support); callers inspect
    /// [`Self::readarr_count`] to add a migration note.
    #[must_use]
    pub fn model_arr_instances(&self) -> Vec<(ArrKind, ArrInstance)> {
        [
            (ArrKind::Radarr, &self.arrs.radarr),
            (ArrKind::Sonarr, &self.arrs.sonarr),
            (ArrKind::Lidarr, &self.arrs.lidarr),
            (ArrKind::Whisparr, &self.arrs.whisparr),
            (ArrKind::Sportarr, &self.arrs.sportarr),
        ]
        .into_iter()
        .flat_map(|(kind, list)| {
            list.iter().map(move |a| {
                (
                    kind,
                    ArrInstance {
                        name: non_empty(&a.name).map(str::to_owned),
                        host: a.url.clone(),
                        api_key: a.api_key.clone(),
                        enabled: a.enabled.unwrap_or(true),
                    },
                )
            })
        })
        .collect()
    }

    /// Number of configured Readarr instances (not carried over).
    #[must_use]
    pub fn readarr_count(&self) -> usize {
        self.arrs.readarr.len()
    }

    /// Configured `sabnzbd.complete_dir` prefix trimmed of slashes, or `None` when root/empty.
    #[must_use]
    pub fn complete_dir_prefix(&self) -> Option<&str> {
        let trimmed = self.sabnzbd.complete_dir.trim().trim_matches('/');
        (!trimmed.is_empty()).then_some(trimmed)
    }
}

pub(super) fn non_empty(s: &str) -> Option<&str> {
    let s = s.trim();
    (!s.is_empty()).then_some(s)
}

fn format_http_origin(host: &str, port: u16) -> String {
    if !host.starts_with('[') && host.parse::<std::net::Ipv6Addr>().is_ok() {
        format!("http://[{host}]:{port}")
    } else {
        format!("http://{host}:{port}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn database_dsn_keeps_an_escaped_trailing_space() {
        let dsn = |yaml: &str| {
            Config::parse(yaml)
                .unwrap()
                .database_dsn()
                .map(str::to_owned)
        };
        assert_eq!(
            dsn("database:\n  dsn: 'host=h password=p\\ '\n").as_deref(),
            Some("host=h password=p\\ ")
        );
        assert_eq!(dsn("database:\n  dsn: '  '\n"), None);
    }

    #[test]
    fn strm_public_url_brackets_bare_ipv6_and_rejects_unspecified_binds() {
        let parse = |host: &str| {
            Config::parse(&format!("webdav:\n  host: '{host}'\n  port: 8080\n")).unwrap()
        };
        assert_eq!(
            parse("fd00::1").strm_public_url().as_deref(),
            Some("http://[fd00::1]:8080")
        );
        assert_eq!(
            parse("[fd00::1]").strm_public_url().as_deref(),
            Some("http://[fd00::1]:8080")
        );
        assert_eq!(
            parse("media.local").strm_public_url().as_deref(),
            Some("http://media.local:8080")
        );
        assert_eq!(parse("0.0.0.0").strm_public_url(), None);
        assert_eq!(parse("::").strm_public_url(), None);
        assert_eq!(parse("[::]").strm_public_url(), None);
        assert_eq!(parse("0:0:0:0:0:0:0:0").strm_public_url(), None);
        assert_eq!(parse("").strm_public_url(), None);
    }
}
