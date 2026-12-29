//! C# settings: `ConfigItems` overlaid by `NZBDAV_CONFIG__*` environment variables, plus
//! the older environment variables C# fell back to.

use std::collections::BTreeMap;
use std::path::Path;

use serde::Deserialize;
use sqlx::ConnectOptions as _;
use sqlx::sqlite::SqliteConnectOptions;
use uuid::Uuid;

use super::{Error, legacy_hash, open};
use crate::model::{ArrInstance, ArrKind, Provider, ProviderKind};

const ENV_PREFIX: &str = "NZBDAV_CONFIG__";
const WEBDAV_OVERLAY: &str = "NZBDAV_CONFIG__WEBDAV__PASS";
/// Variables C# read directly when the matching setting was empty, and the 1.x frontend's
/// OIDC variables.
const FALLBACK_VARS: [&str; 14] = [
    "FRONTEND_BACKEND_API_KEY",
    "CATEGORIES",
    "MOUNT_DIR",
    "WEBDAV_USER",
    "WEBDAV_PASSWORD",
    "TRUSTED_PROXY_CIDRS",
    "OIDC_ISSUER",
    "OIDC_CLIENT_ID",
    "OIDC_CLIENT_SECRET",
    "OIDC_REDIRECT_URI",
    "OIDC_SCOPES",
    "OIDC_USERNAME_CLAIM",
    "OIDC_ADMIN_CLAIM",
    "OIDC_ADMIN_CLAIM_VALUE",
];

/// Effective C# settings by key and environment variables. For `webdav.pass`,
/// `values` holds the saved hash and `vars` holds both plaintext password sources.
pub struct Config {
    values: BTreeMap<String, String>,
    vars: BTreeMap<&'static str, String>,
    /// The admin login as `(username, password hash in our stored form)`.
    pub admin: Option<(String, String)>,
    /// Bytes C# counted per provider since its quota reset: `(bytes, reset at)` by
    /// provider id in `N` form.
    quota_used: BTreeMap<String, (i64, i64)>,
}

impl Config {
    /// Reads the settings stored in the C# `/config` at `config`, overlaid by `vars`
    /// (normally `std::env::vars()`) as C# would.
    pub async fn read(
        config: &Path,
        vars: impl IntoIterator<Item = (String, String)>,
    ) -> Result<Self, Error> {
        let mut db = open(config).await?;
        let mut values: BTreeMap<String, String> =
            sqlx::query_as("SELECT ConfigName, ConfigValue FROM ConfigItems")
                .fetch_all(&mut db)
                .await?
                .into_iter()
                .collect();
        let admin: Option<(String, String, String)> = sqlx::query_as(
            "SELECT Username, PasswordHash, RandomSalt FROM Accounts WHERE Type = 1",
        )
        .fetch_optional(&mut db)
        .await?;
        let mut env = BTreeMap::new();
        for (name, value) in vars {
            if let Some(var) = FALLBACK_VARS.iter().find(|v| **v == name) {
                env.insert(*var, value);
            } else if let Some(key) = overlay_key(&name) {
                if key == "webdav.pass" {
                    // C# hashed this overlay in memory. Leave the saved hash intact.
                    env.insert(WEBDAV_OVERLAY, value);
                } else {
                    values.insert(key, value);
                }
            }
        }
        let cfg = Self {
            values,
            vars: env,
            admin: admin.map(|(user, hash, salt)| (user, legacy_hash(&hash, &salt))),
            quota_used: quota_used(config).await,
        };
        Ok(cfg)
    }

    fn quota_used_for(&self, provider_id: Uuid, offset: i64, reset_at: i64) -> u64 {
        let tracked = if provider_id.is_nil() {
            0
        } else {
            self.quota_used
                .get(&provider_id.simple().to_string())
                .filter(|(_, reset)| *reset == reset_at)
                .map_or(0, |(bytes, _)| *bytes)
        };
        u64::try_from(tracked.max(0).saturating_add(offset.max(0))).unwrap_or(0)
    }

    /// A non-empty setting.
    pub fn get(&self, key: &str) -> Option<&str> {
        self.values
            .get(key)
            .map(|v| v.trim())
            .filter(|v| !v.is_empty())
    }

    /// A nonblank variable. Spaces in a `WebDAV` password are significant.
    pub fn var(&self, name: &str) -> Option<&str> {
        let raw = self.vars.get(name)?.as_str();
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }
        Some(match name {
            WEBDAV_OVERLAY | "WEBDAV_PASSWORD" => raw,
            _ => trimmed,
        })
    }

    pub fn keys(&self) -> impl Iterator<Item = &str> {
        self.values.keys().map(String::as_str)
    }

    fn raw_providers(&self) -> Result<Vec<CSharpProvider>, serde_json::Error> {
        #[derive(Deserialize)]
        #[serde(rename_all = "PascalCase")]
        struct Providers {
            #[serde(default)]
            providers: Vec<CSharpProvider>,
        }
        self.get("usenet.providers").map_or(Ok(Vec::new()), |v| {
            Ok(serde_json::from_str::<Providers>(v)?.providers)
        })
    }

    pub fn providers(&self) -> Result<Vec<Provider>, serde_json::Error> {
        Ok(self
            .raw_providers()?
            .into_iter()
            .map(|p| {
                let quota_used =
                    self.quota_used_for(p.provider_id, p.bytes_used_offset, p.bytes_used_reset_at);
                Provider {
                    provider_id: p.provider_id,
                    kind: p.kind.into(),
                    host: p.host,
                    port: p.port,
                    use_ssl: p.use_ssl,
                    skip_tls_verification: p.skip_tls_verification,
                    user: p.user,
                    pass: p.pass,
                    max_connections: p.max_connections,
                    priority: p.priority,
                    pipelining_depth: p.pipelining_depth,
                    nickname: p.nickname,
                    storage_group: p.storage_group,
                    byte_limit: p.byte_limit,
                    quota_used,
                    quota_period_hours: None,
                    proxy_url: None,
                    retention_days: None,
                }
            })
            .collect())
    }

    pub fn arr_instances(&self) -> Result<Vec<(ArrKind, ArrInstance)>, serde_json::Error> {
        // Lists past Radarr and Sonarr are written by external config tools; C# ignores
        // them, but they name real instances that download through it.
        #[derive(Deserialize, Default)]
        #[serde(default)]
        struct Lists {
            #[serde(rename = "RadarrInstances")]
            radarr: Vec<CSharpArrInstance>,
            #[serde(rename = "SonarrInstances")]
            sonarr: Vec<CSharpArrInstance>,
            #[serde(rename = "LidarrInstances")]
            lidarr: Vec<CSharpArrInstance>,
            #[serde(rename = "WhisparrInstances")]
            whisparr: Vec<CSharpArrInstance>,
        }
        let Some(raw) = self.get("arr.instances") else {
            return Ok(Vec::new());
        };
        let i: Lists = serde_json::from_str(raw)?;
        Ok([
            (ArrKind::Radarr, i.radarr),
            (ArrKind::Sonarr, i.sonarr),
            (ArrKind::Lidarr, i.lidarr),
            (ArrKind::Whisparr, i.whisparr),
        ]
        .into_iter()
        .flat_map(|(kind, list)| {
            list.into_iter().map(move |a| {
                (
                    kind,
                    ArrInstance {
                        name: a.name,
                        host: a.host,
                        api_key: a.api_key,
                        enabled: a.enabled,
                    },
                )
            })
        })
        .collect())
    }
}

/// C#'s quota counters from `metrics.sqlite`; empty when it is missing or predates them.
async fn quota_used(config: &Path) -> BTreeMap<String, (i64, i64)> {
    let path = config.join("metrics.sqlite");
    if !path.is_file() {
        return BTreeMap::new();
    }
    let rows = async {
        let mut db = SqliteConnectOptions::new()
            .filename(&path)
            .read_only(true)
            .connect()
            .await?;
        sqlx::query_as::<_, (String, i64, i64)>(
            "SELECT Provider, BytesUsed, ResetAt FROM ProviderQuotaUsage",
        )
        .fetch_all(&mut db)
        .await
    };
    rows.await.map_or_else(
        |_| BTreeMap::new(),
        |rows| {
            rows.into_iter()
                .map(|(key, bytes, reset)| (key.to_ascii_lowercase(), (bytes, reset)))
                .collect()
        },
    )
}

/// `NZBDAV_CONFIG__USENET__MAX_DOWNLOAD_CONNECTIONS` -> `usenet.max-download-connections`.
fn overlay_key(var: &str) -> Option<String> {
    let body = var
        .get(..ENV_PREFIX.len())
        .filter(|p| p.eq_ignore_ascii_case(ENV_PREFIX))
        .map(|_| &var[ENV_PREFIX.len()..])?;
    Some(
        body.to_ascii_lowercase()
            .split("__")
            .map(|part| part.replace('_', "-"))
            .collect::<Vec<_>>()
            .join("."),
    )
}

/// A C# Usenet provider. No `Debug`: it holds the password.
#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct CSharpProvider {
    #[serde(default)]
    provider_id: Uuid,
    #[serde(rename = "Type")]
    kind: CSharpProviderKind,
    host: String,
    port: i64,
    use_ssl: bool,
    #[serde(default)]
    skip_tls_verification: bool,
    #[serde(default)]
    user: String,
    #[serde(default)]
    pass: String,
    max_connections: i64,
    #[serde(default)]
    priority: i64,
    pipelining_depth: Option<i64>,
    nickname: Option<String>,
    #[serde(default)]
    storage_group: String,
    byte_limit: Option<i64>,
    /// Bytes the user said were already used when the limit was set.
    #[serde(default)]
    bytes_used_offset: i64,
    #[serde(default)]
    bytes_used_reset_at: i64,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(from = "u8")]
enum CSharpProviderKind {
    Disabled,
    Pooled,
    Backup,
}

impl From<u8> for CSharpProviderKind {
    fn from(n: u8) -> Self {
        match n {
            1 => Self::Pooled,
            2 | 3 => Self::Backup,
            _ => Self::Disabled,
        }
    }
}

impl From<CSharpProviderKind> for ProviderKind {
    fn from(kind: CSharpProviderKind) -> Self {
        match kind {
            CSharpProviderKind::Disabled => Self::Disabled,
            CSharpProviderKind::Pooled => Self::Pooled,
            CSharpProviderKind::Backup => Self::Backup,
        }
    }
}

/// A C# Arr instance. No `Debug`: it holds the API key.
#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct CSharpArrInstance {
    name: Option<String>,
    host: String,
    api_key: String,
    #[serde(default = "enabled")]
    enabled: bool,
}

const fn enabled() -> bool {
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_overlay_variables_to_setting_keys() {
        assert_eq!(
            overlay_key("NZBDAV_CONFIG__USENET__MAX_DOWNLOAD_CONNECTIONS").as_deref(),
            Some("usenet.max-download-connections")
        );
        assert_eq!(
            overlay_key("nzbdav_config__api__categories").as_deref(),
            Some("api.categories")
        );
        assert_eq!(overlay_key("MOUNT_DIR"), None);
    }

    #[test]
    fn quota_used_combines_offset_with_matching_tracked_bytes() {
        let id = Uuid::now_v7();
        let json = serde_json::json!({
            "Providers": [
                {
                    "ProviderId": id,
                    "Type": 1,
                    "Host": "news.example.net",
                    "Port": 563,
                    "UseSsl": true,
                    "MaxConnections": 10,
                    "ByteLimit": 10_000,
                    "BytesUsedOffset": 250,
                    "BytesUsedResetAt": 1000
                }
            ]
        })
        .to_string();
        let cfg = Config {
            values: BTreeMap::from([("usenet.providers".to_owned(), json)]),
            vars: BTreeMap::new(),
            admin: None,
            quota_used: BTreeMap::from([(id.simple().to_string(), (500, 1000))]),
        };
        assert_eq!(cfg.providers().unwrap()[0].quota_used, 750);

        let stale = Config {
            quota_used: BTreeMap::from([(id.simple().to_string(), (500, 999))]),
            ..cfg
        };
        assert_eq!(stale.providers().unwrap()[0].quota_used, 250);
    }

    #[test]
    fn providers_without_ids_keep_distinct_quota_offsets() {
        let json = serde_json::json!({
            "Providers": [
                {
                    "Type": 1,
                    "Host": "a.example.net",
                    "Port": 563,
                    "UseSsl": true,
                    "MaxConnections": 10,
                    "ByteLimit": 1_000_000_000_000i64,
                    "BytesUsedOffset": 250_000_000_000i64,
                    "BytesUsedResetAt": 1000
                },
                {
                    "Type": 1,
                    "Host": "b.example.net",
                    "Port": 563,
                    "UseSsl": true,
                    "MaxConnections": 10,
                    "ByteLimit": 1_000_000_000_000i64,
                    "BytesUsedOffset": 900_000_000_000i64,
                    "BytesUsedResetAt": 2000
                }
            ]
        })
        .to_string();
        let cfg = Config {
            values: BTreeMap::from([("usenet.providers".to_owned(), json)]),
            vars: BTreeMap::new(),
            admin: None,
            quota_used: BTreeMap::new(),
        };
        let list = cfg.providers().unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].quota_used, 250_000_000_000);
        assert_eq!(list[1].quota_used, 900_000_000_000);
    }
}
