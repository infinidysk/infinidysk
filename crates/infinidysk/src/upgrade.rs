//! Startup, settings and compatibility state for one-time imports.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::future::IntoFuture as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, PoisonError};
use std::time::{Duration, Instant};

use axum::extract::{Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use infinidysk_db::Db;
use infinidysk_import::{ArrKind, Config, ProviderKind, Source, SourceKind};
use infinidysk_nntp::{Bandwidth, Client, catalog};
use infinidysk_vfs::LegacyAliases;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use tokio::net::TcpListener;
use tokio::sync::{Notify, watch};
use tokio_util::sync::CancellationToken;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::admin::{Admin, Fail};
use crate::config::{
    ArrInstance, ArrProfile, ConfigStore, ImportStrategy, Oidc, Provider, Quota, QuotaPeriod,
    Secret, Settings, UnownedAction,
};
use crate::quota::Quotas;

mod decypharr;
pub mod leftovers;
pub const DECYPHARR_STATE_KEY: &str = "upgrade.decypharr_state";
pub const DECYPHARR_SOURCE_KEY: &str = "upgrade.decypharr_source";
pub const DECYPHARR_STRM_KEY: &str = "upgrade.decypharr_strm";
pub const DECYPHARR_PATHS_KEY: &str = "upgrade.decypharr_paths";

/// Config key of the C# `WebDAV` password hash waiting for its first use.
pub const WEBDAV_KEY: &str = "upgrade.webdav";
/// Failed attempts remembered, so retrying clients do not cost a hash each.
const MAX_FAILED: usize = 1024;

/// C#'s `WebDAV` password hash, accepted until a client signs in with it once.
#[derive(Serialize, Deserialize)]
pub struct LegacyWebDav {
    /// In our stored form ([`infinidysk_import::legacy_hash`]).
    pub hash: String,
    /// The password generated in its place; once the user changes it, the hash is dropped.
    pub replaced: String,
}

pub struct WebDavAdoption {
    admin: Arc<Admin>,
    pending: AtomicBool,
    legacy: tokio::sync::Mutex<Option<LegacyWebDav>>,
    failed: std::sync::Mutex<HashSet<[u8; 32]>>,
}

impl WebDavAdoption {
    pub async fn load(admin: Arc<Admin>) -> Self {
        let legacy: Option<LegacyWebDav> = match admin.queue.db().config().await {
            Ok(config) => config
                .into_iter()
                .find(|(k, _)| k == WEBDAV_KEY)
                .and_then(|(_, v)| serde_json::from_str(&v).ok()),
            Err(error) => {
                tracing::warn!(reason = %error, "reading the C# WebDAV password failed");
                None
            }
        };
        Self {
            admin,
            pending: AtomicBool::new(legacy.is_some()),
            legacy: tokio::sync::Mutex::new(legacy),
            failed: std::sync::Mutex::default(),
        }
    }

    /// Keeps `password` as ours when it is the one C# hashed.
    #[allow(
        clippy::significant_drop_tightening,
        reason = "the lock makes concurrent sign-ins check the hash once"
    )]
    async fn adopt(&self, user: &str, password: &str) {
        let mut legacy = self.legacy.lock().await;
        let Some(l) = legacy.as_ref() else {
            return;
        };
        let current = self.admin.config.read().await.settings().webdav.clone();
        if current.password.0 != l.replaced {
            self.finish(&mut legacy).await;
            return;
        }
        if user != current.user || password == current.password.0 {
            return;
        }
        let attempt: [u8; 32] = Sha256::digest(format!("{user}\0{password}")).into();
        if self.failed().contains(&attempt) {
            return;
        }
        let (hash, given) = (l.hash.clone(), password.to_owned());
        let ok = tokio::task::spawn_blocking(move || {
            infinidysk_import::verify_legacy(&hash, &given) == Some(true)
        })
        .await
        .unwrap_or(false);
        if !ok {
            self.remember_failed(attempt);
            return;
        }
        let mut store = self.admin.config.write().await;
        let mut next = store.settings().clone();
        next.webdav.password = Secret(password.to_owned());
        if let Err(error) = store.save(next).await {
            tracing::warn!(reason = %error, "could not keep the C# WebDAV password");
            return;
        }
        if let Err(error) = self.admin.live.apply(store.settings()).await {
            tracing::warn!(reason = %error, "could not apply the C# WebDAV password");
        }
        drop(store);
        tracing::info!("WebDAV password carried over from the C# install");
        self.finish(&mut legacy).await;
    }

    async fn finish(&self, legacy: &mut Option<LegacyWebDav>) {
        *legacy = None;
        self.pending.store(false, Ordering::Relaxed);
        if let Err(error) = self.admin.queue.db().write_config(&[], &[WEBDAV_KEY]).await {
            tracing::warn!(reason = %error, "could not drop the C# WebDAV password");
        }
    }

    fn failed(&self) -> std::sync::MutexGuard<'_, HashSet<[u8; 32]>> {
        self.failed.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn remember_failed(&self, attempt: [u8; 32]) {
        let mut failed = self.failed();
        if failed.len() >= MAX_FAILED {
            failed.clear();
        }
        failed.insert(attempt);
    }
}

/// Before `WebDAV` checks credentials, adopts the C# password a client signs in with.
pub async fn adopt_webdav(
    State(adoption): State<Arc<WebDavAdoption>>,
    request: Request,
    next: Next,
) -> Response {
    if adoption.pending.load(Ordering::Relaxed)
        && let Some((user, password)) = basic(request.headers())
    {
        adoption.adopt(&user, &password).await;
    }
    next.run(request).await
}

fn basic(headers: &HeaderMap) -> Option<(String, String)> {
    let (scheme, encoded) = headers
        .get(header::AUTHORIZATION)?
        .to_str()
        .ok()?
        .split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("basic") {
        return None;
    }
    let decoded = String::from_utf8(STANDARD.decode(encoded.trim()).ok()?).ok()?;
    let (user, password) = decoded.split_once(':')?;
    Some((user.to_owned(), password.to_owned()))
}

/// C# settings with a counterpart or their own note here.
const MAPPED: &[&str] = &[
    "api.key",
    "api.categories",
    "api.manual-category",
    "api.download-file-blocklist",
    "general.base-url",
    "webdav.user",
    "webdav.pass",
    "webdav.enforce-readonly",
    "rclone.mount-dir",
    "queue.worker-count",
    "repair.enable",
    "repair.degraded-tolerance-enabled",
    "usenet.providers",
    "usenet.bandwidth-limit-mbps",
    "arr.instances",
    "api.strm-key",
    "api.import-strategy",
    "api.completed-downloads-dir",
    "media.library-dir",
    "maintenance.remove-orphaned-schedule-enabled",
    "maintenance.remove-orphaned-schedule-time",
];
/// C#'s built-in blocklist, used while its setting was empty.
const CSHARP_BLOCKLIST: [&str; 5] = ["*.nfo", "*.par2", "*.sfv", "*unpack.mkv", "*.unpack.mp4"];
const CSHARP_MOUNT_DIR: &str = "/mnt/nzbdav";
const CSHARP_DOWNLOAD_LIMIT: &str = "usenet.bandwidth-limit-mbps";
/// The download limit slider's stops as `(Mbit/s, stored MB/s)`: 25, 50, 75, 100 and
/// 200 % of a gigabit connection.
const DOWNLOAD_LIMIT_STOPS: [(u32, u32); 5] =
    [(250, 31), (500, 63), (750, 94), (1000, 125), (2000, 250)];

pub struct Upgrade {
    pub settings: Settings,
    /// C#'s `WebDAV` password hash, accepted at the first sign-in ([`LegacyWebDav`]).
    pub webdav_hash: Option<String>,
    /// Bytes already counted against each provider's download limit.
    pub quota_used: Vec<(Uuid, u64)>,
    /// What the user should know: values not carried over, and why.
    pub notes: Vec<String>,
}

/// These settings in place of the C# ones in `cs`.
pub fn settings(cs: &Config, default_cache_dir: &str) -> anyhow::Result<Upgrade> {
    let mut s = Settings::default();
    // C# often did not record a file's download, so no Arr can be asked to replace it.
    s.health.unowned_action = UnownedAction::ActionNeeded;
    let mut notes = Vec::new();
    if let Some(key) = cs
        .get("api.key")
        .or_else(|| cs.var("FRONTEND_BACKEND_API_KEY"))
    {
        s.sab.api_key = Secret(key.to_owned());
    }
    if let Some(manual) = cs.get("api.manual-category") {
        manual.clone_into(&mut s.sab.manual_category);
    }
    if let Some(categories) = cs.get("api.categories").or_else(|| cs.var("CATEGORIES")) {
        s.sab.categories = split(categories)
            .filter(|c| *c != s.sab.manual_category)
            .map(str::to_owned)
            .collect();
    }
    if let Some(list) = cs.get("api.download-file-blocklist") {
        s.queue.extra_blocklist = split(list)
            .map(str::to_lowercase)
            .filter(|g| !CSHARP_BLOCKLIST.contains(&g.as_str()))
            .collect();
    }
    if let Some(url) = cs.get("general.base-url") {
        url.clone_into(&mut s.network.public_url);
    }
    for cidr in cs
        .var("TRUSTED_PROXY_CIDRS")
        .map(split)
        .into_iter()
        .flatten()
    {
        if !s.network.trusted_proxies.iter().any(|p| p == cidr) {
            s.network.trusted_proxies.push(cidr.to_owned());
        }
    }
    if let Some(user) = cs.get("webdav.user").or_else(|| cs.var("WEBDAV_USER")) {
        user.clone_into(&mut s.webdav.user);
    }
    let mut webdav_hash = None;
    if let Some(pass) = cs.var("NZBDAV_CONFIG__WEBDAV__PASS") {
        s.webdav.password = Secret(pass.to_owned());
    } else if let Some(hash) = cs.get("webdav.pass") {
        webdav_hash = Some(infinidysk_import::legacy_hash(hash, ""));
    } else if let Some(pass) = cs.var("WEBDAV_PASSWORD") {
        s.webdav.password = Secret(pass.to_owned());
    }
    if flag(cs, "webdav.enforce-readonly") == Some(false) {
        notes.push(
            "The 1.x read-only switch does not grant delete access. To permit permanent deletes \
             under /content in categories no Arr uses, turn on “Allow deletions” in Settings → \
             WebDAV → Advanced settings and restart. Deleting a link under /completed-symlinks \
             only hides it temporarily."
                .to_owned(),
        );
    }
    let mount = cs
        .get("rclone.mount-dir")
        .or_else(|| cs.var("MOUNT_DIR"))
        .unwrap_or(CSHARP_MOUNT_DIR)
        .trim_end_matches('/');
    if !mount.is_empty() {
        mount.clone_into(&mut s.mount.dir);
    }
    if let Some(n) = cs
        .get("queue.worker-count")
        .and_then(|v| v.parse::<i64>().ok())
    {
        s.queue.concurrency = u8::try_from(n.clamp(1, 10)).unwrap_or(s.queue.concurrency);
    }
    if let Some(on) = flag(cs, "repair.enable") {
        s.health.enabled = on;
    }
    if let Some(on) = flag(cs, "repair.degraded-tolerance-enabled") {
        s.health.degraded_tolerance = on;
    }
    if let Some(mbps) = cs.get(CSHARP_DOWNLOAD_LIMIT) {
        match download_limit(mbps) {
            Ok(limit) => s.network.download_limit_mb_per_s = limit,
            Err(_) => notes.push(format!(
                "download limit not carried over: {mbps:?} is not a number of Mbit/s"
            )),
        }
    }
    if let Some(key) = cs.get("api.strm-key") {
        s.imports.strm_key = Secret(key.to_owned());
    }
    if cs
        .get("api.import-strategy")
        .is_some_and(|v| v.eq_ignore_ascii_case("strm"))
    {
        s.imports.strategy = ImportStrategy::Strm;
    }
    if let Some(dir) = cs.get("api.completed-downloads-dir") {
        dir.clone_into(&mut s.imports.strm_dir);
    }
    if let Some(dir) = cs.get("media.library-dir") {
        s.imports.library_dirs = vec![crate::config::LibraryDir {
            path: dir.to_owned(),
            arr_path: String::new(),
        }];
    }
    if flag(cs, "maintenance.remove-orphaned-schedule-enabled") == Some(true) {
        s.maintenance
            .scheduled
            .push(crate::config::MaintenanceJob::RemoveUnlinked);
        // C# ran it daily at this local minute (invalid meant midnight); the window
        // opens then for three hours.
        let start = cs
            .get("maintenance.remove-orphaned-schedule-time")
            .and_then(|v| v.parse::<u16>().ok())
            .filter(|m| *m < 24 * 60)
            .unwrap_or(0);
        let hhmm = |m: u16| format!("{:02}:{:02}", m / 60, m % 60);
        s.maintenance.window = crate::config::MaintenanceWindow {
            start: hhmm(start),
            end: hhmm((start + 180) % (24 * 60)),
        };
    }
    let mut quota_used = Vec::new();
    match cs.providers() {
        Ok(list) => {
            s.providers = providers(list, &mut quota_used, &mut notes);
        }
        Err(error) => notes.push(format!(
            "Usenet providers: the C# list is unreadable ({error}); add them again"
        )),
    }
    match cs.arr_instances() {
        Ok(list) => s.arr_instances = arr_instances(list, &mut notes),
        Err(error) => notes.push(format!(
            "Arr instances: the C# list is unreadable ({error}); add them again"
        )),
    }
    s.auth.oidc = oidc(|n| cs.var(n), cs.admin.is_some(), &mut notes)?;
    keep_valid(&mut s, &mut notes, default_cache_dir);
    let dropped: Vec<&str> = cs.keys().filter(|k| !MAPPED.contains(k)).collect();
    if !dropped.is_empty() {
        notes.push(format!(
            "not carried over (fixed by policy or not in this version): {}",
            dropped.join(", ")
        ));
    }
    Ok(Upgrade {
        settings: s,
        webdav_hash,
        quota_used,
        notes,
    })
}

/// 1.x sign-in through OIDC, set only by the frontend's `OIDC_*` variables; 1.x had it on
/// only with all three required ones. Without a 1.x admin account, settings 2.x rejects
/// stop the import: dropping them would open setup to anyone.
fn oidc<'a>(
    var: impl Fn(&str) -> Option<&'a str>,
    has_admin: bool,
    notes: &mut Vec<String>,
) -> anyhow::Result<Oidc> {
    let mut o = Oidc::default();
    let (Some(issuer), Some(id), Some(secret)) = (
        var("OIDC_ISSUER"),
        var("OIDC_CLIENT_ID"),
        var("OIDC_CLIENT_SECRET"),
    ) else {
        return Ok(o);
    };
    issuer.clone_into(&mut o.issuer);
    id.clone_into(&mut o.client_id);
    o.client_secret = Secret(secret.to_owned());
    if let Some(v) = var("OIDC_REDIRECT_URI") {
        v.clone_into(&mut o.redirect_uri);
    }
    if let Some(v) = var("OIDC_SCOPES") {
        v.clone_into(&mut o.scopes);
    }
    if let Some(v) = var("OIDC_USERNAME_CLAIM") {
        v.clone_into(&mut o.username_claim);
    }
    if let Err(error) = o.validate() {
        anyhow::ensure!(
            has_admin,
            "single sign-on from 1.x cannot be carried over: {error}. 1.x had no local admin \
             account, so the import stops instead of letting anyone create one. Fix the OIDC_* \
             variables, or remove them to create a password account instead, then restart"
        );
        notes.push(format!(
            "single sign-on not carried over: {error}; sign in with your 1.x password and set \
             it up again under Settings → Access"
        ));
        return Ok(Oidc::default());
    }
    if let Some(claim) = var("OIDC_ADMIN_CLAIM") {
        notes.push(format!(
            "OIDC_ADMIN_CLAIM ({claim}) not carried over: every SSO user is an admin in 2.x, so \
             users 1.x showed as read-only can now change settings; limit who may use this \
             app in your identity provider"
        ));
    }
    notes.push(
        "single sign-on carried over from the OIDC_* variables, which 2.x no longer reads"
            .to_owned(),
    );
    Ok(o)
}

/// Leaves the C# value of one field out of the settings.
type Fallback = (&'static str, fn(&mut Settings));

/// Saving invalid settings keeps none of them, so this leaves out the values C# accepted
/// and we reject, one at a time, until the rest is valid.
fn keep_valid(s: &mut Settings, notes: &mut Vec<String>, default_cache_dir: &str) {
    let fallbacks: [Fallback; 5] = [
        ("library folders", |s| s.imports.library_dirs.clear()),
        ("public URL", |s| s.network.public_url.clear()),
        ("STRM import strategy", |s| {
            s.imports.strategy = ImportStrategy::Symlinks;
        }),
        ("trusted proxies", |s| {
            s.network.trusted_proxies = Settings::default().network.trusted_proxies;
        }),
        ("mount directory", |s| {
            s.mount.dir = Settings::default().mount.dir;
        }),
    ];
    let mut fallbacks = Vec::from(fallbacks);
    // Whichever fallback clears the current error goes next, so this does not depend on
    // the order validation reports errors in.
    while let Err(error) = s.validate_in(default_cache_dir) {
        let cleared = fallbacks.iter().enumerate().find_map(|(i, (_, reset))| {
            let mut next = s.clone();
            reset(&mut next);
            (next
                .validate_in(default_cache_dir)
                .map_err(|e| e.to_string())
                != Err(error.to_string()))
            .then_some((i, next))
        });
        let Some((i, next)) = cleared else {
            notes.push(format!("the carried-over settings are invalid: {error}"));
            return;
        };
        let (what, _) = fallbacks.remove(i);
        notes.push(format!("{what} not carried over: {error}"));
        *s = next;
    }
}

fn split(list: &str) -> impl Iterator<Item = &str> {
    list.split(',').map(str::trim).filter(|v| !v.is_empty())
}

fn flag(cs: &Config, key: &str) -> Option<bool> {
    cs.get(key).map(|v| v.eq_ignore_ascii_case("true"))
}

/// The slider stop at or below C#'s Mbit/s limit, so the headroom kept under a line's
/// speed stays; the lowest stop below them all. `None` for no limit (0 or empty).
fn download_limit(mbps: &str) -> Result<Option<u32>, std::num::ParseFloatError> {
    let mbps = mbps.trim();
    if mbps.is_empty() {
        return Ok(None);
    }
    let mbps: f64 = mbps.parse()?;
    if mbps.is_nan() || mbps <= 0.0 {
        return Ok(None);
    }
    let (_, lowest) = DOWNLOAD_LIMIT_STOPS[0];
    Ok(Some(
        DOWNLOAD_LIMIT_STOPS
            .iter()
            .rev()
            .find(|(stop, _)| f64::from(*stop) <= mbps)
            .map_or(lowest, |(_, mb)| *mb),
    ))
}

/// Pooled providers form the first level; backups follow, one level per C# priority. A
/// provider outside the catalog takes the backbone of a catalog provider in its C#
/// storage group.
fn providers(
    list: Vec<infinidysk_import::Provider>,
    quota_used: &mut Vec<(Uuid, u64)>,
    notes: &mut Vec<String>,
) -> Vec<Provider> {
    let server = |host: &str| {
        catalog::PROFILES
            .iter()
            .find_map(|profile| profile.server(host).map(|s| (profile, s)))
    };
    let group = |p: &infinidysk_import::Provider| p.storage_group.trim().to_lowercase();
    let group_backbones: HashMap<String, &str> = list
        .iter()
        .filter(|p| !group(p).is_empty())
        .filter_map(|p| server(&p.host).map(|(_, s)| (group(p), s.backbone)))
        .collect();
    let mut backups: Vec<i64> = list
        .iter()
        .filter(|p| p.kind == ProviderKind::Backup)
        .map(|p| p.priority)
        .collect();
    backups.sort_unstable();
    backups.dedup();
    let defaults = Provider::default();
    list.into_iter()
        .map(|p| {
            let name = p
                .nickname
                .as_deref()
                .filter(|n| !n.trim().is_empty())
                .unwrap_or(&p.host)
                .to_owned();
            let port = u16::try_from(p.port).unwrap_or(defaults.port);
            // A catalog profile fixes the port; on another port the provider stays
            // custom but keeps the catalog backbone.
            let (profile, backbone) = match server(&p.host) {
                Some((profile, s)) if s.port == port => (Some(profile.id.to_owned()), None),
                Some((_, s)) => (None, Some(s.backbone.to_owned())),
                None => {
                    let backbone = group_backbones.get(&group(&p)).map(|b| (*b).to_owned());
                    if !group(&p).is_empty() {
                        notes.push(backbone.as_ref().map_or_else(
                            || {
                                format!(
                                    "provider {name}: not in the catalog, so its storage group \
                                     {:?} no longer applies; pick its backbone if you know it",
                                    p.storage_group
                                )
                            },
                            |b| {
                                format!(
                                    "provider {name}: not in the catalog; backbone {b} taken \
                                     from its storage group {:?}",
                                    p.storage_group
                                )
                            },
                        ));
                    }
                    (None, backbone)
                }
            };
            if p.skip_tls_verification {
                notes.push(format!(
                    "provider {name}: TLS certificates are now always verified"
                ));
            }
            if p.proxy_url.is_some() {
                notes.push(format!(
                    "provider {name}: per-provider proxy not carried over; set the shared SOCKS5 proxy under Settings → Network"
                ));
            }
            if p.retention_days.is_some() {
                notes.push(format!(
                    "provider {name}: per-provider retention limit not carried over"
                ));
            }
            let quota = p
                .byte_limit
                .and_then(|b| u64::try_from(b).ok())
                .filter(|b| *b > 0)
                .map(|b| {
                    let period = match p.quota_period_hours {
                        Some(h) if (672..=744).contains(&h) => QuotaPeriod::Monthly,
                        _ => {
                            notes.push(format!(
                                "provider {name}: download limit carried over as a prepaid block; \
                                 make it monthly if it resets"
                            ));
                            QuotaPeriod::Block
                        }
                    };
                    Quota {
                        gb: u32::try_from(b.div_ceil(1_000_000_000)).unwrap_or(u32::MAX),
                        period,
                        reset_day: 1,
                    }
                });
            let priority = match p.kind {
                ProviderKind::Backup => backups
                    .iter()
                    .position(|b| *b == p.priority)
                    .and_then(|i| u32::try_from(i + 1).ok())
                    .unwrap_or(1),
                ProviderKind::Pooled | ProviderKind::Disabled => 0,
            };
            let id = if p.provider_id.is_nil() {
                Uuid::now_v7()
            } else {
                p.provider_id
            };
            if quota.is_some() {
                quota_used.push((id, p.quota_used));
            }
            Provider {
                id,
                name,
                profile,
                hostname: p.host,
                port,
                tls: p.use_ssl,
                username: p.user,
                password: Secret(p.pass),
                max_connections: u16::try_from(p.max_connections.clamp(1, i64::from(u16::MAX)))
                    .unwrap_or(defaults.max_connections),
                pipeline_depth: p
                    .pipelining_depth
                    .and_then(|d| u8::try_from(d.clamp(1, 16)).ok())
                    .unwrap_or(defaults.pipeline_depth),
                priority,
                backbone,
                quota,
                enabled: p.kind != ProviderKind::Disabled,
            }
        })
        .collect()
}

fn arr_instances(
    list: Vec<(ArrKind, infinidysk_import::ArrInstance)>,
    notes: &mut Vec<String>,
) -> Vec<ArrInstance> {
    let mut out: Vec<ArrInstance> = Vec::new();
    for (kind, a) in list {
        let (profile, label) = match kind {
            ArrKind::Radarr => (ArrProfile::Radarr, "Radarr"),
            ArrKind::Sonarr => (ArrProfile::Sonarr, "Sonarr"),
            ArrKind::Lidarr => (ArrProfile::Lidarr, "Lidarr"),
            ArrKind::Chaptarr => (ArrProfile::Chaptarr, "Chaptarr"),
            ArrKind::Whisparr => (ArrProfile::Whisparr, "Whisparr"),
            ArrKind::Sportarr => (ArrProfile::Sportarr, "Sportarr"),
        };
        let base = a
            .name
            .filter(|n| !n.trim().is_empty())
            .unwrap_or_else(|| label.to_owned());
        let mut name = base.clone();
        for n in 2.. {
            if !out.iter().any(|o| o.name == name) {
                break;
            }
            name = format!("{base} {n}");
        }
        let url = a.host.trim().trim_end_matches('/').to_owned();
        if !(url.starts_with("http://") || url.starts_with("https://")) || a.api_key.is_empty() {
            notes.push(format!(
                "Arr instance {name}: skipped, it has no http(s) URL or API key"
            ));
            continue;
        }
        out.push(ArrInstance {
            id: Uuid::now_v7(),
            name,
            profile,
            url,
            api_key: Secret(a.api_key),
            enabled: a.enabled,
        });
    }
    out
}

/// Settings carried over from a stopped altmount install.
pub fn altmount_settings(
    install: &infinidysk_import::altmount::InstallSettings,
    default_cache_dir: &str,
) -> anyhow::Result<Upgrade> {
    Ok(altmount_settings_with_public_url(
        install,
        default_cache_dir,
        None,
    ))
}

fn altmount_settings_with_public_url(
    install: &infinidysk_import::altmount::InstallSettings,
    default_cache_dir: &str,
    public_url_override: Option<&str>,
) -> Upgrade {
    let cfg = &install.config;
    let mut s = Settings::default();
    // Ownership rebuilds through Arr reconciliation; keep unowned files safe until then.
    s.health.unowned_action = UnownedAction::ActionNeeded;
    let mut notes = Vec::new();
    if let Some(key) = &install.sab_api_key {
        s.sab.api_key = Secret(key.clone());
    }
    let cats = cfg.sab_categories();
    if !cats.is_empty() {
        s.sab.categories = cats
            .into_iter()
            .filter(|c| c != &s.sab.manual_category)
            .collect();
    }
    if !cfg.webdav.user.trim().is_empty() {
        cfg.webdav.user.trim().clone_into(&mut s.webdav.user);
    }
    if !cfg.webdav.password.is_empty() {
        s.webdav.password = Secret(cfg.webdav.password.clone());
    }
    let mount = cfg.mount_dir().trim_end_matches('/');
    if !mount.is_empty() {
        mount.clone_into(&mut s.mount.dir);
    }
    if let Some(n) = cfg.import.max_processor_workers {
        s.queue.concurrency = u8::try_from(n.clamp(1, 10)).unwrap_or(s.queue.concurrency);
    }
    if let Some(on) = cfg.health.enabled {
        s.health.enabled = on;
    }
    if cfg.strategy().eq_ignore_ascii_case("strm") {
        if let Some(dir) = cfg
            .import
            .dir
            .as_deref()
            .map(str::trim)
            .filter(|d| !d.is_empty())
        {
            dir.clone_into(&mut s.imports.strm_dir);
        }
        // Never persist an environment-supplied INFINIDYSK__NETWORK__PUBLIC_URL into the
        // database: keep `s.network.public_url` at the source-derived URL so removing the
        // temporary variable later restores it cleanly.
        let source_url = cfg.strm_public_url();
        match (public_url_override.map(str::trim), source_url) {
            (Some(""), Some(url)) => {
                s.network.public_url = url;
                notes.push(
                    "STRM import strategy not carried over: network.public_url is overridden to \
                     empty; set a public URL first, then switch Settings → Imports to STRM"
                        .to_owned(),
                );
            }
            (Some(""), None) => {
                notes.push(
                    "STRM import strategy not carried over: network.public_url is overridden to \
                     empty; set a public URL first, then switch Settings → Imports to STRM"
                        .to_owned(),
                );
            }
            (Some(_), Some(url)) => {
                s.network.public_url = url;
                s.imports.strategy = ImportStrategy::Strm;
            }
            (Some(_), None) => {
                notes.push(
                    "STRM import strategy not saved because public URL came only from \
                     INFINIDYSK__NETWORK__PUBLIC_URL; save a public URL under Settings → Network \
                     then switch Settings → Imports to STRM"
                        .to_owned(),
                );
            }
            (None, Some(url)) => {
                notes.push(format!(
                    "STRM public URL carried over as {url}; update Settings → Network → Public \
                     URL if media servers reach infinidysk at a different address"
                ));
                s.network.public_url = url;
                s.imports.strategy = ImportStrategy::Strm;
            }
            (None, None) => {
                notes.push(
                    "STRM import strategy not carried over: set Settings → Network → Public \
                     URL first, then switch Settings → Imports to STRM"
                        .to_owned(),
                );
            }
        }
    }
    if let Some(dir) = cfg
        .health
        .library_dir
        .as_deref()
        .map(str::trim)
        .filter(|d| !d.is_empty())
    {
        s.imports.library_dirs = vec![crate::config::LibraryDir {
            path: dir.to_owned(),
            arr_path: String::new(),
        }];
    }
    let mut quota_used = Vec::new();
    let mut models = install.model_providers();
    for (index, p) in models.iter_mut().enumerate() {
        if p.provider_id.is_nil() {
            p.provider_id = imported_provider_id(index, p);
        }
    }
    s.providers = providers(models, &mut quota_used, &mut notes);
    s.arr_instances = arr_instances(cfg.model_arr_instances(), &mut notes);
    if cfg.readarr_count() > 0 {
        notes.push(format!(
            "Readarr ({} instance(s)) not carried over: infinidysk no longer supports Readarr; \
             add Chaptarr under Settings → Automation → Arr instances instead",
            cfg.readarr_count()
        ));
    }
    keep_valid(&mut s, &mut notes, default_cache_dir);
    notes.push(
        "accounts are not carried over from altmount; create the admin account on first visit"
            .to_owned(),
    );
    Upgrade {
        settings: s,
        webdav_hash: None,
        quota_used,
        notes,
    }
}

/// Derive a missing provider UUID from its place and endpoint,
/// so a resumed import finds the quota counters an earlier attempt stored.
fn imported_provider_id(index: usize, p: &infinidysk_import::Provider) -> Uuid {
    const NAMESPACE: Uuid = uuid::uuid!("6a5466b0-ecd4-4895-a6fd-113348ba3887");
    let key = format!(
        "{index}/{}/{}/{}",
        p.host.to_ascii_lowercase(),
        p.port,
        p.user
    );
    Uuid::new_v5(&NAMESPACE, key.as_bytes())
}

/// The survey of the C# `/config` at `config` plus the settings it would become, as
/// text without secrets or usernames.
pub async fn report(
    config: &Path,
    default_cache_dir: &str,
    progress: impl Fn(infinidysk_import::Progress),
) -> anyhow::Result<String> {
    let vars: Vec<(String, String)> = std::env::vars().collect();
    if !matches!(
        infinidysk_import::source(config, &vars),
        Ok(Source::None | Source::Sqlite)
    ) {
        return Ok(POSTGRES_REPORT.to_owned());
    }
    // A copy left by an earlier PostgreSQL attempt would be read instead of db.sqlite.
    infinidysk_import::postgres::remove_staged(config)?;
    let survey = infinidysk_import::survey_with_progress(config, progress).await?;
    let cs = Config::read(config, std::env::vars()).await?;
    describe(&survey, &cs, &settings(&cs, default_cache_dir)?)
}

const SOURCE_USAGE: &str = "usage: import-report --from altmount <folder> [--seen-as <path>]\n\
    usage: import-report --from decypharr <folder> [--library-dir <folder>]...\n\
    For altmount, <folder> holds config.yaml and --seen-as is what altmount called it (default /config).\n\
    For decypharr, <folder> holds config.json, db/, and usenet/meta/; pass --library-dir to inspect symlinks.";

const ROLLBACK_USAGE: &str = "usage: import-rollback --to decypharr [--decypharr-dir <folder> --decypharr-url <origin>] [--dry-run] [--library-dir <folder>]...\n\
    usage: import-rollback --to altmount [--dry-run] \
    [--altmount-key <key> | --altmount-dir <folder> [--seen-as <path>]] \
    [--library-dir <folder>]...\n\
    Rebuilds altmount path-based symlinks and /api/files/stream .strm files from legacy_paths.\n\
    Stop infinidysk first unless using --dry-run.";

/// `import-rollback --to <target> …`: reverses swept native pointers back into another
/// app's format using persisted `legacy_paths`.
pub async fn source_rollback(args: &[String]) -> anyhow::Result<String> {
    let opts = parse_rollback_args(args)?;
    let setting = crate::app::config_dir_from_env()?;
    let boot = crate::app::Boot::from_env(setting.as_deref())?;
    let _lock = if opts.dry_run {
        None
    } else {
        match crate::instance::InstanceLock::try_acquire(&boot.home) {
            Ok(crate::instance::Attempt::Acquired(lock)) => Some(lock),
            Ok(crate::instance::Attempt::Busy(_)) => {
                anyhow::bail!(
                    "another infinidysk is running on {}; stop infinidysk before running import-rollback",
                    boot.home.display()
                );
            }
            Err(crate::instance::Error::Open { source, .. })
                if source.kind() == std::io::ErrorKind::NotFound =>
            {
                None
            }
            Err(error) => {
                anyhow::bail!(
                    "cannot lock {} before rollback: {error}",
                    boot.home.display()
                );
            }
        }
    };
    if let Some(path) = crate::app::sqlite_path(&boot.database_url) {
        anyhow::ensure!(
            path.is_file(),
            "no infinidysk database at {}; check INFINIDYSK_CONFIG_DIR",
            path.display()
        );
    }
    let db = Db::connect(&boot.database_url).await?;
    let default_cache_dir = boot.home.join("cache").display().to_string();
    let store = ConfigStore::load_in(db.clone(), std::env::vars(), default_cache_dir).await?;
    let mut opts = opts;
    opts.owner = (boot.uid, boot.gid);
    let report = crate::library::rollback_imported(&db, store.settings(), &opts).await?;
    db.close().await;
    // A partial rollback fails the command, so a script sees it; the report still prints.
    anyhow::ensure!(
        report.errors == 0,
        "{report}could not restore {} pointers:\n  {}",
        report.errors,
        report.failures.join("\n  ")
    );
    Ok(report.to_string())
}

fn parse_rollback_args(args: &[String]) -> anyhow::Result<crate::library::RollbackOptions> {
    let mut target: Option<&str> = None;
    let mut opts = crate::library::RollbackOptions::default();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--to" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    anyhow::bail!(ROLLBACK_USAGE);
                };
                target = Some(val.as_str());
            }
            "--dry-run" => {
                opts.dry_run = true;
            }
            "--decypharr-dir" | "--decypharr-url" => {
                let dir = args[i] == "--decypharr-dir";
                i += 1;
                let Some(value) = args.get(i) else {
                    anyhow::bail!(ROLLBACK_USAGE)
                };
                if dir {
                    opts.decypharr_dir = Some(value.into());
                } else {
                    opts.decypharr_url = Some(value.clone());
                }
            }
            "--altmount-key" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    anyhow::bail!(ROLLBACK_USAGE);
                };
                opts.altmount_key = Some(val.clone());
            }
            "--altmount-dir" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    anyhow::bail!(ROLLBACK_USAGE);
                };
                opts.altmount_dir = Some(PathBuf::from(val));
            }
            "--seen-as" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    anyhow::bail!(ROLLBACK_USAGE);
                };
                opts.seen_as = Some(PathBuf::from(val));
            }
            "--library-dir" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    anyhow::bail!(ROLLBACK_USAGE);
                };
                opts.library_dirs.push(PathBuf::from(val));
            }
            _ => anyhow::bail!(ROLLBACK_USAGE),
        }
        i += 1;
    }
    let Some(target) = target else {
        anyhow::bail!(ROLLBACK_USAGE);
    };
    if target.eq_ignore_ascii_case("decypharr") {
        anyhow::ensure!(
            opts.altmount_key.is_none() && opts.altmount_dir.is_none() && opts.seen_as.is_none(),
            ROLLBACK_USAGE
        );
        opts.source = PathSource::Decypharr;
    } else {
        anyhow::ensure!(
            target.eq_ignore_ascii_case("altmount"),
            "unknown rollback target. Choose altmount or decypharr"
        );
    }
    anyhow::ensure!(
        (opts.decypharr_dir.is_none() && opts.decypharr_url.is_none())
            || (opts.source == PathSource::Decypharr
                && opts.decypharr_dir.is_some()
                && opts.decypharr_url.is_some()),
        ROLLBACK_USAGE
    );
    anyhow::ensure!(
        !(opts.altmount_key.is_some() && opts.altmount_dir.is_some()),
        "pass either --altmount-key or --altmount-dir, not both"
    );
    anyhow::ensure!(
        opts.seen_as.is_none() || opts.altmount_dir.is_some(),
        "--seen-as is only valid with --altmount-dir"
    );
    Ok(opts)
}

#[cfg(test)]
mod rollback_arg_tests {
    use super::*;

    #[test]
    fn parses_rollback_flags_and_rejects_conflicts() {
        let s = |list: &[&str]| list.iter().map(|v| (*v).to_owned()).collect::<Vec<_>>();
        let opts = parse_rollback_args(&s(&[
            "--to",
            "altmount",
            "--dry-run",
            "--altmount-dir",
            "/mnt/am",
            "--seen-as",
            "/cfg",
            "--library-dir",
            "/lib/tv",
            "--library-dir",
            "/lib/movies",
        ]))
        .unwrap();
        assert!(opts.dry_run);
        assert_eq!(opts.altmount_dir.as_deref(), Some(Path::new("/mnt/am")));
        assert_eq!(opts.seen_as.as_deref(), Some(Path::new("/cfg")));
        assert_eq!(
            opts.library_dirs,
            vec![PathBuf::from("/lib/tv"), PathBuf::from("/lib/movies")]
        );

        let dp = parse_rollback_args(&s(&["--to", "decypharr", "--dry-run"])).unwrap();
        assert_eq!(dp.source, PathSource::Decypharr);
        assert!(dp.dry_run);
        assert!(parse_rollback_args(&s(&["--to", "decypharr", "--altmount-key", "k"])).is_err());
        let mut signed = s(&["--to", "decypharr", "--decypharr-dir", "/source"]);
        assert!(parse_rollback_args(&signed).is_err());
        signed.extend(s(&["--decypharr-url", "https://old.example"]));
        let opts = parse_rollback_args(&signed).unwrap();
        assert_eq!(opts.decypharr_dir.as_deref(), Some(Path::new("/source")));
        assert_eq!(opts.decypharr_url.as_deref(), Some("https://old.example"));
        signed[1] = "altmount".into();
        assert!(parse_rollback_args(&signed).is_err());
        assert!(parse_rollback_args(&s(&[])).is_err());
        assert!(parse_rollback_args(&s(&["--to", "other"])).is_err());
        assert!(
            parse_rollback_args(&s(&[
                "--to",
                "altmount",
                "--altmount-key",
                "k",
                "--altmount-dir",
                "/d",
            ]))
            .is_err()
        );
        assert!(parse_rollback_args(&s(&["--to", "altmount", "--seen-as", "/cfg"])).is_err());
    }
}

#[derive(Debug, PartialEq, Eq)]
enum SourceReportArgs {
    Altmount {
        dir: PathBuf,
        seen_as: PathBuf,
    },
    Decypharr {
        dir: PathBuf,
        library_dirs: Vec<PathBuf>,
    },
}

fn parse_source_report_args(args: &[String]) -> anyhow::Result<SourceReportArgs> {
    let (source, dir, rest) = match args {
        [source, dir, rest @ ..] => (source.as_str(), PathBuf::from(dir), rest),
        _ => anyhow::bail!(SOURCE_USAGE),
    };
    if source.eq_ignore_ascii_case("altmount") {
        let seen_as = match rest {
            [] => PathBuf::from(infinidysk_import::altmount::DEFAULT_SEEN_AS),
            [flag, path] if flag == "--seen-as" => PathBuf::from(path),
            _ => anyhow::bail!(SOURCE_USAGE),
        };
        return Ok(SourceReportArgs::Altmount { dir, seen_as });
    }
    if source.eq_ignore_ascii_case("decypharr") {
        let mut library_dirs = Vec::new();
        let mut i = 0;
        while i < rest.len() {
            if rest[i] == "--library-dir" {
                i += 1;
                let Some(val) = rest.get(i) else {
                    anyhow::bail!(SOURCE_USAGE);
                };
                library_dirs.push(PathBuf::from(val));
            } else {
                anyhow::bail!(SOURCE_USAGE);
            }
            i += 1;
        }
        return Ok(SourceReportArgs::Decypharr { dir, library_dirs });
    }
    anyhow::bail!("unknown source {source:?}; supported sources are altmount and decypharr");
}

/// `import-report --from <source> …`: the survey of another app's install, as text without
/// secrets or names. `args` follow `--from`.
pub async fn source_report(
    args: &[String],
    progress: impl Fn(infinidysk_import::Progress),
) -> anyhow::Result<String> {
    match parse_source_report_args(args)? {
        SourceReportArgs::Altmount { dir, seen_as } => {
            eprintln!(
                "Reading the altmount install in {}. A large install takes a few minutes; the report prints when done.",
                dir.display()
            );
            let survey = infinidysk_import::altmount::survey(&dir, &seen_as, progress).await?;
            Ok(survey.to_string())
        }
        SourceReportArgs::Decypharr { dir, library_dirs } => {
            eprintln!(
                "Reading the Decypharr install in {}. A large install takes a few minutes; the report prints when done.",
                dir.display()
            );
            let survey = infinidysk_import::decypharr::survey_with_library_dirs(
                &dir,
                &library_dirs,
                progress,
            )
            .await?;
            Ok(survey.to_string())
        }
    }
}

/// `import-report`'s progress lines: the first, one every 5 seconds, and the last once.
#[derive(Default)]
pub struct ReportProgress {
    /// When the last line printed, and the count it showed.
    last: std::cell::Cell<Option<(Instant, u64)>>,
}

impl ReportProgress {
    pub fn line(&self, p: infinidysk_import::Progress, now: Instant) -> Option<String> {
        let total = p.total?;
        let due = match self.last.get() {
            None => true,
            Some((_, shown)) if p.done == total => shown != total,
            Some((at, _)) => now.duration_since(at) >= Duration::from_secs(5),
        };
        due.then(|| {
            self.last.set(Some((now, p.done)));
            format!("Checked {} of {total} files", p.done)
        })
    }
}

/// Config key: `"started"` while an import from C# runs, `"done"` once it finished.
const STATE_KEY: &str = "upgrade.state";
/// Environment variable that explicitly requests an import from another app:
/// `INFINIDYSK_IMPORT_FROM=altmount:<folder>`.
pub const IMPORT_FROM_VAR: &str = "INFINIDYSK_IMPORT_FROM";
/// Optional path altmount saw its config folder as (defaults to `/config`).
pub const IMPORT_SEEN_AS_VAR: &str = "INFINIDYSK_IMPORT_SEEN_AS";
/// Optional read-only mount of altmount's staged queue folder (normally `/tmp/.altmount-queue`).
pub const IMPORT_QUEUE_DIR_VAR: &str = "INFINIDYSK_IMPORT_QUEUE_DIR";
/// Config key: `"started"` while an altmount import runs, `"done"` once it finished.
pub const ALTMOUNT_STATE_KEY: &str = "upgrade.altmount_state";
/// Config key: stable source fingerprint recorded with `"started"` so a resumed import
/// only continues from the same altmount installation (even if remounted at another path).
pub const ALTMOUNT_SOURCE_KEY: &str = "upgrade.altmount_source";
/// Config key: compatibility flag and counter for altmount's old path-based symlinks.
pub const ALTMOUNT_PATHS_KEY: &str = "upgrade.altmount_paths";
/// Config key: compatibility flag and counter for altmount's old `/api/files/stream` STRM URLs.
pub const ALTMOUNT_STRM_KEY: &str = "upgrade.altmount_strm";
/// Config key: what the import carried over and what it left behind, as text.
pub const REPORT_KEY: &str = "upgrade.report";

/// Only one external source can import into a fresh database. Both use the
/// same lookup-only VFS index, with independent state and sweep keys.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum PathSource {
    #[default]
    Altmount,
    Decypharr,
}

impl PathSource {
    pub(crate) fn from_config(config: &[(String, String)]) -> Self {
        if config
            .iter()
            .any(|(k, _)| k == DECYPHARR_PATHS_KEY || k == DECYPHARR_STRM_KEY)
        {
            Self::Decypharr
        } else {
            Self::Altmount
        }
    }
    pub(crate) const fn key(self) -> &'static str {
        match self {
            Self::Altmount => ALTMOUNT_PATHS_KEY,
            Self::Decypharr => DECYPHARR_PATHS_KEY,
        }
    }
    pub(crate) const fn strm_key(self) -> &'static str {
        match self {
            Self::Altmount => ALTMOUNT_STRM_KEY,
            Self::Decypharr => DECYPHARR_STRM_KEY,
        }
    }
    pub(crate) const fn strm_sweep_key(self) -> &'static str {
        match self {
            Self::Altmount => "library.altmount_strm_sweep",
            Self::Decypharr => "library.decypharr_strm_sweep",
        }
    }
    pub(crate) const fn sweep_key(self) -> &'static str {
        match self {
            Self::Altmount => "library.altmount_paths_sweep",
            Self::Decypharr => "library.decypharr_paths_sweep",
        }
    }
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Altmount => "altmount",
            Self::Decypharr => "Decypharr",
        }
    }
}

/// Saved compatibility state for imported path-based symlinks (`legacy_paths`).
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct AltmountPaths {
    pub mount_dir: String,
    pub uses: u64,
    pub last_used_ms: Option<i64>,
    /// Decypharr only: the folders beside `__all__` that showed the same files.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub groups: Vec<String>,
}

/// Schema version for [`AltmountStrm`]:
/// - `0` (absent field): pre-Phase 3 builds storing single-hashed `sha256(api_key)`
/// - `1`: stores `sha256(download_key)` (`sha256(sha256(api_key))`)
pub const ALTMOUNT_STRM_VERSION: u8 = 1;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct DecypharrExport {
    pub path: String,
    pub route: String,
}

/// Saved compatibility state for altmount's `/api/files/stream` STRM URLs.
/// Stores lowercase hex SHA-256 verifiers of altmount's `download_key`
/// (`sha256(sha256(api_key))`), never raw API keys or replayable `download_key` tokens.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct AltmountStrm {
    #[serde(default)]
    pub version: u8,
    /// Original altmount origin or Decypharr URL base.
    pub origin: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decypharr_export: Option<DecypharrExport>,
    pub key_hashes: Vec<String>,
    pub uses: u64,
    pub last_used_ms: Option<i64>,
}
/// What `import-report` prints for a 1.x install on PostgreSQL.
const POSTGRES_REPORT: &str = "This 1.x install keeps its data in PostgreSQL. import-report reads only \
    1.x installs on SQLite.\nStart 2.x with DATABASE_PROVIDER and DATABASE_CONNECTION_STRING set as \
    they were for 1.x. It imports the data; the report is then on the System page and in the \
    support pack.\n";
/// Added to the import report when 1.x ran on PostgreSQL and 2.x runs on SQLite.
const POSTGRES_NOTE: &str = "Your 1.x install kept its data in PostgreSQL. This install keeps it in \
    SQLite. To move it to PostgreSQL, open Settings > System > Database and enter a new, empty \
    database; the 1.x database cannot be used for that. The import only read the 1.x database, \
    so 1.x can still use it. DATABASE_PROVIDER and DATABASE_CONNECTION_STRING are no longer \
    needed and can be removed.";
/// Config key, set once the admin has read the import report.
const REPORT_SEEN_KEY: &str = "upgrade.report_seen";
/// Config key, set on installs imported from C#: `/view` still accepts STRM keys in
/// C#'s earlier form, and counts their use ([`LegacyStrm`]).
pub const LEGACY_STRM_KEY: &str = "upgrade.legacy_strm";

/// Use of C#'s earlier STRM key form, `hex(SHA-256(".ids/…_" + key))`, which retires
/// once nothing uses it (`infinidysk-lab:docs/strm-support-proposal.md` §5).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LegacyStrm {
    pub uses: u64,
    /// Unix milliseconds.
    pub last_used_ms: Option<i64>,
}

/// How often [`legacy_strm`]'s task adds the counted uses to [`LEGACY_STRM_KEY`].
const LEGACY_STRM_SAVE_EVERY: Duration = Duration::from_secs(60);

/// On an install imported from C#, the counter `/view` bumps for each STRM key in C#'s
/// earlier form, with a task adding its uses to [`LEGACY_STRM_KEY`] every minute and once
/// more at shutdown ([`LegacyStrmSaver::finish`]).
// ponytail: a crash loses the uses since the last save, at most a minute of them; the
// count only decides when the form retires.
pub async fn legacy_strm(db: &Db) -> Option<(Arc<AtomicU64>, LegacyStrmSaver)> {
    let config = match db.config().await {
        Ok(config) => config,
        Err(error) => {
            tracing::warn!(reason = %error, "reading the C# STRM key state failed");
            return None;
        }
    };
    stored_legacy_strm(config)?;
    Some(spawn_use_saver(db, "C# STRM key", |db, counter| {
        Box::pin(async move { save_legacy_strm(&db, &counter).await })
    }))
}

/// The folders of an imported app's root that showed the same files as another one.
pub(crate) async fn imported_aliases(db: &Db) -> Result<LegacyAliases, infinidysk_db::Error> {
    let state = stored_imported_paths(db.config().await?);
    Ok(LegacyAliases {
        folder: "__all__".to_owned(),
        names: state.map(|state| state.groups).unwrap_or_default(),
    })
}

/// The counter `Vfs::lookup` bumps for each file resolved through `legacy_paths`,
/// flushed to the owning import source every minute and
/// once more at shutdown.
pub(crate) async fn imported_paths(
    db: &Db,
) -> Result<(PathSource, Option<(Arc<AtomicU64>, LegacyStrmSaver)>), infinidysk_db::Error> {
    let config = db.config().await?;
    let source = PathSource::from_config(&config);
    let saver = stored_imported_paths(config).map(|_| {
        spawn_use_saver(db, "imported legacy path", move |db, counter| {
            Box::pin(async move { save_imported_paths(&db, &counter, source).await })
        })
    });
    Ok((source, saver))
}

/// On an install imported from altmount with STRM key hashes, the access state and usage
/// saver for `/api/files/stream`, flushed to [`ALTMOUNT_STRM_KEY`] every minute and once
/// more at shutdown.
pub async fn altmount_strm(db: &Db) -> Option<(infinidysk_webdav::AltmountStrm, LegacyStrmSaver)> {
    let config = match db.config().await {
        Ok(config) => config,
        Err(error) => {
            tracing::warn!(reason = %error, "reading the altmount STRM state failed");
            return None;
        }
    };
    let source = PathSource::from_config(&config);
    let mut state = stored_altmount_strm(config)?;
    let decypharr = if source == PathSource::Decypharr {
        match infinidysk_webdav::DecypharrStreams::load(
            db,
            &state.origin,
            state.decypharr_export.as_ref().map(|e| e.route.as_str()),
        )
        .await
        {
            Ok(streams) => Some(Arc::new(streams)),
            Err(error) => {
                tracing::warn!(reason = %error, "could not load Decypharr STRM verifiers");
                return None;
            }
        }
    } else {
        None
    };
    if decypharr.is_none() && state.key_hashes.is_empty() {
        return None;
    }
    if decypharr.is_none() && state.version < ALTMOUNT_STRM_VERSION {
        let mut upgraded = None;
        let writing = db.write_permit().await;
        let res = db
            .update_config_entry(ALTMOUNT_STRM_KEY, |current| {
                let mut stored = match serde_json::from_str::<AltmountStrm>(current) {
                    Ok(s) => s,
                    Err(error) => {
                        tracing::warn!(reason = %error, "stored altmount STRM state is invalid");
                        return None;
                    }
                };
                if stored.version >= ALTMOUNT_STRM_VERSION {
                    upgraded = Some(stored);
                    return None;
                }
                let mut hashes = Vec::with_capacity(stored.key_hashes.len());
                for h in &stored.key_hashes {
                    let trimmed = h.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let verifier = sha256_hex(trimmed);
                    if !hashes.contains(&verifier) {
                        hashes.push(verifier);
                    }
                }
                stored.key_hashes = hashes;
                stored.version = ALTMOUNT_STRM_VERSION;
                let json = serde_json::to_string(&stored).ok()?;
                upgraded = Some(stored);
                Some(json)
            })
            .await;
        drop(writing);
        match res {
            Ok(_) => match upgraded {
                Some(converted) => state = converted,
                None => return None,
            },
            Err(error) => {
                tracing::warn!(reason = %error, "upgrading altmount STRM key verifiers failed");
                return None;
            }
        }
        if state.key_hashes.is_empty() {
            return None;
        }
    }
    let (uses, saver) = spawn_use_saver(db, "imported STRM", move |db, counter| {
        Box::pin(async move { save_altmount_strm(&db, &counter, source).await })
    });
    Some((
        infinidysk_webdav::AltmountStrm {
            decypharr,
            key_hashes: state.key_hashes,
            uses,
        },
        saver,
    ))
}

fn sha256_hex(s: &str) -> String {
    let digest = Sha256::digest(s.as_bytes());
    let mut hex = String::with_capacity(64);
    for b in digest {
        let _ = write!(hex, "{b:02x}");
    }
    hex
}

fn spawn_use_saver<F>(db: &Db, what: &'static str, save: F) -> (Arc<AtomicU64>, LegacyStrmSaver)
where
    F: Fn(Db, Arc<AtomicU64>) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>
        + Send
        + 'static,
{
    let uses = Arc::new(AtomicU64::new(0));
    let stop = CancellationToken::new();
    let task = {
        let (counter, db, stop) = (Arc::clone(&uses), db.clone(), stop.clone());
        tokio::spawn(async move {
            let start = tokio::time::Instant::now() + LEGACY_STRM_SAVE_EVERY;
            let mut tick = tokio::time::interval_at(start, LEGACY_STRM_SAVE_EVERY);
            loop {
                tokio::select! {
                    () = stop.cancelled() => break,
                    _ = tick.tick() => save(db.clone(), Arc::clone(&counter)).await,
                }
            }
            save(db, counter).await;
        })
    };
    (uses, LegacyStrmSaver { what, stop, task })
}

/// The task that periodically flushes a legacy-compatibility usage counter to `config`.
/// Dropping it without [`finish`](Self::finish) (an early return during startup) aborts
/// the task without a final save, so the task never outlives its owner.
pub struct LegacyStrmSaver {
    what: &'static str,
    stop: CancellationToken,
    task: tokio::task::JoinHandle<()>,
}

impl LegacyStrmSaver {
    /// Saves the uses counted since the last save and stops the task. Call it once no
    /// request can count a use anymore and before the database closes. Gives up after
    /// `within`, so shutdown does not hang on the database.
    pub async fn finish(mut self, within: Duration) {
        self.stop.cancel();
        if tokio::time::timeout(within, &mut self.task).await.is_err() {
            // `Drop` aborts the task.
            tracing::warn!(
                what = self.what,
                reason = "the database did not answer in time",
                "legacy compatibility uses since the last save are not saved"
            );
        }
    }
}

impl Drop for LegacyStrmSaver {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// The saved [`LegacyStrm`] state in `config`; `None` on installs not imported from C#.
fn stored_legacy_strm(config: Vec<(String, String)>) -> Option<LegacyStrm> {
    config
        .into_iter()
        .find(|(k, _)| k == LEGACY_STRM_KEY)
        .map(|(_, v)| serde_json::from_str::<LegacyStrm>(&v).unwrap_or_default())
}

/// The saved [`AltmountPaths`] state in `config`; `None` when absent or corrupt.
fn stored_imported_paths(config: Vec<(String, String)>) -> Option<AltmountPaths> {
    let source = PathSource::from_config(&config);
    let (_, v) = config.into_iter().find(|(k, _)| k == source.key())?;
    match serde_json::from_str::<AltmountPaths>(&v) {
        Ok(state) => Some(state),
        Err(error) => {
            tracing::warn!(
                reason = %error,
                "stored imported path state is invalid"
            );
            None
        }
    }
}

/// The saved [`AltmountStrm`] state in `config`; `None` when absent or corrupt.
fn stored_altmount_strm(config: Vec<(String, String)>) -> Option<AltmountStrm> {
    let key = PathSource::from_config(&config).strm_key();
    let (_, v) = config.into_iter().find(|(k, _)| k == key)?;
    match serde_json::from_str::<AltmountStrm>(&v) {
        Ok(state) => Some(state),
        Err(error) => {
            tracing::warn!(
                reason = %error,
                "stored altmount STRM state is invalid"
            );
            None
        }
    }
}

/// Adds the uses in `counter` to [`LEGACY_STRM_KEY`] in one atomic write transaction;
/// skips if the flag was retired and keeps the count in `counter` on database error.
async fn save_legacy_strm(db: &Db, counter: &AtomicU64) {
    let n = counter.swap(0, Ordering::Relaxed);
    if n == 0 {
        return;
    }
    let writing = db.write_permit().await;
    let saved = db
        .update_config_entry(LEGACY_STRM_KEY, |current| {
            let mut state = serde_json::from_str::<LegacyStrm>(current).unwrap_or_default();
            state.uses = state.uses.saturating_add(n);
            state.last_used_ms = Some(infinidysk_db::now_ms());
            serde_json::to_string(&state).ok()
        })
        .await;
    if let Err(error) = saved {
        counter.fetch_add(n, Ordering::Relaxed);
        tracing::warn!(reason = %error, "could not save C# STRM key use");
    }
    drop(writing);
}

/// Held while an altmount use counter is flushed and by every reader that judges those
/// uses (retirement, the library view). A flush takes the hits out of its counter before
/// it commits them, so without this lock a reader could see them in neither place.
/// Take it after `db.write_permit()`, never before.
pub(crate) static ALTMOUNT_USES: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Extracts and zeroes the lower-63-bit pending hit count without disturbing
/// [`infinidysk_webdav::ALTMOUNT_RETIRED_BIT`].
fn take_altmount_uses(counter: &AtomicU64) -> u64 {
    let mut taken = 0;
    let _ = counter.try_update(Ordering::AcqRel, Ordering::Acquire, |v| {
        let count = v & !infinidysk_webdav::ALTMOUNT_RETIRED_BIT;
        if count == 0 {
            return None;
        }
        taken = count;
        Some(v & infinidysk_webdav::ALTMOUNT_RETIRED_BIT)
    });
    taken
}

/// Returns pending hits to the lower-63-bit counter after a failed DB flush, preserving
/// [`infinidysk_webdav::ALTMOUNT_RETIRED_BIT`].
fn restore_altmount_uses(counter: &AtomicU64, n: u64) {
    let _ = counter.try_update(Ordering::AcqRel, Ordering::Acquire, |v| {
        let retired = v & infinidysk_webdav::ALTMOUNT_RETIRED_BIT;
        let count = (v & !infinidysk_webdav::ALTMOUNT_RETIRED_BIT)
            .saturating_add(n)
            .min(infinidysk_webdav::ALTMOUNT_RETIRED_BIT - 1);
        Some(retired | count)
    });
}

/// Adds the uses in `counter` to the active path flag in one atomic write transaction;
/// skips if the flag was retired and keeps the count in `counter` on database error.
async fn save_imported_paths(db: &Db, counter: &AtomicU64, source: PathSource) {
    if counter.load(Ordering::Acquire) & !infinidysk_webdav::ALTMOUNT_RETIRED_BIT == 0 {
        return;
    }
    let writing = db.write_permit().await;
    let uses = ALTMOUNT_USES.lock().await;
    flush_imported_paths(db, counter, source).await;
    drop(uses);
    drop(writing);
}

/// Like [`save_imported_paths`], for callers that already hold `db.write_permit()` and
/// [`ALTMOUNT_USES`].
pub(crate) async fn flush_imported_paths(db: &Db, counter: &AtomicU64, source: PathSource) {
    let n = take_altmount_uses(counter);
    if n == 0 {
        return;
    }
    let saved = db
        .update_config_entry(source.key(), |current| {
            let mut state = match serde_json::from_str::<AltmountPaths>(current) {
                Ok(state) => state,
                Err(error) => {
                    tracing::warn!(
                        reason = %error,
                        "stored imported path state is invalid"
                    );
                    return None;
                }
            };
            state.uses = state.uses.saturating_add(n);
            state.last_used_ms = Some(infinidysk_db::now_ms());
            serde_json::to_string(&state).ok()
        })
        .await;
    if let Err(error) = saved {
        restore_altmount_uses(counter, n);
        tracing::warn!(reason = %error, "could not save imported path use");
    }
}

/// Adds the uses in `counter` to [`ALTMOUNT_STRM_KEY`] in one atomic write transaction;
/// skips if the flag was retired and keeps the count in `counter` on database error.
async fn save_altmount_strm(db: &Db, counter: &AtomicU64, source: PathSource) {
    if counter.load(Ordering::Acquire) & !infinidysk_webdav::ALTMOUNT_RETIRED_BIT == 0 {
        return;
    }
    let writing = db.write_permit().await;
    let uses = ALTMOUNT_USES.lock().await;
    flush_altmount_strm(db, counter, source).await;
    drop(uses);
    drop(writing);
}

/// Like [`save_altmount_strm`], for callers that already hold `db.write_permit()` and
/// [`ALTMOUNT_USES`].
pub(crate) async fn flush_altmount_strm(db: &Db, counter: &AtomicU64, source: PathSource) {
    let n = take_altmount_uses(counter);
    if n == 0 {
        return;
    }
    let saved = db
        .update_config_entry(source.strm_key(), |current| {
            let mut state = match serde_json::from_str::<AltmountStrm>(current) {
                Ok(state) => state,
                Err(error) => {
                    tracing::warn!(reason = %error, "stored altmount STRM state is invalid");
                    return None;
                }
            };
            state.uses = state.uses.saturating_add(n);
            state.last_used_ms = Some(infinidysk_db::now_ms());
            serde_json::to_string(&state).ok()
        })
        .await;
    if let Err(error) = saved {
        restore_altmount_uses(counter, n);
        tracing::warn!(reason = %error, "could not save altmount STRM use");
    }
}

/// Imports the C# install whose `/config` is `config` when this database is new, or
/// finishes an import a restart interrupted.
pub async fn import(db: &Db, config: &Path) -> anyhow::Result<()> {
    let vars: Vec<(String, String)> = std::env::vars().collect();
    import_with_progress(db, config, &vars, crate::config::DEFAULT_CACHE_DIR, |_| {}).await
}

#[derive(Debug, PartialEq, Eq)]
enum ImportPlan {
    None,
    CSharp,
    Decypharr {
        dir: PathBuf,
    },
    Altmount {
        dir: PathBuf,
        seen_as: PathBuf,
    },
    /// An interrupted import cannot resume until the admin restores its source.
    ResumeBlocked(String),
}

fn env_var<'a>(vars: &'a [(String, String)], name: &str) -> Option<&'a str> {
    vars.iter()
        .find(|(k, _)| k == name)
        .map(|(_, v)| v.trim())
        .filter(|v| !v.is_empty())
}

fn parse_import_from(
    vars: &[(String, String)],
) -> anyhow::Result<Option<(SourceKind, PathBuf, PathBuf)>> {
    let Some(raw) = env_var(vars, IMPORT_FROM_VAR) else {
        return Ok(None);
    };
    let Some((source, path)) = raw.split_once(':') else {
        anyhow::bail!(
            "{IMPORT_FROM_VAR} must be formatted as altmount:<folder> or decypharr:<folder>"
        );
    };
    let path = path.trim();
    let kind = if source.eq_ignore_ascii_case("altmount") {
        SourceKind::Altmount
    } else if source.eq_ignore_ascii_case("decypharr") {
        SourceKind::Decypharr
    } else {
        anyhow::bail!(
            "unknown source in {IMPORT_FROM_VAR}; supported sources are altmount and decypharr"
        )
    };
    anyhow::ensure!(
        !path.is_empty(),
        "{IMPORT_FROM_VAR} must include the path to the source folder"
    );
    let seen_as =
        env_var(vars, IMPORT_SEEN_AS_VAR).unwrap_or(infinidysk_import::altmount::DEFAULT_SEEN_AS);
    Ok(Some((kind, PathBuf::from(path), PathBuf::from(seen_as))))
}

/// Decides which one-time import (if any) must run at startup.
async fn import_plan(
    db: &Db,
    config: &Path,
    vars: &[(String, String)],
) -> anyhow::Result<ImportPlan> {
    let rows = db.config().await?;
    let cs_state = rows
        .iter()
        .find(|(k, _)| k == STATE_KEY)
        .map(|(_, v)| v.as_str());
    let am_state = rows
        .iter()
        .find(|(k, _)| k == ALTMOUNT_STATE_KEY)
        .map(|(_, v)| v.as_str());

    let dp_state = rows
        .iter()
        .find(|(k, _)| k == DECYPHARR_STATE_KEY)
        .map(|(_, v)| v.as_str());
    if dp_state == Some("\"started\"") {
        return Ok(match parse_import_from(vars) {
            Ok(Some((SourceKind::Decypharr, dir, _))) => ImportPlan::Decypharr { dir },
            _ => ImportPlan::ResumeBlocked(format!(
                "restore {IMPORT_FROM_VAR}=decypharr:<folder> and the original read-only source to finish the interrupted Decypharr import"
            )),
        });
    }
    if am_state == Some("\"started\"") {
        return match parse_import_from(vars) {
            Ok(Some((SourceKind::Altmount, dir, seen_as))) => {
                Ok(ImportPlan::Altmount { dir, seen_as })
            }
            Ok(_) => Ok(ImportPlan::ResumeBlocked(format!(
                "an interrupted altmount import must finish before starting normally; \
                 restore {IMPORT_FROM_VAR}=altmount:<folder> and the read-only mount, then retry"
            ))),
            Err(error) => Ok(ImportPlan::ResumeBlocked(error.to_string())),
        };
    }
    if let Some(state) = cs_state
        && state != "\"done\""
    {
        return Ok(ImportPlan::CSharp);
    }
    if dp_state == Some("\"done\"") {
        if env_var(vars, IMPORT_FROM_VAR).is_some() {
            tracing::warn!(
                reason = "Decypharr import already completed",
                "remove INFINIDYSK_IMPORT_FROM and the read-only source mount"
            );
        }
        return Ok(ImportPlan::None);
    }
    if am_state == Some("\"done\"") {
        if env_var(vars, IMPORT_FROM_VAR).is_some() {
            tracing::warn!(
                var = IMPORT_FROM_VAR,
                "altmount import already completed; remove INFINIDYSK_IMPORT_FROM and the read-only mount"
            );
        }
        return Ok(ImportPlan::None);
    }
    if cs_state == Some("\"done\"") {
        anyhow::ensure!(
            env_var(vars, IMPORT_FROM_VAR).is_none(),
            "cannot import another source into a database already imported from C# 1.x; start with a fresh /config"
        );
        return Ok(ImportPlan::None);
    }

    let import_from = parse_import_from(vars)?;
    let has_csharp = !matches!(infinidysk_import::source(config, vars), Ok(Source::None));
    if let Some((source, dir, seen_as)) = import_from {
        anyhow::ensure!(
            !has_csharp,
            "both a C# 1.x install in {} and {IMPORT_FROM_VAR} are present; \
             use a fresh /config for an external import",
            config.display()
        );
        anyhow::ensure!(
            db.is_fresh().await?,
            "cannot import into a database that already has data; start with a fresh /config"
        );
        return Ok(match source {
            SourceKind::Decypharr => ImportPlan::Decypharr { dir },
            SourceKind::Altmount => ImportPlan::Altmount { dir, seen_as },
            SourceKind::CSharp => ImportPlan::CSharp,
        });
    }
    if !has_csharp {
        return Ok(ImportPlan::None);
    }
    Ok(if db.is_fresh().await? {
        ImportPlan::CSharp
    } else {
        ImportPlan::None
    })
}

/// Whether an import runs. An interrupted import always resumes, so a source that
/// disappeared shows its reason instead of a half-imported start. A 1.x install whose
/// source cannot be read counts too, so its reason shows on the upgrade screen.
async fn import_needed(db: &Db, config: &Path, vars: &[(String, String)]) -> anyhow::Result<bool> {
    Ok(!matches!(
        import_plan(db, config, vars).await?,
        ImportPlan::None
    ))
}

async fn import_with_progress(
    db: &Db,
    config: &Path,
    vars: &[(String, String)],
    default_cache_dir: &str,
    progress: impl Fn(infinidysk_import::Progress) + Sync,
) -> anyhow::Result<()> {
    match import_plan(db, config, vars).await? {
        ImportPlan::None => return Ok(()),
        ImportPlan::ResumeBlocked(reason) => anyhow::bail!("{reason}"),
        ImportPlan::Decypharr { dir } => {
            return Box::pin(decypharr::import(
                db,
                &dir,
                vars,
                default_cache_dir,
                progress,
            ))
            .await;
        }
        ImportPlan::Altmount { dir, seen_as } => {
            return Box::pin(import_altmount_with_progress(
                db,
                config,
                &dir,
                &seen_as,
                vars,
                default_cache_dir,
                progress,
            ))
            .await;
        }
        ImportPlan::CSharp => {}
    }
    tracing::info!(config = %config.display(), "importing or resuming the C# install");
    let from_postgres = match infinidysk_import::source(config, vars)? {
        Source::Postgres(connection) => {
            let copied = Box::pin(copy_v1_postgres(
                config,
                &connection,
                vars,
                crate::database::LIMITS.stall,
                &progress,
            ))
            .await;
            if let Err(error) = copied {
                if let Err(error) = infinidysk_import::postgres::remove_staged(config) {
                    tracing::warn!(reason = %error, "could not remove a partial copy of the 1.x PostgreSQL database");
                }
                return Err(error);
            }
            true
        }
        Source::Sqlite | Source::None => {
            infinidysk_import::postgres::remove_staged(config)?;
            false
        }
    };
    let survey = infinidysk_import::survey_with_progress(config, &progress).await?;
    anyhow::ensure!(
        survey.supported(),
        "the C# install is too old to import; update it to v1.3.0 or later, \
         start it once, then switch"
    );
    let cs = Config::read(config, vars.iter().cloned()).await?;
    let mut upgrade = settings(&cs, default_cache_dir)?;
    if from_postgres && !db.is_postgres() {
        upgrade.notes.push(POSTGRES_NOTE.to_owned());
    }
    db.write_config(&[(STATE_KEY, "\"started\"")], &[]).await?;

    let quotas = Quotas::load(db.clone()).await?;
    quotas.configure(&upgrade.settings.providers);
    quotas.seed(&upgrade.quota_used).await;
    // A 1.x install has no provider proxy; one set by variable applies before the
    // first provider read.
    let proxy = {
        let supplied =
            crate::config::check_supplied(&crate::config::parse_overrides(vars.iter().cloned())?)?
                .network
                .provider_proxy;
        supplied.validate()?;
        crate::app::provider_proxy(&supplied)?
    };
    let client = Client::new(crate::app::providers(
        &upgrade.settings.providers,
        &proxy,
        &quotas,
        &Arc::new(Bandwidth::new(crate::app::download_limit(
            &upgrade.settings,
        ))),
    )?);
    let imports = &upgrade.settings.imports;
    let storage_root = match imports.strategy {
        ImportStrategy::Strm => imports.strm_dir.clone(),
        ImportStrategy::Symlinks => format!("{}/completed-symlinks", upgrade.settings.mount.dir),
    };
    let imported =
        infinidysk_import::apply_with_progress(config, db, &client, &storage_root, progress)
            .await?;
    drop(client);
    // A resumed import keeps the handoffs an earlier build recorded without a job, and
    // `HANDOFF_JOBS_KEY` below stops the start-up pass from tying them later. Runs while
    // the PostgreSQL copy is still staged.
    let filled = infinidysk_import::fill_handoff_jobs(config, db).await?;
    if filled > 0 {
        tracing::info!(
            files = filled,
            "tied C# STRM files and symlinks to their jobs"
        );
    }

    let mut store =
        ConfigStore::load_in(db.clone(), std::iter::empty(), default_cache_dir.to_owned()).await?;
    if let Err(error) = store.save(upgrade.settings.clone()).await {
        // Defaults without an admin account would open setup to anyone.
        anyhow::ensure!(
            !upgrade.settings.auth.oidc.enabled() || cs.admin.is_some(),
            "saving the settings carried over from 1.x failed ({error}); without them \
             single sign-on would be off and 1.x had no local admin account"
        );
        upgrade.notes.push(format!(
            "settings not carried over ({error}); set them up again"
        ));
    }
    store.generate_missing_secrets().await?;
    if let Some((user, hash)) = &cs.admin {
        db.create_admin(user, hash).await?;
    }
    let legacy = upgrade.webdav_hash.clone().map(|hash| LegacyWebDav {
        hash,
        replaced: store.settings().webdav.password.0.clone(),
    });
    let mut text = describe(&survey, &cs, &upgrade)?;
    text.push_str(&imported.to_string());
    let running = serde_json::to_string(crate::update::running())?;
    let mut set = vec![
        (STATE_KEY, "\"done\"".to_owned()),
        (REPORT_KEY, serde_json::to_string(&text)?),
        (
            LEGACY_STRM_KEY,
            serde_json::to_string(&LegacyStrm::default())?,
        ),
        (HANDOFF_JOBS_KEY, "true".to_owned()),
        (crate::release_notes::VERSION_KEY, running.clone()),
        (crate::release_notes::SINCE_KEY, running),
    ];
    if let Some(legacy) = legacy {
        set.push((WEBDAV_KEY, serde_json::to_string(&legacy)?));
    }
    // Library links to skipped files look dead. Written with "done", so no maintenance
    // run sees a finished import without the review.
    if imported.skipped_count > 0 {
        set.push((crate::maintenance::DEAD_LINKS_REVIEW_KEY, "true".to_owned()));
    }
    let set: Vec<(&str, &str)> = set.iter().map(|(k, v)| (*k, v.as_str())).collect();
    // Before "done": a later import never runs again to remove it.
    infinidysk_import::postgres::remove_staged(config)?;
    db.write_config(&set, &[]).await?;
    tracing::info!(
        files = imported.files,
        skipped = imported.skipped_count,
        history = imported.history,
        "imported the C# install"
    );
    Ok(())
}

/// Removes the temporary copy of altmount's PostgreSQL database from `/config` on error,
/// panic, or task cancellation. Call [`Self::remove`] before writing `"done"` so I/O errors
/// propagate on the normal path.
struct StagedAltmountGuard<'a>(Option<&'a Path>);

impl<'a> StagedAltmountGuard<'a> {
    const fn new(config: &'a Path) -> Self {
        Self(Some(config))
    }

    fn remove(mut self) -> Result<(), infinidysk_import::altmount::Error> {
        if let Some(config) = self.0.take() {
            infinidysk_import::altmount::postgres::remove_staged(config)?;
        }
        Ok(())
    }
}

impl Drop for StagedAltmountGuard<'_> {
    fn drop(&mut self) {
        if let Some(config) = self.0.take()
            && let Err(error) = infinidysk_import::altmount::postgres::remove_staged(config)
        {
            tracing::warn!(
                reason = %error,
                "could not remove the temporary copy of the altmount PostgreSQL database"
            );
        }
    }
}

async fn import_altmount_with_progress(
    db: &Db,
    config: &Path,
    dir: &Path,
    seen_as: &Path,
    vars: &[(String, String)],
    default_cache_dir: &str,
    progress: impl Fn(infinidysk_import::Progress) + Sync,
) -> anyhow::Result<()> {
    tracing::info!(dir = %dir.display(), "importing or resuming the altmount install");
    let (staged, staged_guard) = if let Some(dsn) = infinidysk_import::altmount::postgres_dsn(dir)?
    {
        let guard = StagedAltmountGuard::new(config);
        Box::pin(copy_altmount_postgres(
            config,
            &dsn,
            crate::database::LIMITS.stall,
            &progress,
        ))
        .await?;
        (
            Some(config.join(infinidysk_import::altmount::postgres::STAGED)),
            Some(guard),
        )
    } else {
        infinidysk_import::altmount::postgres::remove_staged(config)?;
        (None, None)
    };
    let survey =
        infinidysk_import::altmount::survey_with_staged(dir, seen_as, staged.as_deref(), &progress)
            .await?;
    anyhow::ensure!(
        survey.supported(),
        "the altmount database is too old to import; upgrade altmount to migration {} or later first",
        infinidysk_import::altmount::OLDEST_MIGRATION
    );
    anyhow::ensure!(
        !survey.strategy.eq_ignore_ascii_case("NONE"),
        "altmount import strategy NONE is not supported; switch altmount to SYMLINK or STRM first"
    );
    let install =
        infinidysk_import::altmount::read_settings_with_staged(dir, seen_as, staged.as_deref())
            .await?;
    let source_id =
        infinidysk_import::altmount::source_id_with_staged(dir, seen_as, staged.as_deref()).await?;
    let existing_cfg = db.config().await?;
    let resuming = existing_cfg
        .iter()
        .any(|(k, v)| k == ALTMOUNT_STATE_KEY && v == "\"started\"");
    if resuming {
        let recorded = existing_cfg
            .iter()
            .find(|(k, _)| k == ALTMOUNT_SOURCE_KEY)
            .and_then(|(_, v)| serde_json::from_str::<String>(v).ok());
        anyhow::ensure!(
            recorded.as_deref() == Some(source_id.as_str()),
            "the altmount folder in {} does not match the installation that started this import; \
             mount the original altmount folder to finish resuming, or start with a fresh /config",
            dir.display()
        );
    } else {
        let source_json = serde_json::to_string(&source_id)?;
        db.write_config(
            &[
                (ALTMOUNT_STATE_KEY, "\"started\""),
                (ALTMOUNT_SOURCE_KEY, &source_json),
            ],
            &[],
        )
        .await?;
    }

    let overrides = crate::config::parse_overrides(vars.iter().cloned())?;
    let supplied = crate::config::check_supplied(&overrides)?;
    supplied.network.provider_proxy.validate()?;
    let public_url_override = crate::config::overrides_path(&overrides, &["network", "public_url"])
        .then_some(supplied.network.public_url.as_str());
    let upgrade =
        altmount_settings_with_public_url(&install, default_cache_dir, public_url_override);
    // Startup applies the variables on top of the saved settings; check that pair now,
    // before "done" makes the import skip on the next start.
    if let Err(error) =
        crate::config::check_saved_with(&upgrade.settings, &overrides, default_cache_dir)
    {
        anyhow::bail!(
            "the settings carried over from altmount do not work with the INFINIDYSK__ \
             variables that are set ({error}); change or remove that variable and restart \
             to finish the import"
        );
    }

    let providers_overridden = crate::config::overrides_path(&overrides, &["providers"]);
    let effective_providers = if providers_overridden {
        &supplied.providers
    } else {
        &upgrade.settings.providers
    };
    let quotas = Quotas::load(db.clone()).await?;
    // A resumed import stored these counters with the earlier attempts' probe usage on top
    // of the source balance; seed only the counters no attempt stored yet.
    let unseeded: Vec<(Uuid, u64)> = upgrade
        .quota_used
        .iter()
        .filter(|(id, _)| !quotas.tracks(*id))
        .copied()
        .collect();
    quotas.configure(effective_providers);
    if !providers_overridden {
        quotas.seed(&unseeded).await;
    }
    let proxy = crate::app::provider_proxy(&supplied.network.provider_proxy)?;
    let client = Client::new(crate::app::providers(
        effective_providers,
        &proxy,
        &quotas,
        &Arc::new(Bandwidth::new(crate::app::download_limit(
            &upgrade.settings,
        ))),
    )?);
    let queue_dir = env_var(vars, IMPORT_QUEUE_DIR_VAR).map(PathBuf::from);
    let imported = infinidysk_import::altmount::apply_with_queue_dir_and_staged(
        dir,
        seen_as,
        queue_dir.as_deref(),
        staged.as_deref(),
        db,
        &client,
        progress,
    )
    .await;
    drop(client);
    // Probes downloaded articles; store those bytes, even when the import failed, or the
    // next attempt reloads the balance from before these probes.
    quotas.flush().await;
    let imported = imported?;

    if imported.retryable_failures > 0 {
        anyhow::bail!(
            "altmount import paused with {} retryable failure(s) (unreachable provider, \
             unmounted .altmount-queue folder, or unreadable NZB); {} file(s) already committed — \
             fix the error and restart to resume",
            imported.retryable_failures,
            imported.files
        );
    }

    let mut store =
        ConfigStore::load_in(db.clone(), std::iter::empty(), default_cache_dir.to_owned()).await?;
    if let Err(error) = store.save(upgrade.settings.clone()).await {
        anyhow::bail!(
            "saving the settings carried over from altmount failed ({error}); \
             fix the configuration (for example, choose a config folder outside the mount path) \
             and restart to finish the import"
        );
    }
    if providers_overridden && !upgrade.quota_used.is_empty() {
        quotas.configure(&upgrade.settings.providers);
        quotas.seed(&upgrade.quota_used).await;
    }
    store.generate_missing_secrets().await?;

    let mut text = survey.to_string();
    if !upgrade.notes.is_empty() {
        text.push_str("\nNotes:\n");
        for note in &upgrade.notes {
            let _ = writeln!(text, "  - {note}");
        }
    }
    text.push_str(&imported.to_string());

    let running = serde_json::to_string(crate::update::running())?;
    let mut set = vec![
        (ALTMOUNT_STATE_KEY, "\"done\"".to_owned()),
        (REPORT_KEY, serde_json::to_string(&text)?),
        (crate::release_notes::VERSION_KEY, running.clone()),
        (crate::release_notes::SINCE_KEY, running),
    ];
    let mount_dir = install.config.mount_dir().trim_end_matches('/').to_owned();
    if !mount_dir.is_empty() || db.has_legacy_paths().await? {
        set.push((
            ALTMOUNT_PATHS_KEY,
            serde_json::to_string(&AltmountPaths {
                mount_dir,
                uses: 0,
                last_used_ms: None,
                ..AltmountPaths::default()
            })?,
        ));
    }
    if !install.strm_key_hashes.is_empty() {
        set.push((
            ALTMOUNT_STRM_KEY,
            serde_json::to_string(&AltmountStrm {
                version: ALTMOUNT_STRM_VERSION,
                origin: install.config.strm_origin(),
                decypharr_export: None,
                key_hashes: install.strm_key_hashes.clone(),
                uses: 0,
                last_used_ms: None,
            })?,
        ));
    }
    if imported.skipped_count > 0 {
        set.push((crate::maintenance::DEAD_LINKS_REVIEW_KEY, "true".to_owned()));
    }
    if survey.postgres && !db.is_postgres() {
        tracing::info!(
            "imported altmount's PostgreSQL database into infinidysk's SQLite database; \
             move to PostgreSQL under Settings -> System -> Database if you want PostgreSQL here"
        );
    }
    let set: Vec<(&str, &str)> = set.iter().map(|(k, v)| (*k, v.as_str())).collect();
    // Before "done": a later import never runs again to remove it.
    if let Some(guard) = staged_guard {
        guard.remove()?;
    }
    db.write_config(&set, &[ALTMOUNT_SOURCE_KEY]).await?;
    tracing::info!(
        files = imported.files,
        skipped = imported.skipped_count,
        history = imported.history,
        "imported the altmount install"
    );
    Ok(())
}

/// Copies the altmount PostgreSQL tables; fails when no progress is reported for `stall`.
async fn copy_altmount_postgres(
    config: &Path,
    dsn: &str,
    stall: Duration,
    progress: &(impl Fn(infinidysk_import::Progress) + Sync),
) -> anyhow::Result<()> {
    let beat = crate::database::Beat::new();
    let report = |p| {
        beat.touch();
        progress(p);
    };
    let copy = infinidysk_import::altmount::postgres::stage(config, dsn, &report);
    crate::database::watchdog(stall, &beat, async { Ok(copy.await?) }).await
}

/// Copies the 1.x PostgreSQL tables; fails when no progress is reported for `stall`.
async fn copy_v1_postgres(
    config: &Path,
    connection: &str,
    vars: &[(String, String)],
    stall: Duration,
    progress: &(impl Fn(infinidysk_import::Progress) + Sync),
) -> anyhow::Result<()> {
    let env = |name: &str| vars.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone());
    let beat = crate::database::Beat::new();
    let report = |p| {
        beat.touch();
        progress(p);
    };
    let copy = infinidysk_import::postgres::stage(config, connection, &env, &report);
    crate::database::watchdog(stall, &beat, async { Ok(copy.await?) }).await
}

/// Config key set once a finished C# import has its STRM and symlink handoffs tied to
/// their jobs.
const HANDOFF_JOBS_KEY: &str = "upgrade.handoff_jobs";

/// Ties the STRM files and symlinks an earlier C# import recorded without a job to their
/// job, so cleanup removes them with the job's history row. Runs once; a run that fails
/// runs again on the next start.
// ponytail: remove with the importer; it only matters to installs imported before
// handoffs carried their job.
pub async fn fill_handoff_jobs_migrated(db: &Db, config: &Path) {
    let stored = match db.config().await {
        Ok(stored) => stored,
        Err(error) => {
            tracing::warn!(reason = %error, "could not read the C# import state");
            return;
        }
    };
    let done = stored
        .iter()
        .any(|(key, value)| key == STATE_KEY && value == r#""done""#);
    if !done || stored.iter().any(|(k, _)| k == HANDOFF_JOBS_KEY) {
        return;
    }
    if config.join("db.sqlite").is_file() {
        match infinidysk_import::fill_handoff_jobs(config, db).await {
            Ok(n) => tracing::info!(files = n, "tied C# STRM files and symlinks to their jobs"),
            Err(error) => {
                tracing::warn!(reason = %error, "could not tie C# STRM files and symlinks to their jobs");
                return;
            }
        }
    } else {
        tracing::warn!(
            reason = "the C# database is gone",
            "could not tie C# STRM files and symlinks to their jobs; they are removed with their file"
        );
    }
    if let Err(error) = db.write_config(&[(HANDOFF_JOBS_KEY, "true")], &[]).await {
        tracing::warn!(reason = %error, "could not record the C# handoff jobs");
    }
}

#[derive(Clone, Serialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum UpgradeState {
    /// No import ran.
    None,
    Importing,
    Done,
    /// Nothing but the UI is served until a retry succeeds.
    Failed,
}

#[derive(Clone, Serialize, ToSchema)]
pub struct UpgradeStatus {
    pub state: UpgradeState,
    /// Why the import failed.
    pub error: Option<String>,
    /// When that attempt failed, Unix milliseconds.
    pub failed_at_ms: Option<i64>,
    pub progress: Option<UpgradeProgress>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum UpgradeStage {
    /// Copying the 1.x tables from PostgreSQL.
    Copying,
    /// Reading the source database and every file's metadata.
    Checking,
    Directories,
    Nzbs,
    Files,
    /// History, queue and settings.
    Finishing,
}

impl From<infinidysk_import::Stage> for UpgradeStage {
    fn from(stage: infinidysk_import::Stage) -> Self {
        use infinidysk_import::Stage;
        match stage {
            Stage::Copying => Self::Copying,
            Stage::Checking => Self::Checking,
            Stage::Directories => Self::Directories,
            Stage::Nzbs => Self::Nzbs,
            Stage::Files => Self::Files,
            Stage::Finishing => Self::Finishing,
        }
    }
}

#[derive(Clone, Serialize, ToSchema)]
pub struct UpgradeProgress {
    pub stage: UpgradeStage,
    /// Items this stage has finished; in `files`, files written.
    pub done: u64,
    /// Items this stage has to do in this attempt, excluding earlier attempts' work;
    /// absent while counting.
    pub total: Option<u64>,
    /// Files not carried over in `files`.
    pub skipped: u64,
    /// Estimated seconds left in this stage; absent until measurable.
    pub eta_seconds: Option<u64>,
}

impl UpgradeProgress {
    /// `elapsed` is the time since this stage began.
    fn new(progress: infinidysk_import::Progress, elapsed: Duration) -> Self {
        let completed = progress.done.saturating_add(progress.skipped);
        let remaining = progress
            .total
            .map_or(0, |total| total.saturating_sub(completed));
        let eta_seconds = if completed > 0 && remaining > 0 {
            elapsed
                .as_millis()
                .checked_mul(u128::from(remaining))
                .map(|millis| millis.div_ceil(u128::from(completed) * 1000))
                .and_then(|seconds| u64::try_from(seconds).ok())
                .map(|seconds| seconds.max(1))
        } else {
            None
        };
        Self {
            stage: progress.stage.into(),
            done: progress.done,
            total: progress.total,
            skipped: progress.skipped,
            eta_seconds,
        }
    }
}

#[derive(Default)]
struct ProgressClock {
    stage: Option<infinidysk_import::Stage>,
    started: Option<Instant>,
}

impl ProgressClock {
    fn elapsed(&mut self, progress: infinidysk_import::Progress, now: Instant) -> Duration {
        if self.stage != Some(progress.stage) || progress.total.is_none() {
            self.stage = Some(progress.stage);
            self.started = None;
        }
        if progress.total.is_none() {
            return Duration::ZERO;
        }
        now.duration_since(*self.started.get_or_insert(now))
    }
}

impl UpgradeStatus {
    fn importing() -> Self {
        Self {
            state: UpgradeState::Importing,
            error: None,
            failed_at_ms: None,
            progress: None,
        }
    }
}

#[derive(Serialize, ToSchema)]
pub struct ImportReport {
    /// What the import carried over and left behind.
    pub report: Option<String>,
    pub seen: bool,
}

/// Whether this install was imported, or its import failed. No sign-in needed.
#[utoipa::path(get, path = "/api/v1/upgrade/status", tag = "upgrade", security(()),
    responses((status = 200, body = UpgradeStatus)))]
pub(crate) async fn get_upgrade_status(
    State(admin): State<Arc<Admin>>,
) -> Result<Json<UpgradeStatus>, Fail> {
    let done = admin.queue.db().config().await?.iter().any(|(k, v)| {
        matches!(
            k.as_str(),
            STATE_KEY | ALTMOUNT_STATE_KEY | DECYPHARR_STATE_KEY
        ) && v == "\"done\""
    });
    Ok(Json(UpgradeStatus {
        state: if done {
            UpgradeState::Done
        } else {
            UpgradeState::None
        },
        error: None,
        failed_at_ms: None,
        progress: None,
    }))
}

/// What the import carried over and left behind, and whether it was seen.
#[utoipa::path(get, path = "/api/v1/upgrade/report", tag = "upgrade",
    responses((status = 200, body = ImportReport)))]
pub(crate) async fn get_upgrade_report(
    State(admin): State<Arc<Admin>>,
) -> Result<Json<ImportReport>, Fail> {
    let config = admin.queue.db().config().await?;
    let get = |key: &str| {
        config
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    };
    Ok(Json(ImportReport {
        report: get(REPORT_KEY).and_then(|v| serde_json::from_str(v).ok()),
        seen: get(REPORT_SEEN_KEY).is_some(),
    }))
}

/// Marks the import report as seen.
#[utoipa::path(post, path = "/api/v1/upgrade/report/seen", tag = "upgrade",
    responses((status = 204)))]
pub(crate) async fn post_upgrade_report_seen(
    State(admin): State<Arc<Admin>>,
) -> Result<StatusCode, Fail> {
    admin
        .queue
        .db()
        .write_config(&[(REPORT_SEEN_KEY, "true")], &[])
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Runs the import again; only while it has failed. No sign-in needed: the install has
/// no accounts yet.
#[utoipa::path(post, path = "/api/v1/upgrade/retry", tag = "upgrade", security(()),
    responses((status = 202), (status = 503)))]
pub(crate) async fn post_upgrade_retry(State(server): State<Arc<UpgradeServer>>) -> Response {
    let accepted = server.status.send_if_modified(|status| {
        if matches!(status.state, UpgradeState::Failed) {
            *status = UpgradeStatus::importing();
            true
        } else {
            false
        }
    });
    if accepted {
        server.retry.notify_one();
        StatusCode::ACCEPTED.into_response()
    } else {
        upgrade_unavailable()
    }
}

pub(crate) struct UpgradeServer {
    status: watch::Sender<UpgradeStatus>,
    retry: Notify,
}

fn upgrade_unavailable() -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        [(header::RETRY_AFTER, "60")],
        Json(serde_json::json!({
            "error": "The import is in progress or awaiting retry. Open the web UI for its status."
        })),
    )
        .into_response()
}

fn upgrade_router(server: Arc<UpgradeServer>) -> Router {
    Router::new()
        .route(
            "/api/v1/upgrade/status",
            get(|State(server): State<Arc<UpgradeServer>>| async move {
                (
                    [(header::CACHE_CONTROL, "no-store")],
                    Json(server.status.borrow().clone()),
                )
            }),
        )
        .route("/api/v1/upgrade/retry", post(post_upgrade_retry))
        .route(
            "/api/v1/database/cutover",
            get(crate::database::get_cutover_none),
        )
        .route(
            crate::healthcheck::PATH,
            get(|State(server): State<Arc<UpgradeServer>>| async move {
                use crate::healthcheck::{Check, Report};
                let failed = matches!(server.status.borrow().state, UpgradeState::Failed);
                Report::new([("import", if failed { Check::Fail } else { Check::Pending })])
            }),
        )
        .fallback(|| async { upgrade_unavailable() })
        .with_state(server)
        .layer(axum::middleware::from_fn(crate::ui::serve))
}

/// Serves import progress and retries until the upgrade finishes or `cancel` fires.
/// The SAB API and `WebDAV` answer 503 until the returned listener serves the full app.
pub async fn serve_import(
    listener: TcpListener,
    db: &Db,
    config: &Path,
    default_cache_dir: &str,
    cancel: &CancellationToken,
) -> anyhow::Result<TcpListener> {
    let vars: Vec<(String, String)> = std::env::vars().collect();
    // Fatal trigger errors (non-fresh DB, C# + env var conflict, malformed env var)
    // fail startup fast instead of hanging on the upgrade screen.
    if matches!(import_plan(db, config, &vars).await?, ImportPlan::None)
        && matches!(
            infinidysk_import::legacy_repairs::needed(config, db).await,
            Ok(false)
        )
    {
        return Ok(listener);
    }
    let listener = listener.into_std()?;
    let next = listener.try_clone()?;
    let server = Arc::new(UpgradeServer {
        status: watch::channel(UpgradeStatus::importing()).0,
        retry: Notify::new(),
    });
    let stop = CancellationToken::new();
    let serving = axum::serve(
        TcpListener::from_std(listener)?,
        upgrade_router(Arc::clone(&server)),
    )
    .with_graceful_shutdown(stop.clone().cancelled_owned())
    .into_future();
    tokio::pin!(serving);
    let importing = async {
        loop {
            let clock = std::sync::Mutex::new(ProgressClock::default());
            let result = match import_needed(db, config, &vars).await {
                Err(error) => Err(error),
                Ok(false) => infinidysk_import::legacy_repairs::stage(config, db)
                    .await
                    .map_err(Into::into),
                Ok(true) => {
                    import_with_progress(db, config, &vars, default_cache_dir, |progress| {
                        let elapsed = clock
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .elapsed(progress, Instant::now());
                        server.status.send_modify(|status| {
                            status.progress = Some(UpgradeProgress::new(progress, elapsed));
                        });
                    })
                    .await
                }
            };
            match result {
                Ok(()) => break,
                Err(error) => {
                    let reason = format!("{error:#}");
                    tracing::warn!(%reason, "import failed. Retry in the web UI");
                    server.status.send_modify(|status| {
                        status.state = UpgradeState::Failed;
                        status.error = Some(reason);
                        status.failed_at_ms = Some(infinidysk_db::now_ms());
                    });
                    server.retry.notified().await;
                    tracing::info!("retrying the import");
                }
            }
        }
    };
    tokio::select! {
        () = cancel.cancelled() => {},
        () = importing => {},
        result = &mut serving => {
            result?;
            anyhow::bail!("the upgrade HTTP server stopped unexpectedly");
        }
    }
    stop.cancel();
    serving.await?;
    Ok(TcpListener::from_std(next)?)
}

fn describe(
    survey: &infinidysk_import::Survey,
    cs: &Config,
    upgrade: &Upgrade,
) -> anyhow::Result<String> {
    let mut out = survey.to_string();
    let Upgrade {
        settings: s,
        webdav_hash,
        quota_used,
        notes,
    } = upgrade;
    let on = |b: bool| if b { "on" } else { "off" };
    let kept = |secret: &Secret| if secret.0.is_empty() { "new" } else { "kept" };
    let webdav_password = match (&webdav_hash, s.webdav.password.0.is_empty()) {
        (Some(_), _) => "accepted from C# at the first sign-in",
        (None, false) => "kept",
        (None, true) => "new",
    };
    writeln!(out, "Settings:")?;
    writeln!(
        out,
        "  admin login: {}",
        if cs.admin.is_some() {
            "accepted from C# at the first sign-in"
        } else if s.auth.oidc.enabled() {
            "none; sign in with SSO"
        } else {
            "created at first visit"
        }
    )?;
    writeln!(out, "  SAB API key {}", kept(&s.sab.api_key))?;
    writeln!(
        out,
        "  categories: {} (manual: {})",
        s.sab.categories.join(", "),
        s.sab.manual_category
    )?;
    writeln!(out, "  mount dir: {}", s.mount.dir)?;
    writeln!(out, "  public URL: {}", s.network.public_url)?;
    writeln!(
        out,
        "  single sign-on: {}",
        if s.auth.oidc.enabled() {
            s.auth.oidc.issuer.as_str()
        } else {
            "off"
        }
    )?;
    writeln!(
        out,
        "  import strategy {:?}; STRM directory {}; STRM key {}; library folders: {}",
        s.imports.strategy,
        s.imports.strm_dir,
        kept(&s.imports.strm_key),
        s.imports
            .library_dirs
            .iter()
            .map(|d| d.path.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    )?;
    writeln!(
        out,
        "  WebDAV user {}, password {webdav_password}",
        s.webdav.user,
    )?;
    writeln!(
        out,
        "  imports at once: {}; extra blocklist: {}",
        s.queue.concurrency,
        s.queue.extra_blocklist.join(", ")
    )?;
    writeln!(
        out,
        "  health checks {}, degraded tolerance {}",
        on(s.health.enabled),
        on(s.health.degraded_tolerance)
    )?;
    let csharp_limit = cs
        .get(CSHARP_DOWNLOAD_LIMIT)
        .and_then(|v| v.trim().parse::<f64>().ok())
        .map_or_else(String::new, |mbps| format!(" ({} MB/s in C#)", mbps / 8.0));
    match s.network.download_limit_mb_per_s {
        Some(mb) => writeln!(out, "  download limit: {mb} MB/s{csharp_limit}")?,
        None => writeln!(out, "  download limit: none")?,
    }
    for p in &s.providers {
        let source = p.profile.as_deref().map_or_else(
            || format!("custom {}:{}", p.hostname, p.port),
            |id| format!("catalog {id}"),
        );
        let quota = p.quota.map_or_else(String::new, |q| {
            let used = quota_used
                .iter()
                .find(|(id, _)| *id == p.id)
                .map_or(0, |(_, b)| *b);
            format!(
                ", {} GB block, {} GB used",
                q.gb,
                used.div_ceil(1_000_000_000)
            )
        });
        writeln!(
            out,
            "  provider {}: {source}, backbone {}, level {}, {} connections{quota}{}",
            p.name,
            p.backbone.as_deref().unwrap_or("own"),
            p.priority,
            p.max_connections,
            if p.enabled { "" } else { ", disabled" }
        )?;
    }
    for a in &s.arr_instances {
        writeln!(
            out,
            "  Arr {}: {:?} at {}{}",
            a.name,
            a.profile,
            a.url,
            if a.enabled { "" } else { ", disabled" }
        )?;
    }
    for note in notes {
        writeln!(out, "Note: {note}")?;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_source_report_names_its_mistakes() {
        let args = |a: &[&str]| a.iter().map(|&s| s.to_owned()).collect::<Vec<_>>();
        for bad in [
            &["altmount"][..],
            &["altmount", "/x", "--seen"],
            &["altmount", "/x", "--seen-as"],
            &["altmount", "/x", "--library-dir", "/lib"],
            &["decypharr"],
            &["decypharr", "/x", "--seen-as", "/cfg"],
            &["decypharr", "/x", "--library-dir"],
        ] {
            let error = source_report(&args(bad), |_| {}).await.unwrap_err();
            assert!(
                error.to_string().starts_with("usage: import-report"),
                "{error}"
            );
        }
        assert_eq!(
            parse_source_report_args(&args(&[
                "decypharr",
                "/dec",
                "--library-dir",
                "/lib/tv",
                "--library-dir",
                "/lib/movies",
            ]))
            .unwrap(),
            SourceReportArgs::Decypharr {
                dir: PathBuf::from("/dec"),
                library_dirs: vec![PathBuf::from("/lib/tv"), PathBuf::from("/lib/movies")],
            }
        );
        let error = source_report(&args(&["other", "/x"]), |_| {})
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("altmount and decypharr"),
            "{error}"
        );
        let error = source_report(&args(&["altmount", "/nonexistent-altmount"]), |_| {})
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("no altmount config.yaml"),
            "{error}"
        );
        let error = source_report(&args(&["decypharr", "/nonexistent-decypharr"]), |_| {})
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("no Decypharr config.json"),
            "{error}"
        );
    }

    #[test]
    fn upgrade_clock_excludes_preparation_and_resets_between_stages_and_attempts() {
        use infinidysk_import::{Progress, Stage};
        let mut clock = ProgressClock::default();
        let mut now = Instant::now();
        for stage in [
            Stage::Checking,
            Stage::Directories,
            Stage::Nzbs,
            Stage::Files,
        ] {
            let mut progress = Progress {
                stage,
                ..Progress::default()
            };
            assert_eq!(clock.elapsed(progress, now), Duration::ZERO);
            now += Duration::from_secs(60);
            progress.total = Some(100);
            assert_eq!(clock.elapsed(progress, now), Duration::ZERO);
            now += Duration::from_secs(5);
            assert_eq!(clock.elapsed(progress, now), Duration::from_secs(5));
            now += Duration::from_secs(5);
            progress.done = 50;
            assert_eq!(
                UpgradeProgress::new(progress, clock.elapsed(progress, now)).eta_seconds,
                Some(10)
            );
        }
        let progress = Progress {
            stage: Stage::Files,
            total: Some(100),
            ..Progress::default()
        };
        let mut retry = ProgressClock::default();
        assert_eq!(retry.elapsed(progress, now), Duration::ZERO);
        assert_eq!(
            retry.elapsed(progress, now + Duration::from_secs(5)),
            Duration::from_secs(5)
        );
    }

    #[test]
    fn upgrade_stages_have_stable_wire_names() {
        use infinidysk_import::Stage;
        for (stage, name) in [
            (Stage::Copying, "copying"),
            (Stage::Checking, "checking"),
            (Stage::Directories, "directories"),
            (Stage::Nzbs, "nzbs"),
            (Stage::Files, "files"),
            (Stage::Finishing, "finishing"),
        ] {
            assert_eq!(
                serde_json::to_value(UpgradeStage::from(stage)).unwrap(),
                name
            );
        }
    }

    #[test]
    fn upgrade_eta_counts_skips_and_waits_for_measurable_work() {
        use infinidysk_import::{Progress, Stage};
        let elapsed = Duration::from_secs(10);
        let files = |done, total, skipped| Progress {
            stage: Stage::Files,
            done,
            total,
            skipped,
        };
        for progress in [
            Progress::default(),
            files(0, Some(100), 0),
            files(90, Some(100), 10),
            files(40, None, 0),
        ] {
            assert_eq!(UpgradeProgress::new(progress, elapsed).eta_seconds, None);
        }
        assert_eq!(
            UpgradeProgress::new(files(40, Some(100), 10), elapsed).eta_seconds,
            Some(10)
        );
    }

    #[tokio::test]
    async fn active_upgrade_serves_progress_and_keeps_clients_busy() {
        use axum::body::Body;
        use http_body_util::BodyExt as _;
        use tower::ServiceExt as _;

        let server = Arc::new(UpgradeServer {
            status: watch::channel(UpgradeStatus::importing()).0,
            retry: Notify::new(),
        });
        let app = upgrade_router(Arc::clone(&server));
        for (method, path) in [
            ("GET", "/api?mode=queue"),
            ("POST", "/api?mode=addfile"),
            ("PROPFIND", "/"),
            ("GET", "/view/file.mkv"),
            ("HEAD", "/content/file.mkv"),
            ("GET", "/.ids/file.mkv"),
            ("PUT", "/nzbs/file.nzb"),
            ("GET", "/completed-symlinks/file.mkv"),
            ("GET", "/api/v1/auth"),
            ("POST", "/api/v1/upgrade/retry"),
        ] {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri(path)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                StatusCode::SERVICE_UNAVAILABLE,
                "{method} {path}"
            );
            assert_eq!(response.headers()[header::RETRY_AFTER], "60");
        }
        for path in ["/", "/overview", "/mark.svg"] {
            let response = app
                .clone()
                .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK, "{path}");
        }
        server.status.send_modify(|status| {
            status.progress = Some(UpgradeProgress::new(
                infinidysk_import::Progress {
                    stage: infinidysk_import::Stage::Files,
                    done: 40,
                    total: Some(100),
                    skipped: 10,
                },
                Duration::from_secs(10),
            ));
        });
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/upgrade/status")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let status: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(status["state"], "importing");
        assert_eq!(
            status["progress"],
            serde_json::json!({
                "stage": "files", "done": 40, "total": 100, "skipped": 10, "eta_seconds": 10,
            })
        );
        // Docker counts the import as starting; consumers wait for it.
        let healthz = || {
            let app = app.clone();
            async move {
                let response = app
                    .oneshot(
                        Request::builder()
                            .uri("/healthz")
                            .body(Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
                let body = response.into_body().collect().await.unwrap().to_bytes();
                serde_json::from_slice::<serde_json::Value>(&body).unwrap()
            }
        };
        assert_eq!(
            healthz().await,
            serde_json::json!({"status": "starting", "checks": {"import": "pending"}})
        );
        server
            .status
            .send_modify(|status| status.state = UpgradeState::Failed);
        assert_eq!(
            healthz().await,
            serde_json::json!({"status": "unhealthy", "checks": {"import": "fail"}})
        );
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/upgrade/retry")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        assert!(matches!(
            server.status.borrow().state,
            UpgradeState::Importing
        ));
        assert!(server.status.borrow().progress.is_none());
        tokio::time::timeout(Duration::from_secs(1), server.retry.notified())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn import_router_reports_no_cutover() {
        use axum::body::Body;
        use http_body_util::BodyExt as _;
        use tower::ServiceExt as _;

        let server = Arc::new(UpgradeServer {
            status: watch::channel(UpgradeStatus::importing()).0,
            retry: Notify::new(),
        });
        let app = upgrade_router(Arc::clone(&server));
        for state in [UpgradeState::Importing, UpgradeState::Failed] {
            server.status.send_modify(|status| status.state = state);
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri("/api/v1/database/cutover")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let body = response.into_body().collect().await.unwrap().to_bytes();
            let status: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(status["state"], "none");
        }
    }

    #[tokio::test]
    async fn legacy_strm_uses_are_saved_at_shutdown() {
        let db = Db::connect("sqlite::memory:").await.unwrap();
        let none = serde_json::to_string(&LegacyStrm::default()).unwrap();
        db.write_config(&[(LEGACY_STRM_KEY, &none)], &[])
            .await
            .unwrap();
        let (uses, saver) = legacy_strm(&db).await.unwrap();
        uses.fetch_add(3, Ordering::Relaxed);
        // Long before the first periodic save.
        saver.finish(Duration::from_secs(5)).await;
        let state = stored_legacy_strm(db.config().await.unwrap()).unwrap();
        assert_eq!(state.uses, 3);
        assert!(state.last_used_ms.is_some());
        db.close().await;
    }

    #[tokio::test]
    async fn legacy_strm_saver_dropped_without_finish_stops_its_task() {
        let db = Db::connect("sqlite::memory:").await.unwrap();
        let none = serde_json::to_string(&LegacyStrm::default()).unwrap();
        db.write_config(&[(LEGACY_STRM_KEY, &none)], &[])
            .await
            .unwrap();
        let (uses, saver) = legacy_strm(&db).await.unwrap();
        assert_eq!(Arc::strong_count(&uses), 2, "the task holds the counter");
        drop(saver);
        // The aborted task drops its clone of the counter.
        tokio::time::timeout(Duration::from_secs(5), async {
            while Arc::strong_count(&uses) > 1 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the task stops when the saver is dropped");
        db.close().await;
    }

    #[tokio::test]
    async fn only_completed_csharp_imports_backfill_handoff_jobs() {
        let dir = v1_dir();
        for source in [DECYPHARR_STATE_KEY, ALTMOUNT_STATE_KEY, STATE_KEY] {
            let db = Db::connect("sqlite::memory:").await.unwrap();
            db.write_config(&[(source, r#""done""#)], &[])
                .await
                .unwrap();
            fill_handoff_jobs_migrated(&db, &dir).await;
            let config = db.config().await.unwrap();
            assert_eq!(
                config.iter().any(|(key, _)| key == HANDOFF_JOBS_KEY),
                source == STATE_KEY,
                "{source}"
            );
            db.close().await;
        }
        std::fs::remove_dir(dir).unwrap();
    }

    #[tokio::test]
    async fn legacy_strm_is_not_counted_on_installs_not_imported() {
        let db = Db::connect("sqlite::memory:").await.unwrap();
        assert!(legacy_strm(&db).await.is_none());
        assert!(imported_paths(&db).await.unwrap().1.is_none());
        assert!(altmount_strm(&db).await.is_none());
        db.close().await;
    }

    #[tokio::test]
    async fn altmount_use_savers_flush_metadata_intact_and_do_not_resurrect_retired_keys() {
        let db = Db::connect("sqlite::memory:").await.unwrap();
        let initial_paths = AltmountPaths {
            mount_dir: "/mnt/altmount".to_owned(),
            uses: 2,
            last_used_ms: None,
            ..AltmountPaths::default()
        };
        let initial_strm = AltmountStrm {
            version: ALTMOUNT_STRM_VERSION,
            origin: "http://altmount:8080".to_owned(),
            decypharr_export: None,
            key_hashes: vec!["a".repeat(64)],
            uses: 1,
            last_used_ms: None,
        };
        let paths_json = serde_json::to_string(&initial_paths).unwrap();
        let strm_json = serde_json::to_string(&initial_strm).unwrap();
        db.write_config(
            &[
                (ALTMOUNT_PATHS_KEY, &paths_json),
                (ALTMOUNT_STRM_KEY, &strm_json),
            ],
            &[],
        )
        .await
        .unwrap();

        let (path_uses, path_saver) = imported_paths(&db).await.unwrap().1.unwrap();
        let (strm_access, strm_saver) = altmount_strm(&db).await.unwrap();
        assert_eq!(strm_access.key_hashes, ["a".repeat(64)]);
        path_uses.fetch_add(4, Ordering::Relaxed);
        strm_access.uses.fetch_add(3, Ordering::Relaxed);
        path_saver.finish(Duration::from_secs(5)).await;
        strm_saver.finish(Duration::from_secs(5)).await;

        let cfg = db.config().await.unwrap();
        let saved_paths = stored_imported_paths(cfg.clone()).unwrap();
        assert_eq!(saved_paths.mount_dir, "/mnt/altmount");
        assert_eq!(saved_paths.uses, 6);
        assert!(saved_paths.last_used_ms.is_some());
        let saved_strm = stored_altmount_strm(cfg).unwrap();
        assert_eq!(saved_strm.origin, "http://altmount:8080");
        assert_eq!(saved_strm.key_hashes, ["a".repeat(64)]);
        assert_eq!(saved_strm.uses, 4);
        assert!(saved_strm.last_used_ms.is_some());

        // Retiring (deleting) the keys before a flush must NOT recreate them on shutdown.
        let (path_uses2, path_saver2) = imported_paths(&db).await.unwrap().1.unwrap();
        let (strm_access2, strm_saver2) = altmount_strm(&db).await.unwrap();
        path_uses2.fetch_add(1, Ordering::Relaxed);
        strm_access2.uses.fetch_add(1, Ordering::Relaxed);
        db.write_config(&[], &[ALTMOUNT_PATHS_KEY, ALTMOUNT_STRM_KEY])
            .await
            .unwrap();
        path_saver2.finish(Duration::from_secs(5)).await;
        strm_saver2.finish(Duration::from_secs(5)).await;
        let cfg = db.config().await.unwrap();
        assert!(stored_imported_paths(cfg.clone()).is_none());
        assert!(stored_altmount_strm(cfg).is_none());

        // Empty `key_hashes` keeps `/api/files/stream` disabled.
        let empty_strm = serde_json::to_string(&AltmountStrm::default()).unwrap();
        db.write_config(&[(ALTMOUNT_STRM_KEY, &empty_strm)], &[])
            .await
            .unwrap();
        assert!(altmount_strm(&db).await.is_none());

        // Pre-Phase 3 v0 state (missing `version`, holding single-hashed `sha256(api_key)`)
        // converts once atomically to v1 (`sha256(download_key)`), keeping metadata and uses.
        let download_key = sha256_hex("legacy-api-key");
        let expected_verifier = sha256_hex(&download_key);
        let v0_json = serde_json::json!({
            "origin": "http://altmount:8080",
            "key_hashes": [download_key],
            "uses": 7,
            "last_used_ms": 123_456,
        })
        .to_string();
        db.write_config(&[(ALTMOUNT_STRM_KEY, &v0_json)], &[])
            .await
            .unwrap();
        let (converted, saver_v1) = altmount_strm(&db).await.unwrap();
        assert_eq!(converted.key_hashes, [expected_verifier.as_str()]);
        saver_v1.finish(Duration::from_secs(5)).await;
        let stored_v1 = stored_altmount_strm(db.config().await.unwrap()).unwrap();
        assert_eq!(stored_v1.version, ALTMOUNT_STRM_VERSION);
        assert_eq!(stored_v1.origin, "http://altmount:8080");
        assert_eq!(stored_v1.key_hashes, [expected_verifier.as_str()]);
        assert_eq!(stored_v1.uses, 7);
        assert_eq!(stored_v1.last_used_ms, Some(123_456));
        // Second load sees v1 and does not hash again.
        let (again, saver_again) = altmount_strm(&db).await.unwrap();
        assert_eq!(again.key_hashes, [expected_verifier.as_str()]);
        saver_again.finish(Duration::from_secs(5)).await;
        db.close().await;
    }

    fn v1_dir() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("infinidysk-v1pg-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn vars(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    #[tokio::test]
    async fn csharp_webdav_password_follows_1x_precedence() {
        use sqlx::ConnectOptions as _;
        use sqlx::sqlite::SqliteConnectOptions;

        const OVERLAY: &str = "NZBDAV_CONFIG__WEBDAV__PASS";
        const FALLBACK: &str = "WEBDAV_PASSWORD";
        const CURRENT: &str = "placeholder-current";
        const SAVED: &str = "placeholder-saved";
        const OLD: &str = "placeholder-old";
        // Identity v3 hash of SAVED with HMAC-SHA512, 1000 rounds and salt 0123456789abcdef.
        const HASH: &str = concat!(
            "AQAAAAIAAAPoAAAAEDAxMjM0NTY3ODlhYmNkZWbOMCVk",
            "ACVGYjfyNLNBAE9xuL6E0IeJ9OsJV3fsXd1WLQ==",
        );

        let dir = v1_dir();
        let mut db = SqliteConnectOptions::new()
            .filename(dir.join("db.sqlite"))
            .create_if_missing(true)
            .connect()
            .await
            .unwrap();
        sqlx::raw_sql(
            "CREATE TABLE ConfigItems (ConfigName TEXT PRIMARY KEY, ConfigValue TEXT NOT NULL);
             CREATE TABLE Accounts (
                 Type INTEGER, Username TEXT, PasswordHash TEXT, RandomSalt TEXT
             );",
        )
        .execute(&mut db)
        .await
        .unwrap();

        let overlay = (OVERLAY, CURRENT);
        let fallback = (FALLBACK, OLD);
        let padded = " placeholder-current ";
        let mixed = ("nzbdav_config__WebDav__Pass", padded);
        let blank = (OVERLAY, "  ");
        let mut failures = Vec::new();
        for (case, row, env, expected) in [
            ("overlay only", None, vars(&[overlay]), CURRENT),
            ("row over fallback", Some(HASH), vars(&[fallback]), SAVED),
            ("all three", Some(HASH), vars(&[overlay, fallback]), CURRENT),
            ("mixed case", Some(HASH), vars(&[mixed]), padded),
            ("blank overlay", Some(HASH), vars(&[blank, fallback]), SAVED),
            ("fallback only", None, vars(&[(FALLBACK, padded)]), padded),
            ("blank fallback", None, vars(&[(FALLBACK, " ")]), ""),
        ] {
            sqlx::query("DELETE FROM ConfigItems")
                .execute(&mut db)
                .await
                .unwrap();
            if let Some(hash) = row {
                sqlx::query("INSERT INTO ConfigItems VALUES ('webdav.pass', ?)")
                    .bind(hash)
                    .execute(&mut db)
                    .await
                    .unwrap();
            }
            let cs = Config::read(&dir, env).await.unwrap();
            let up = settings(&cs, crate::config::DEFAULT_CACHE_DIR).unwrap();
            let pass = &up.settings.webdav.password.0;
            let (correct, result) = match expected {
                SAVED => (
                    pass.is_empty()
                        && up.webdav_hash.as_deref().is_some_and(|hash| {
                            infinidysk_import::verify_legacy(hash, SAVED) == Some(true)
                                && infinidysk_import::verify_legacy(hash, OLD) == Some(false)
                        }),
                    "accepted from C# at the first sign-in",
                ),
                "" => (pass.is_empty() && up.webdav_hash.is_none(), "new"),
                plain => (pass == plain && up.webdav_hash.is_none(), "kept"),
            };
            let report = describe(&infinidysk_import::Survey::default(), &cs, &up).unwrap();
            let line = format!("  WebDAV user admin, password {result}");
            if !correct || !report.lines().any(|s| s == line) {
                failures.push(case);
            }
        }
        drop(db);
        std::fs::remove_dir_all(dir).unwrap();
        assert!(failures.is_empty(), "failed WebDAV cases {failures:?}");
    }

    #[tokio::test]
    async fn an_interrupted_import_resumes_after_its_source_is_gone() {
        let dir = v1_dir();
        let db = Db::connect("sqlite::memory:").await.unwrap();
        db.write_config(&[(STATE_KEY, "\"started\"")], &[])
            .await
            .unwrap();
        assert!(import_needed(&db, &dir, &[]).await.unwrap());
        assert!(
            import_with_progress(&db, &dir, &[], crate::config::DEFAULT_CACHE_DIR, |_| {})
                .await
                .is_err()
        );
        db.close().await;
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn a_postgres_install_is_not_imported_as_empty() {
        let dir = v1_dir();
        std::fs::write(dir.join("db-contract.json"), r#"{"provider":"postgres"}"#).unwrap();
        let db = Db::connect("sqlite::memory:").await.unwrap();
        assert!(import_needed(&db, &dir, &[]).await.unwrap());
        let error = import_with_progress(&db, &dir, &[], crate::config::DEFAULT_CACHE_DIR, |_| {})
            .await
            .unwrap_err();
        assert!(
            format!("{error:#}").contains("DATABASE_CONNECTION_STRING"),
            "{error:#}"
        );

        let vars = vars(&[
            ("DATABASE_PROVIDER", "postgres"),
            (
                "DATABASE_CONNECTION_STRING",
                "Host=127.0.0.1;Port=1;Username=u;Password=hunter2",
            ),
        ]);
        let error =
            import_with_progress(&db, &dir, &vars, crate::config::DEFAULT_CACHE_DIR, |_| {})
                .await
                .unwrap_err();
        let error = format!("{error:#}");
        assert!(error.contains("PostgreSQL"), "{error}");
        assert!(!error.contains("hunter2"), "{error}");
        assert!(db.is_fresh().await.unwrap());
        assert!(!dir.join(infinidysk_import::postgres::STAGED).exists());
        db.close().await;
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn import_report_points_postgres_installs_to_the_app() {
        let dir = v1_dir();
        std::fs::write(dir.join("db-contract.json"), r#"{"provider":"postgres"}"#).unwrap();
        std::fs::write(dir.join("db.sqlite"), "not a database").unwrap();
        assert_eq!(
            report(&dir, crate::config::DEFAULT_CACHE_DIR, |_| {})
                .await
                .unwrap(),
            POSTGRES_REPORT
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn import_report_progress_prints_every_5_seconds_and_the_end_once() {
        let at = |done, total| infinidysk_import::Progress {
            done,
            total,
            ..Default::default()
        };
        let start = Instant::now();
        let secs = |s| start + Duration::from_secs(s);
        let p = ReportProgress::default();
        let lines: Vec<_> = [
            (at(0, None), secs(0)),
            (at(0, Some(9)), secs(0)),
            (at(2, Some(9)), secs(4)),
            (at(4, Some(9)), secs(5)),
            (at(9, Some(9)), secs(6)),
            (at(9, Some(9)), secs(20)),
        ]
        .into_iter()
        .filter_map(|(progress, now)| p.line(progress, now))
        .collect();
        assert_eq!(
            lines,
            [
                "Checked 0 of 9 files",
                "Checked 4 of 9 files",
                "Checked 9 of 9 files"
            ]
        );
        let empty = ReportProgress::default();
        assert!(empty.line(at(0, Some(0)), secs(0)).is_some());
        assert_eq!(empty.line(at(0, Some(0)), secs(0)), None);
    }

    #[tokio::test]
    async fn a_sqlite_attempt_removes_a_leftover_copy() {
        let dir = v1_dir();
        std::fs::write(dir.join("db.sqlite"), "not a database").unwrap();
        let staged = dir.join(infinidysk_import::postgres::STAGED);
        std::fs::write(&staged, "left over").unwrap();
        let db = Db::connect("sqlite::memory:").await.unwrap();
        import_with_progress(&db, &dir, &[], crate::config::DEFAULT_CACHE_DIR, |_| {})
            .await
            .unwrap_err();
        assert!(!staged.exists());
        db.close().await;
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn a_silent_1x_server_fails_the_copy() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let len = socket.read_u32().await.unwrap();
            let mut startup = vec![0; len as usize - 4];
            socket.read_exact(&mut startup).await.unwrap();
            let mut reply = Vec::new();
            reply.extend_from_slice(b"R\0\0\0\x08\0\0\0\0");
            reply.extend_from_slice(b"K\0\0\0\x0c\0\0\0\x01\0\0\0\x02");
            reply.extend_from_slice(b"Z\0\0\0\x05I");
            socket.write_all(&reply).await.unwrap();
            let mut buf = [0; 1024];
            while socket.read(&mut buf).await.is_ok_and(|n| n > 0) {}
        });
        let dir = v1_dir();
        let connection = format!("Host=127.0.0.1;Port={port};Username=u;SSL Mode=Disable");
        let copy = copy_v1_postgres(&dir, &connection, &[], Duration::from_secs(1), &|_| {});
        let error = tokio::time::timeout(Duration::from_secs(5), copy)
            .await
            .expect("the watchdog ends the copy")
            .unwrap_err();
        assert!(
            error.to_string().contains("stopped responding"),
            "{error:#}"
        );
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("the connection is closed")
            .unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Quotes a value for a 1.x Npgsql keyword-value connection string when needed.
    fn quote_npgsql(value: &str) -> String {
        if value.contains([';', '"', '\'', '='])
            || value.contains(char::is_control)
            || value.trim() != value
        {
            format!("\"{}\"", value.replace('"', "\"\""))
        } else {
            value.to_owned()
        }
    }

    fn parse_npgsql_ssl_mode(value: &str) -> Result<&'static str, String> {
        match value.trim().to_ascii_lowercase().as_str() {
            "disable" => Ok("Disable"),
            "allow" => Ok("Allow"),
            "prefer" => Ok("Prefer"),
            "require" => Ok("Require"),
            "verify-ca" | "verify-full" => Err(
                "1.x PostgreSQL import test does not support sslmode=verify-ca or verify-full"
                    .to_owned(),
            ),
            _ => Err("1.x PostgreSQL import test has an unrecognized sslmode".to_owned()),
        }
    }

    /// Translates `INFINIDYSK_TEST_POSTGRES_URL` into a 1.x Npgsql connection string targeting
    /// `database`. Preserves supported SSL modes and `PGPORT`/`PGSSLMODE` fallbacks
    /// (defaulting to Npgsql's `Prefer` when unset) and rejects unsupported certificate or
    /// connection overrides without leaking credentials.
    ///
    /// A URL without a password takes the one `SQLx` resolves for `database` from
    /// `PGPASSWORD`, `PGPASSFILE` or `~/.pgpass`, so the importer authenticates exactly
    /// like `SQLx` does when it creates the fixture. A URL password still wins.
    fn npgsql_connection_string(url: &str, database: &str) -> Result<String, String> {
        use std::str::FromStr as _;

        use sqlx::ConnectOptions as _;

        let mut parsed = reqwest::Url::parse(url)
            .map_err(|_| "INFINIDYSK_TEST_POSTGRES_URL is not a valid PostgreSQL URL".to_owned())?;
        if parsed.password().is_none() {
            let target = crate::database::test_postgres_url(url, database);
            let resolved = sqlx::postgres::PgConnectOptions::from_str(&target)
                .map_err(|_| {
                    "INFINIDYSK_TEST_POSTGRES_URL is not a valid PostgreSQL URL".to_owned()
                })?
                .to_url_lossy();
            if let Some(password) = resolved.password() {
                // Already percent-encoded by SQLx; the translation below decodes it once.
                parsed.set_password(Some(password)).map_err(|()| {
                    "1.x PostgreSQL import test requires a TCP host in the URL".to_owned()
                })?;
            }
        }
        npgsql_connection_string_with(parsed.as_str(), database, |key| std::env::var(key).ok())
    }

    fn npgsql_connection_string_with(
        url: &str,
        database: &str,
        env: impl Fn(&str) -> Option<String>,
    ) -> Result<String, String> {
        for key in [
            "PGSSLROOTCERT",
            "PGSSLCERT",
            "PGSSLKEY",
            "PGHOSTADDR",
            "PGOPTIONS",
        ] {
            if env(key).is_some_and(|v| !v.trim().is_empty()) {
                return Err(format!(
                    "1.x PostgreSQL import test does not support the `{key}` environment override"
                ));
            }
        }
        let parsed = reqwest::Url::parse(url)
            .map_err(|_| "INFINIDYSK_TEST_POSTGRES_URL is not a valid PostgreSQL URL".to_owned())?;
        if !matches!(parsed.scheme(), "postgres" | "postgresql") {
            return Err(
                "INFINIDYSK_TEST_POSTGRES_URL must use postgres:// or postgresql://".to_owned(),
            );
        }
        let raw_host = parsed.host_str().filter(|h| !h.is_empty()).ok_or_else(|| {
            "1.x PostgreSQL import test requires a TCP host in the URL".to_owned()
        })?;
        let decoded_host = percent_encoding::percent_decode_str(raw_host)
            .decode_utf8()
            .map_err(|_| "1.x PostgreSQL import test host is not valid UTF-8".to_owned())?;
        if decoded_host.starts_with('/') {
            return Err("1.x PostgreSQL import test does not support Unix socket hosts".to_owned());
        }
        let host = decoded_host
            .strip_prefix('[')
            .and_then(|h| h.strip_suffix(']'))
            .unwrap_or(&decoded_host);
        let port = match parsed.port() {
            Some(port) => port,
            None => match env("PGPORT").filter(|v| !v.trim().is_empty()) {
                // SQLx parses `PGPORT` untrimmed and falls back to 5432 on a padded
                // value, so reject padding instead of disagreeing about the port.
                Some(raw) => raw.parse::<u16>().map_err(|_| {
                    "1.x PostgreSQL import test has an invalid `PGPORT` environment value"
                        .to_owned()
                })?,
                None => 5432,
            },
        };
        let username = percent_encoding::percent_decode_str(parsed.username())
            .decode_utf8()
            .map_err(|_| "1.x PostgreSQL import test username is not valid UTF-8".to_owned())?;
        if username.is_empty() {
            return Err("1.x PostgreSQL import test requires a username in the URL".to_owned());
        }
        let password = match parsed.password() {
            Some(raw) => Some(
                percent_encoding::percent_decode_str(raw)
                    .decode_utf8()
                    .map_err(|_| {
                        "1.x PostgreSQL import test password is not valid UTF-8".to_owned()
                    })?,
            ),
            None => None,
        };

        let mut ssl_mode: Option<&'static str> = None;
        for (key, value) in parsed.query_pairs() {
            match key.as_ref() {
                "dbname" | "database" | "application_name" => {}
                "sslmode" | "ssl-mode" => {
                    ssl_mode = Some(parse_npgsql_ssl_mode(&value)?);
                }
                "sslrootcert" | "ssl-root-cert" | "ssl-ca" | "sslcert" | "ssl-cert" | "sslkey"
                | "ssl-key" => {
                    return Err(format!(
                        "1.x PostgreSQL import test does not support the `{key}` URL parameter"
                    ));
                }
                "host" | "hostaddr" | "port" | "user" | "password" | "options" => {
                    return Err(format!(
                        "1.x PostgreSQL import test does not support the `{key}` query override"
                    ));
                }
                k if k.starts_with("options[") => {
                    return Err(
                        "1.x PostgreSQL import test does not support `options[...]` query parameters"
                            .to_owned(),
                    );
                }
                _ => {
                    return Err(
                        "1.x PostgreSQL import test has an unsupported query parameter".to_owned(),
                    );
                }
            }
        }
        if ssl_mode.is_none()
            && let Some(raw) = env("PGSSLMODE").filter(|v| !v.trim().is_empty())
        {
            // SQLx parses `PGSSLMODE` untrimmed and falls back to `Prefer` on a padded
            // value, so reject padding instead of disagreeing about the SSL mode.
            if raw.trim() != raw {
                return Err(
                    "1.x PostgreSQL import test has an invalid `PGSSLMODE` environment value"
                        .to_owned(),
                );
            }
            ssl_mode = Some(parse_npgsql_ssl_mode(&raw)?);
        }

        let mut out = format!(
            "Host={};Port={port};Database={};Username={}",
            quote_npgsql(host),
            quote_npgsql(database),
            quote_npgsql(&username),
        );
        if let Some(password) = password {
            out.push_str(";Password=");
            out.push_str(&quote_npgsql(&password));
        }
        if let Some(mode) = ssl_mode {
            out.push_str(";SSL Mode=");
            out.push_str(mode);
        }
        Ok(out)
    }

    /// A 1.x PostgreSQL install from the fixture with `extra` SQL run after it, on the
    /// server `INFINIDYSK_TEST_POSTGRES_URL` names: (admin pool, admin URL, database name,
    /// 1.x connection string). `None` without that server.
    async fn v1_postgres(extra: &str) -> Option<(sqlx::PgPool, String, String, String)> {
        const FIXTURE: &str = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../import/tests/fixtures/v1-postgres.sql"
        ));
        let Ok(admin_url) = std::env::var("INFINIDYSK_TEST_POSTGRES_URL") else {
            eprintln!("skipped: INFINIDYSK_TEST_POSTGRES_URL is not set");
            return None;
        };
        let name = format!("infinidysk_test_{}", uuid::Uuid::new_v4().simple());
        // Validate URL translation before creating temporary databases.
        let test_url = crate::database::test_postgres_url(&admin_url, &name);
        let connection =
            npgsql_connection_string(&admin_url, &name).unwrap_or_else(|reason| panic!("{reason}"));
        let admin = sqlx::PgPool::connect(&admin_url).await.unwrap();
        sqlx::query(sqlx::AssertSqlSafe(format!("CREATE DATABASE {name}")))
            .execute(&admin)
            .await
            .unwrap();
        let pool = sqlx::PgPool::connect(&test_url).await.unwrap();
        let current: String = sqlx::query_scalar("SELECT current_database()")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(current, name);
        sqlx::raw_sql(FIXTURE).execute(&pool).await.unwrap();
        sqlx::raw_sql(sqlx::AssertSqlSafe(extra))
            .execute(&pool)
            .await
            .unwrap();
        pool.close().await;
        Some((admin, admin_url, name, connection))
    }

    async fn drop_databases(admin: sqlx::PgPool, names: &[&str]) {
        for database in names {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "DROP DATABASE {database} WITH (FORCE)"
            )))
            .execute(&admin)
            .await
            .unwrap();
        }
        admin.close().await;
    }

    #[tokio::test]
    async fn a_postgres_install_upgrades_and_drops_its_copy() {
        let Some((admin, admin_url, name, connection)) = v1_postgres("").await else {
            return;
        };

        let dir = v1_dir();
        // The cache folder this import checks; a 1.x mount at /config/cache does not hold it.
        let cache = dir.join("cache").display().to_string();
        let vars = vars(&[
            ("DATABASE_PROVIDER", "postgres"),
            ("DATABASE_CONNECTION_STRING", &connection),
            ("MOUNT_DIR", "/config/cache"),
        ]);
        let target = format!("infinidysk_test_{}", uuid::Uuid::new_v4().simple());
        let target_url = crate::database::test_postgres_url(&admin_url, &target);
        sqlx::query(sqlx::AssertSqlSafe(format!("CREATE DATABASE {target}")))
            .execute(&admin)
            .await
            .unwrap();
        let check = sqlx::PgPool::connect(&target_url).await.unwrap();
        let current: String = sqlx::query_scalar("SELECT current_database()")
            .fetch_one(&check)
            .await
            .unwrap();
        assert_eq!(current, target);
        check.close().await;
        for destination in ["sqlite::memory:".to_owned(), target_url] {
            let db = Db::connect(&destination).await.unwrap();
            let stages = std::sync::Mutex::new(Vec::new());
            import_with_progress(&db, &dir, &vars, &cache, |p| {
                stages.lock().unwrap().push(p.stage);
            })
            .await
            .unwrap();
            let stages = stages.into_inner().unwrap();
            assert_eq!(stages.first(), Some(&infinidysk_import::Stage::Copying));
            assert!(stages.contains(&infinidysk_import::Stage::Checking));
            let config: HashMap<String, String> = db.config().await.unwrap().into_iter().collect();
            assert_eq!(config[STATE_KEY], "\"done\"");
            // The fixture's file has no metadata blob here, so the import skips it and
            // library links to it wait for review.
            assert_eq!(
                config
                    .get(crate::maintenance::DEAD_LINKS_REVIEW_KEY)
                    .map(String::as_str),
                Some("true"),
                "{config:?}"
            );
            assert!(
                !config
                    .keys()
                    .any(|k| k.starts_with("upgrade.skipped_retried")
                        || k == "upgrade.download_ids"
                        || k == "upgrade.unowned_kept"),
                "{config:?}"
            );
            let report: String = serde_json::from_str(&config[REPORT_KEY]).unwrap();
            assert_eq!(
                report.contains("Settings > System > Database"),
                !db.is_postgres(),
                "{report}"
            );
            assert!(
                !report.contains("carried-over settings are invalid")
                    && !report.contains("settings not carried over"),
                "{report}"
            );
            let store = ConfigStore::load_in(db.clone(), std::iter::empty(), cache.clone())
                .await
                .unwrap();
            assert_eq!(store.settings().mount.dir, "/config/cache");
            assert_eq!(
                store.settings().health.unowned_action,
                UnownedAction::ActionNeeded
            );
            assert!(!dir.join(infinidysk_import::postgres::STAGED).exists());
            let job = db.item_by_path("/content/tv/job").await.unwrap().unwrap();
            let history = db.history().await.unwrap();
            assert_eq!(history.len(), 1);
            assert_eq!(history[0].0.download_dir, Some(job.id));
            db.close().await;
        }
        std::fs::remove_dir_all(dir).unwrap();
        drop_databases(admin, &[&name, &target]).await;
    }

    /// Library links to files an import skipped look dead, so remove dead links holds
    /// them for review. The review is written with the done state, by a fresh import and
    /// by one that resumes after an interruption, and only when files were skipped.
    #[tokio::test]
    async fn an_import_that_skipped_files_holds_dead_links_for_review() {
        // The fixture's one file has no metadata blob here: the import skips it.
        for (extra, skipped) in [
            ("", true),
            (r#"DELETE FROM "DavItems" WHERE "Type" = 2;"#, false),
        ] {
            let Some((admin, _, name, connection)) = v1_postgres(extra).await else {
                return;
            };
            let dir = v1_dir();
            let cache = dir.join("cache").display().to_string();
            let vars = vars(&[
                ("DATABASE_PROVIDER", "postgres"),
                ("DATABASE_CONNECTION_STRING", &connection),
            ]);
            let db = Db::connect("sqlite::memory:").await.unwrap();
            let review = || async {
                let config: HashMap<String, String> =
                    db.config().await.unwrap().into_iter().collect();
                assert_eq!(config[STATE_KEY], "\"done\"");
                config
                    .get(crate::maintenance::DEAD_LINKS_REVIEW_KEY)
                    .cloned()
            };
            let expected = skipped.then(|| "true".to_owned());

            import_with_progress(&db, &dir, &vars, &cache, |_| {})
                .await
                .unwrap();
            assert_eq!(review().await, expected, "fresh import, skipped: {skipped}");

            // Interrupted after it wrote the files: the resumed import writes nothing
            // new, and still skips the same file.
            db.write_config(
                &[(STATE_KEY, "\"started\"")],
                &[crate::maintenance::DEAD_LINKS_REVIEW_KEY],
            )
            .await
            .unwrap();
            import_with_progress(&db, &dir, &vars, &cache, |_| {})
                .await
                .unwrap();
            assert_eq!(
                review().await,
                expected,
                "resumed import, skipped: {skipped}"
            );

            db.close().await;
            std::fs::remove_dir_all(dir).unwrap();
            drop_databases(admin, &[&name]).await;
        }
    }

    fn provider(kind: ProviderKind, priority: i64) -> infinidysk_import::Provider {
        infinidysk_import::Provider {
            provider_id: Uuid::nil(),
            kind,
            host: "news.example.net".to_owned(),
            port: 563,
            use_ssl: true,
            skip_tls_verification: false,
            user: String::new(),
            pass: String::new(),
            max_connections: 20,
            priority,
            pipelining_depth: None,
            nickname: None,
            storage_group: String::new(),
            byte_limit: None,
            quota_used: 0,
            quota_period_hours: None,
            proxy_url: None,
            retention_days: None,
        }
    }

    #[test]
    fn imported_supernews_hosts_keep_their_profile_and_resolve_to_the_tls_name() {
        for host in ["news.us.supernews.com", "news.eu.supernews.com"] {
            let mut source = provider(ProviderKind::Pooled, 0);
            source.host = host.into();
            let mut imported = providers(vec![source], &mut Vec::new(), &mut Vec::new());
            let p = &mut imported[0];
            assert_eq!(p.profile.as_deref(), Some("supernews"));
            p.resolve("provider 1").unwrap();
            assert_eq!(p.hostname, "news.supernews.com");
            assert_eq!(p.backbone.as_deref(), Some("giganews"));
        }
    }

    #[test]
    fn pooled_providers_share_the_first_level_and_backups_follow_by_priority() {
        let mut notes = Vec::new();
        let levels: Vec<(u32, bool)> = providers(
            vec![
                provider(ProviderKind::Pooled, 2),
                provider(ProviderKind::Backup, 7),
                provider(ProviderKind::Pooled, 0),
                provider(ProviderKind::Backup, 3),
                provider(ProviderKind::Disabled, 1),
            ],
            &mut Vec::new(),
            &mut notes,
        )
        .iter()
        .map(|p| (p.priority, p.enabled))
        .collect();
        assert_eq!(
            levels,
            [(0, true), (2, true), (0, true), (1, true), (0, false)]
        );
    }

    #[test]
    fn a_csharp_download_limit_takes_the_stop_at_or_below_it() {
        let limit = |mbps: &str| download_limit(mbps).unwrap();
        assert_eq!(limit("940"), Some(94));
        assert_eq!(limit("500"), Some(63));
        assert_eq!(limit("250"), Some(31));
        assert_eq!(limit("100"), Some(31));
        assert_eq!(limit("1000"), Some(125));
        assert_eq!(limit("5000"), Some(250));
        assert_eq!(limit("0"), None);
        assert_eq!(limit(""), None);
        assert!(download_limit("fast").is_err());
    }

    #[test]
    fn a_rejected_value_is_left_out_instead_of_every_setting() {
        let mut s = Settings::default();
        s.mount.dir = "/mnt/nzbdav".to_owned();
        s.imports.library_dirs = vec![crate::config::LibraryDir {
            path: "/mnt/nzbdav/library".to_owned(),
            arr_path: String::new(),
        }];
        s.network.public_url = "not a url".to_owned();
        s.sab.categories = vec!["kept".to_owned()];
        let mut notes = Vec::new();
        keep_valid(&mut s, &mut notes, crate::config::DEFAULT_CACHE_DIR);
        assert!(s.clone().validate().is_ok(), "{notes:?}");
        assert!(s.imports.library_dirs.is_empty() && s.network.public_url.is_empty());
        assert_eq!(s.sab.categories, ["kept"]);
        assert_eq!(notes.len(), 2);
    }

    #[test]
    fn a_custom_provider_takes_the_backbone_of_its_storage_group() {
        let p = |host: &str, group: &str, limit: Option<i64>| infinidysk_import::Provider {
            provider_id: Uuid::nil(),
            kind: ProviderKind::Pooled,
            host: host.to_owned(),
            port: 563,
            use_ssl: true,
            skip_tls_verification: false,
            user: String::new(),
            pass: String::new(),
            max_connections: 20,
            priority: 0,
            pipelining_depth: None,
            nickname: None,
            storage_group: group.to_owned(),
            byte_limit: limit,
            quota_used: 7,
            quota_period_hours: None,
            proxy_url: None,
            retention_days: None,
        };
        let (mut used, mut notes) = (Vec::new(), Vec::new());
        let out = providers(
            vec![
                p("news.newshosting.com", "Omicron", None),
                p("custom.example.net", "omicron", Some(5_000_000_000)),
            ],
            &mut used,
            &mut notes,
        );
        assert_eq!(out[1].profile, None);
        assert_eq!(out[1].backbone.as_deref(), Some("omicron"));
        assert_eq!(used, [(out[1].id, 7)]);
    }

    fn oidc_vars(extra: &[(&'static str, &'static str)]) -> HashMap<&'static str, &'static str> {
        [
            (
                "OIDC_ISSUER",
                "https://auth.example.com/application/o/dysk/",
            ),
            ("OIDC_CLIENT_ID", "dysk"),
            ("OIDC_CLIENT_SECRET", "sso-secret"),
        ]
        .into_iter()
        .chain(extra.iter().copied())
        .collect()
    }

    #[test]
    fn oidc_variables_carry_over_with_a_note_for_role_mapping() {
        let vars = oidc_vars(&[
            (
                "OIDC_REDIRECT_URI",
                "https://dysk.example.com/auth/oidc/callback",
            ),
            ("OIDC_ADMIN_CLAIM", "groups"),
        ]);
        let mut notes = Vec::new();
        let o = oidc(|n| vars.get(n).copied(), false, &mut notes).unwrap();
        assert_eq!(o.issuer, "https://auth.example.com/application/o/dysk/");
        assert_eq!(o.client_id, "dysk");
        assert_eq!(o.client_secret, Secret("sso-secret".into()));
        assert_eq!(
            o.redirect_uri,
            "https://dysk.example.com/auth/oidc/callback"
        );
        let defaults = Oidc::default();
        assert_eq!(
            (o.scopes, o.username_claim),
            (defaults.scopes, defaults.username_claim)
        );
        assert_eq!(notes.len(), 2, "{notes:?}");
        assert!(notes.iter().any(|n| n.contains("OIDC_ADMIN_CLAIM")));
    }

    #[test]
    fn partial_oidc_variables_leave_sso_off() {
        let vars = oidc_vars(&[]);
        let mut notes = Vec::new();
        let o = oidc(
            |n| {
                (n != "OIDC_CLIENT_SECRET")
                    .then(|| vars.get(n).copied())
                    .flatten()
            },
            false,
            &mut notes,
        )
        .unwrap();
        assert_eq!(o, Oidc::default());
        assert_eq!(notes, Vec::<String>::new());
    }

    #[test]
    fn invalid_1x_sso_without_an_admin_stops_the_import() {
        let mut vars = oidc_vars(&[]);
        vars.insert("OIDC_ISSUER", "http://auth.example.com/");
        let error = oidc(|n| vars.get(n).copied(), false, &mut Vec::new())
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("Issuer must be") && error.contains("OIDC_*"),
            "{error}"
        );
        assert!(
            !error.contains("auth.example.com"),
            "input stays out: {error}"
        );
        let mut notes = Vec::new();
        let o = oidc(|n| vars.get(n).copied(), true, &mut notes).unwrap();
        assert_eq!(o, Oidc::default());
        assert_eq!(notes.len(), 1);
        assert!(notes[0].contains("not carried over"), "{notes:?}");
    }

    #[tokio::test]
    async fn altmount_trigger_handles_fresh_non_fresh_conflict_resume_and_done() {
        let db = Db::connect("sqlite::memory:").await.unwrap();
        let config_dir =
            std::env::temp_dir().join(format!("infinidysk-am-trigger-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&config_dir).unwrap();
        let am_vars = vec![(
            IMPORT_FROM_VAR.to_owned(),
            "altmount:/mnt/old-altmount".to_owned(),
        )];

        // 1. Fresh DB + env var -> Altmount plan with default /config seen_as.
        assert_eq!(
            import_plan(&db, &config_dir, &am_vars).await.unwrap(),
            ImportPlan::Altmount {
                dir: PathBuf::from("/mnt/old-altmount"),
                seen_as: PathBuf::from("/config"),
            }
        );

        // 2. Conflict with C# db.sqlite in /config fails fast.
        std::fs::write(config_dir.join("db.sqlite"), b"").unwrap();
        let err = import_plan(&db, &config_dir, &am_vars)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("both a C# 1.x install"), "{err}");
        std::fs::remove_file(config_dir.join("db.sqlite")).unwrap();

        // 3. Interrupted altmount import resumes with env var, and blocks cleanly without it.
        db.write_config(&[(ALTMOUNT_STATE_KEY, "\"started\"")], &[])
            .await
            .unwrap();
        assert!(matches!(
            import_plan(&db, &config_dir, &[]).await.unwrap(),
            ImportPlan::ResumeBlocked(_)
        ));
        assert_eq!(
            import_plan(&db, &config_dir, &am_vars).await.unwrap(),
            ImportPlan::Altmount {
                dir: PathBuf::from("/mnt/old-altmount"),
                seen_as: PathBuf::from("/config"),
            }
        );

        // 4. Done altmount import ignores leftover env var and boots normally.
        db.write_config(&[(ALTMOUNT_STATE_KEY, "\"done\"")], &[])
            .await
            .unwrap();
        assert_eq!(
            import_plan(&db, &config_dir, &am_vars).await.unwrap(),
            ImportPlan::None
        );

        // 5. Non-fresh DB with no import state fails fast.
        let non_fresh = Db::connect("sqlite::memory:").await.unwrap();
        non_fresh.create_admin("admin", "hash").await.unwrap();
        let err = import_plan(&non_fresh, &config_dir, &am_vars)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("already has data"), "{err}");

        std::fs::remove_dir_all(config_dir).unwrap();
    }

    #[test]
    fn altmount_settings_maps_providers_arrs_sab_webdav_and_notes() {
        let yaml = "
webdav:
  port: 8080
  user: davuser
  password: davpassword123
  host: media.local
import:
  import_strategy: STRM
  import_dir: /strm
  max_processor_workers: 4
health:
  library_dir: /library
mount_path: /mnt/altmount/
sabnzbd:
  categories:
    - name: Default
    - name: tv
    - name: movies
arrs:
  radarr_instances:
    - name: Radarr
      url: http://radarr:7878/
      api_key: radarr-key
      enabled: true
  readarr_instances:
    - name: Readarr
      url: http://readarr:8787
      api_key: readarr-key
providers:
  - id: primary
    host: news.newshosting.com
    port: 563
    username: u1
    password: p1
    max_connections: 20
    tls: true
    enabled: true
    is_backup_provider: false
    proxy_url: socks5://proxy:1080
    max_article_age_days: 100
    quota_bytes: 500000000000
    quota_period_hours: 720
  - id: backup
    host: custom.example.net
    port: 119
    username: u2
    password: p2
    max_connections: 10
    tls: false
    insecure_tls: true
    is_backup_provider: true
    quota_bytes: 100000000000
";
        let config = infinidysk_import::altmount::Config::parse(yaml).unwrap();
        let install = infinidysk_import::altmount::InstallSettings {
            config,
            sab_api_key: Some("sab-secret-key".to_owned()),
            strm_key_hashes: vec!["deadbeef".to_owned()],
            provider_quota_used: Vec::new(),
        };
        let up = altmount_settings(&install, "/tmp/cache").unwrap();
        assert_eq!(
            up.settings.health.unowned_action,
            UnownedAction::ActionNeeded
        );
        assert_eq!(up.settings.sab.api_key.0, "sab-secret-key");
        assert_eq!(up.settings.sab.categories, ["tv", "movies"]);
        assert_eq!(up.settings.webdav.user, "davuser");
        assert_eq!(up.settings.webdav.password.0, "davpassword123");
        assert_eq!(up.settings.mount.dir, "/mnt/altmount");
        assert_eq!(up.settings.queue.concurrency, 4);
        // Omitted health.enabled preserves our default instead of forcing it off.
        assert_eq!(
            up.settings.health.enabled,
            Settings::default().health.enabled
        );
        assert_eq!(up.settings.imports.strategy, ImportStrategy::Strm);
        assert_eq!(up.settings.network.public_url, "http://media.local:8080");
        assert!(
            up.settings.clone().validate_in("/tmp/cache").is_ok(),
            "{:?}",
            up.notes
        );
        assert_eq!(up.settings.imports.strm_dir, "/strm");
        assert_eq!(up.settings.imports.library_dirs.len(), 1);
        assert_eq!(up.settings.imports.library_dirs[0].path, "/library");

        assert_eq!(up.settings.providers.len(), 2);
        assert_eq!(up.settings.providers[0].priority, 0);
        assert_eq!(
            up.settings.providers[0].quota,
            Some(Quota {
                gb: 500,
                period: QuotaPeriod::Monthly,
                reset_day: 1,
            })
        );
        assert_eq!(up.settings.providers[1].priority, 1);
        assert_eq!(
            up.settings.providers[1].quota,
            Some(Quota {
                gb: 100,
                period: QuotaPeriod::Block,
                reset_day: 1,
            })
        );
        assert!(up.notes.iter().any(|n| n.contains("per-provider proxy")));
        assert!(up.notes.iter().any(|n| n.contains("retention limit")));
        assert!(up.notes.iter().any(|n| n.contains("TLS certificates")));

        // Readarr is dropped with a note instead of mapped to Chaptarr.
        assert_eq!(up.settings.arr_instances.len(), 1);
        assert_eq!(up.settings.arr_instances[0].profile, ArrProfile::Radarr);
        assert!(up.notes.iter().any(|n| n.contains("Readarr")));
    }

    #[tokio::test]
    async fn altmount_end_to_end_startup_import_and_restart_after_done() {
        use sqlx::ConnectOptions as _;
        use sqlx::sqlite::SqliteConnectOptions;

        fn copy_dir(from: &Path, to: &Path) {
            std::fs::create_dir_all(to).unwrap();
            for entry in std::fs::read_dir(from).unwrap() {
                let entry = entry.unwrap();
                let target = to.join(entry.file_name());
                if entry.file_type().unwrap().is_dir() {
                    copy_dir(&entry.path(), &target);
                } else {
                    std::fs::copy(entry.path(), target).unwrap();
                }
            }
        }

        let fixtures =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../import/tests/fixtures/altmount");
        let work = std::env::temp_dir().join(format!("infinidysk-am-e2e-{}", Uuid::new_v4()));
        let src = work.join("altmount");
        let config_dir = work.join("config");
        std::fs::create_dir_all(&config_dir).unwrap();
        copy_dir(&fixtures, &src);
        // Remove the two Probe files so no live provider is needed.
        std::fs::remove_file(src.join("metadata/tv/1/4.mkv.meta")).unwrap();
        std::fs::remove_file(src.join("metadata/tv/3/11.mkv.meta")).unwrap();
        let sql = std::fs::read_to_string(src.join("altmount.sql")).unwrap();
        let mut raw_db = SqliteConnectOptions::new()
            .filename(src.join("altmount.db"))
            .create_if_missing(true)
            .connect()
            .await
            .unwrap();
        sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
            .execute(&mut raw_db)
            .await
            .unwrap();
        drop(raw_db);

        let db = Db::connect(&format!(
            "sqlite:{}",
            config_dir.join("infinidysk.sqlite").display()
        ))
        .await
        .unwrap();
        let vars = vec![(
            IMPORT_FROM_VAR.to_owned(),
            format!("altmount:{}", src.display()),
        )];
        let cache = work.join("cache").to_string_lossy().into_owned();

        // A mount variable that puts the imported library folder inside the mount fails
        // before the import is done, so a start without it can still finish the import.
        let mut clashing = vars.clone();
        clashing.push(("INFINIDYSK__MOUNT__DIR".to_owned(), "/library".to_owned()));
        let error = import_with_progress(&db, &config_dir, &clashing, &cache, |_| {})
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("is inside the mount"),
            "{error:#}"
        );
        let cfg: HashMap<String, String> = db.config().await.unwrap().into_iter().collect();
        assert_ne!(
            cfg.get(ALTMOUNT_STATE_KEY).map(String::as_str),
            Some("\"done\"")
        );

        import_with_progress(&db, &config_dir, &vars, &cache, |_| {})
            .await
            .unwrap();

        let cfg: HashMap<String, String> = db.config().await.unwrap().into_iter().collect();
        assert_eq!(
            cfg.get(ALTMOUNT_STATE_KEY).map(String::as_str),
            Some("\"done\"")
        );
        assert!(cfg.contains_key(REPORT_KEY));
        let paths: AltmountPaths = serde_json::from_str(&cfg[ALTMOUNT_PATHS_KEY]).unwrap();
        assert_eq!(paths.mount_dir, "/mnt/altmount");
        let strm: AltmountStrm = serde_json::from_str(&cfg[ALTMOUNT_STRM_KEY]).unwrap();
        assert_eq!(strm.key_hashes.len(), 1);
        assert!(!cfg[ALTMOUNT_STRM_KEY].contains("fixture-api-key"));

        let store = ConfigStore::load_in(db.clone(), std::iter::empty(), cache.clone())
            .await
            .unwrap();
        assert_eq!(store.settings().sab.api_key.0, "fixture-api-key");
        assert_eq!(
            store.settings().health.unowned_action,
            UnownedAction::ActionNeeded
        );
        assert!(db.legacy_path("tv/1/1.mkv").await.unwrap().is_some());

        // Second start with INFINIDYSK_IMPORT_FROM still set is a clean no-op.
        import_with_progress(&db, &config_dir, &vars, &cache, |_| {})
            .await
            .unwrap();

        std::fs::remove_dir_all(work).unwrap();
    }

    #[tokio::test]
    async fn altmount_strm_startup_saves_settings_with_or_without_public_url() {
        use sqlx::ConnectOptions as _;
        use sqlx::sqlite::SqliteConnectOptions;

        fn copy_dir(from: &Path, to: &Path) {
            std::fs::create_dir_all(to).unwrap();
            for entry in std::fs::read_dir(from).unwrap() {
                let entry = entry.unwrap();
                let target = to.join(entry.file_name());
                if entry.file_type().unwrap().is_dir() {
                    copy_dir(&entry.path(), &target);
                } else {
                    std::fs::copy(entry.path(), target).unwrap();
                }
            }
        }

        let fixtures =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../import/tests/fixtures/altmount");
        for (host, env_override, expect_strm, expect_saved_url, expect_effective_url) in [
            ("", None, false, "", ""),
            (
                "media.local",
                None,
                true,
                "http://media.local:8080",
                "http://media.local:8080",
            ),
            (
                "media.local",
                Some(""),
                false,
                "http://media.local:8080",
                "",
            ),
            (
                "media.local",
                Some("https://temp.example.com"),
                true,
                "http://media.local:8080",
                "https://temp.example.com",
            ),
        ] {
            let work = std::env::temp_dir().join(format!("infinidysk-am-strm-{}", Uuid::new_v4()));
            let src = work.join("altmount");
            let config_dir = work.join("config");
            std::fs::create_dir_all(&config_dir).unwrap();
            copy_dir(&fixtures, &src);
            std::fs::remove_file(src.join("metadata/tv/1/4.mkv.meta")).unwrap();
            std::fs::remove_file(src.join("metadata/tv/3/11.mkv.meta")).unwrap();
            let cfg_yaml = std::fs::read_to_string(src.join("config.yaml"))
                .unwrap()
                .replace("import_strategy: 'SYMLINK'", "import_strategy: 'STRM'")
                .replace("host: ''", &format!("host: '{host}'"));
            std::fs::write(src.join("config.yaml"), cfg_yaml).unwrap();
            let sql = std::fs::read_to_string(src.join("altmount.sql")).unwrap();
            let mut raw_db = SqliteConnectOptions::new()
                .filename(src.join("altmount.db"))
                .create_if_missing(true)
                .connect()
                .await
                .unwrap();
            sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
                .execute(&mut raw_db)
                .await
                .unwrap();
            drop(raw_db);

            let db = Db::connect(&format!(
                "sqlite:{}",
                config_dir.join("infinidysk.sqlite").display()
            ))
            .await
            .unwrap();
            let mut vars = vec![(
                IMPORT_FROM_VAR.to_owned(),
                format!("altmount:{}", src.display()),
            )];
            if let Some(url) = env_override {
                vars.push(("INFINIDYSK__NETWORK__PUBLIC_URL".to_owned(), url.to_owned()));
            }
            let cache = work.join("cache").to_string_lossy().into_owned();
            import_with_progress(&db, &config_dir, &vars, &cache, |_| {})
                .await
                .unwrap();

            // Loading with env vars active must validate cleanly and apply the override.
            let effective = ConfigStore::load_in(db.clone(), vars.clone(), cache.clone())
                .await
                .unwrap();
            assert_eq!(
                effective.settings().network.public_url,
                expect_effective_url
            );

            // Loading after removing the temporary env var must restore the saved source URL.
            let store = ConfigStore::load_in(db.clone(), std::iter::empty(), cache)
                .await
                .unwrap();
            // Other settings (SAB API key, providers, strm_dir) must ALWAYS survive save.
            assert_eq!(store.settings().sab.api_key.0, "fixture-api-key");
            assert_eq!(store.settings().providers.len(), 1);
            assert_eq!(store.settings().imports.strm_dir, "/import");
            assert_eq!(store.settings().network.public_url, expect_saved_url);
            if expect_strm {
                assert_eq!(store.settings().imports.strategy, ImportStrategy::Strm);
            } else {
                assert_eq!(store.settings().imports.strategy, ImportStrategy::Symlinks);
            }

            std::fs::remove_dir_all(work).unwrap();
        }
    }

    #[tokio::test]
    async fn altmount_interrupted_resume_binds_source_allows_remount_and_saves_paths_key() {
        use sqlx::ConnectOptions as _;
        use sqlx::sqlite::SqliteConnectOptions;

        fn copy_dir(from: &Path, to: &Path) {
            std::fs::create_dir_all(to).unwrap();
            for entry in std::fs::read_dir(from).unwrap() {
                let entry = entry.unwrap();
                let target = to.join(entry.file_name());
                if entry.file_type().unwrap().is_dir() {
                    copy_dir(&entry.path(), &target);
                } else {
                    std::fs::copy(entry.path(), target).unwrap();
                }
            }
        }

        let fixtures =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../import/tests/fixtures/altmount");
        let work = std::env::temp_dir().join(format!("infinidysk-am-resume-{}", Uuid::new_v4()));
        let src_a = work.join("altmount-a");
        let src_b = work.join("altmount-b");
        let config_dir = work.join("config");
        std::fs::create_dir_all(&config_dir).unwrap();
        copy_dir(&fixtures, &src_a);
        std::fs::remove_file(src_a.join("metadata/tv/1/4.mkv.meta")).unwrap();
        std::fs::remove_file(src_a.join("metadata/tv/3/11.mkv.meta")).unwrap();
        // Clear mount_path so ALTMOUNT_PATHS_KEY relies on persisted legacy_paths.
        let cfg_yaml = std::fs::read_to_string(src_a.join("config.yaml"))
            .unwrap()
            .replace("mount_path: '/mnt/altmount'", "mount_path: ''")
            .replace(
                "    is_backup_provider: false",
                "    is_backup_provider: false\n    quota_bytes: 100000000000",
            );
        std::fs::write(src_a.join("config.yaml"), cfg_yaml).unwrap();
        let sql = std::fs::read_to_string(src_a.join("altmount.sql")).unwrap();
        let mut raw_db = SqliteConnectOptions::new()
            .filename(src_a.join("altmount.db"))
            .create_if_missing(true)
            .connect()
            .await
            .unwrap();
        sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
            .execute(&mut raw_db)
            .await
            .unwrap();
        drop(raw_db);

        // Make a distinct installation B by giving its database a different user identity.
        copy_dir(&src_a, &src_b);
        let mut db_b = SqliteConnectOptions::new()
            .filename(src_b.join("altmount.db"))
            .connect()
            .await
            .unwrap();
        sqlx::query("UPDATE users SET user_id = 'other-admin'")
            .execute(&mut db_b)
            .await
            .unwrap();
        drop(db_b);

        // Trigger a retryable failure on attempt 1 (unreadable queued NZB) after all 8 files commit.
        std::fs::create_dir_all(src_a.join(".nzbs/tv/3.nzb")).unwrap();
        let db = Db::connect(&format!(
            "sqlite:{}",
            config_dir.join("infinidysk.sqlite").display()
        ))
        .await
        .unwrap();
        let cache = work.join("cache").to_string_lossy().into_owned();
        let vars_a = vec![(
            IMPORT_FROM_VAR.to_owned(),
            format!("altmount:{}", src_a.display()),
        )];
        let err = import_with_progress(&db, &config_dir, &vars_a, &cache, |_| {})
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("retryable failure"), "{err}");
        let cfg: HashMap<String, String> = db.config().await.unwrap().into_iter().collect();
        assert_eq!(
            cfg.get(ALTMOUNT_STATE_KEY).map(String::as_str),
            Some("\"started\"")
        );
        assert!(cfg.contains_key(ALTMOUNT_SOURCE_KEY));
        assert!(db.has_legacy_paths().await.unwrap());
        // Stand in for probe usage the first attempt stored; the resume must keep it.
        let mut usage: HashMap<Uuid, serde_json::Value> =
            serde_json::from_str(&cfg["provider_usage"]).unwrap();
        let [provider_id] = usage.keys().copied().collect::<Vec<_>>()[..] else {
            panic!("expected one provider counter: {usage:?}");
        };
        usage.get_mut(&provider_id).unwrap()["used"] = 1234.into();
        let probed = serde_json::to_string(&usage).unwrap();
        db.write_config(&[("provider_usage", &probed)], &[])
            .await
            .unwrap();

        // Attempting to resume with a different installation B must be rejected.
        let vars_b = vec![(
            IMPORT_FROM_VAR.to_owned(),
            format!("altmount:{}", src_b.display()),
        )];
        let mismatch = import_with_progress(&db, &config_dir, &vars_b, &cache, |_| {})
            .await
            .unwrap_err()
            .to_string();
        assert!(
            mismatch.contains("does not match the installation"),
            "{mismatch}"
        );

        // Fix the queued NZB and remount installation A at a different local path: resume succeeds
        // even though 0 new files are imported, and ALTMOUNT_PATHS_KEY is still written.
        std::fs::remove_dir(src_a.join(".nzbs/tv/3.nzb")).unwrap();
        std::fs::write(
            src_a.join(".nzbs/tv/3.nzb"),
            b"<?xml version=\"1.0\"?><nzb xmlns=\"http://www.newzbin.com/DTD/2003/nzb\"><file poster=\"a\" date=\"1\" subject=\"1.bin\"><groups><group>alt.binaries.test</group></groups><segments><segment bytes=\"4096\" number=\"1\">q-0@loopback</segment></segments></file></nzb>",
        )
        .unwrap();
        let src_a_remounted = work.join("altmount-a-remounted");
        std::fs::rename(&src_a, &src_a_remounted).unwrap();
        let vars_remounted = vec![(
            IMPORT_FROM_VAR.to_owned(),
            format!("altmount:{}", src_a_remounted.display()),
        )];
        import_with_progress(&db, &config_dir, &vars_remounted, &cache, |_| {})
            .await
            .unwrap();

        let cfg: HashMap<String, String> = db.config().await.unwrap().into_iter().collect();
        assert_eq!(
            cfg.get(ALTMOUNT_STATE_KEY).map(String::as_str),
            Some("\"done\"")
        );
        assert!(!cfg.contains_key(ALTMOUNT_SOURCE_KEY));
        assert!(
            cfg.contains_key(ALTMOUNT_PATHS_KEY),
            "ALTMOUNT_PATHS_KEY must be written from persisted legacy_paths"
        );
        let usage: HashMap<Uuid, serde_json::Value> =
            serde_json::from_str(&cfg["provider_usage"]).unwrap();
        assert!(
            usage
                .get(&provider_id)
                .and_then(|u| u["used"].as_u64())
                .is_some_and(|used| used >= 1234),
            "{usage:?}"
        );

        std::fs::remove_dir_all(work).unwrap();
    }

    #[tokio::test]
    async fn altmount_startup_uses_provider_env_override_for_probes_without_persisting_it() {
        use infinidysk_testkit::{Corpus, LoopbackServer, post};
        use sqlx::ConnectOptions as _;
        use sqlx::sqlite::SqliteConnectOptions;

        fn copy_dir(from: &Path, to: &Path) {
            std::fs::create_dir_all(to).unwrap();
            for entry in std::fs::read_dir(from).unwrap() {
                let entry = entry.unwrap();
                let target = to.join(entry.file_name());
                if entry.file_type().unwrap().is_dir() {
                    copy_dir(&entry.path(), &target);
                } else {
                    std::fs::copy(entry.path(), target).unwrap();
                }
            }
        }

        const ARTICLE: usize = 4096;
        let plain = Corpus::generate(1, 5, ARTICLE).data[..5 * ARTICLE - 100].to_vec();
        let vol1 = Corpus::generate(2, 3, ARTICLE).data[..3 * ARTICLE - 10].to_vec();
        let vol2 = Corpus::generate(3, 4, ARTICLE).data[..4 * ARTICLE - 20].to_vec();
        let server = LoopbackServer::start(
            [
                post("plain", "1.bin", &plain, ARTICLE),
                post("vol1", "2.bin", &vol1, ARTICLE),
                post("vol2", "3.bin", &vol2, ARTICLE),
            ]
            .concat(),
        )
        .await
        .unwrap();

        let fixtures =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../import/tests/fixtures/altmount");
        let work = std::env::temp_dir().join(format!("infinidysk-am-prov-{}", Uuid::new_v4()));
        let src = work.join("altmount");
        let config_dir = work.join("config");
        std::fs::create_dir_all(&config_dir).unwrap();
        copy_dir(&fixtures, &src);
        let sql = std::fs::read_to_string(src.join("altmount.sql")).unwrap();
        let mut raw_db = SqliteConnectOptions::new()
            .filename(src.join("altmount.db"))
            .create_if_missing(true)
            .connect()
            .await
            .unwrap();
        sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
            .execute(&mut raw_db)
            .await
            .unwrap();
        drop(raw_db);

        let db = Db::connect(&format!(
            "sqlite:{}",
            config_dir.join("infinidysk.sqlite").display()
        ))
        .await
        .unwrap();
        let override_providers = serde_json::json!([{
            "id": Uuid::now_v7(),
            "name": "override-loopback",
            "hostname": "127.0.0.1",
            "port": server.addr().port(),
            "tls": false,
            "username": "",
            "password": "env-only-password",
            "max_connections": 2,
            "pipeline_depth": 1,
            "priority": 0,
            "enabled": true
        }])
        .to_string();
        let vars = vec![
            (
                IMPORT_FROM_VAR.to_owned(),
                format!("altmount:{}", src.display()),
            ),
            ("INFINIDYSK__PROVIDERS".to_owned(), override_providers),
        ];
        let cache = work.join("cache").to_string_lossy().into_owned();
        import_with_progress(&db, &config_dir, &vars, &cache, |_| {})
            .await
            .unwrap();

        // Both Probe files imported via the overridden loopback provider.
        assert!(
            db.item_by_path("/content/tv/1/4.mkv")
                .await
                .unwrap()
                .is_some()
        );
        assert!(
            db.item_by_path("/content/tv/3/11.mkv")
                .await
                .unwrap()
                .is_some()
        );
        assert!(server.body_commands() > 0);
        // Saved DB settings keep the migrated provider, NOT the environment-owned override.
        let store = ConfigStore::load_in(db.clone(), std::iter::empty(), cache)
            .await
            .unwrap();
        assert_eq!(store.settings().providers.len(), 1);
        assert_eq!(
            store.settings().providers[0].hostname,
            "news.example.invalid"
        );

        std::fs::remove_dir_all(work).unwrap();
    }

    #[test]
    fn altmount_settings_falls_back_when_mount_overlaps_config_dir() {
        let yaml = "
mount_path: /mnt
providers:
  - id: primary
    host: news.newshosting.com
    port: 563
    username: u1
    password: p1
    max_connections: 20
    tls: true
    enabled: true
    quota_bytes: 100000000000
";
        let config = infinidysk_import::altmount::Config::parse(yaml).unwrap();
        let install = infinidysk_import::altmount::InstallSettings {
            config,
            sab_api_key: Some("kept-sab-key".to_owned()),
            strm_key_hashes: Vec::new(),
            provider_quota_used: vec![75_000_000_000],
        };
        let up = altmount_settings(&install, "/mnt/config/cache").unwrap();
        assert_eq!(up.settings.mount.dir, Settings::default().mount.dir);
        assert_eq!(up.settings.sab.api_key.0, "kept-sab-key");
        assert_eq!(up.settings.providers.len(), 1);
        assert_eq!(
            up.quota_used,
            [(up.settings.providers[0].id, 75_000_000_000)]
        );
        assert!(
            up.notes
                .iter()
                .any(|n| n.contains("mount directory not carried over")),
            "{:?}",
            up.notes
        );
        let mut settings = up.settings;
        assert!(settings.validate_in("/mnt/config/cache").is_ok());
    }

    #[tokio::test]
    async fn altmount_startup_seeds_provider_quota_usage_into_db() {
        use sqlx::ConnectOptions as _;
        use sqlx::sqlite::SqliteConnectOptions;

        let work = std::env::temp_dir().join(format!("infinidysk-am-quota-{}", Uuid::new_v4()));
        let src = work.join("altmount");
        let config_dir = work.join("config");
        std::fs::create_dir_all(src.join("metadata")).unwrap();
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::write(
            src.join("config.yaml"),
            "import:
  import_strategy: SYMLINK
providers:
  - id: primary
    host: news.example.invalid
    port: 563
    username: u1
    password: p1
    max_connections: 10
    tls: true
    enabled: true
    quota_bytes: 100000000000
",
        )
        .unwrap();
        let sql = std::fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../import/tests/fixtures/altmount/altmount.sql"),
        )
        .unwrap();
        let mut raw_db = SqliteConnectOptions::new()
            .filename(src.join("altmount.db"))
            .create_if_missing(true)
            .connect()
            .await
            .unwrap();
        sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
            .execute(&mut raw_db)
            .await
            .unwrap();
        sqlx::raw_sql(
            "DELETE FROM import_queue;
             DELETE FROM import_history;
             INSERT OR REPLACE INTO system_stats (key, value) \
             VALUES ('quota_used:primary', 100000000000);",
        )
        .execute(&mut raw_db)
        .await
        .unwrap();
        drop(raw_db);

        let db = Db::connect(&format!(
            "sqlite:{}",
            config_dir.join("infinidysk.sqlite").display()
        ))
        .await
        .unwrap();
        let cache = work.join("cache").to_string_lossy().into_owned();
        let vars = vec![(
            IMPORT_FROM_VAR.to_owned(),
            format!("altmount:{}", src.display()),
        )];
        import_with_progress(&db, &config_dir, &vars, &cache, |_| {})
            .await
            .unwrap();

        let store = ConfigStore::load_in(db.clone(), std::iter::empty(), cache)
            .await
            .unwrap();
        let provider_id = store.settings().providers[0].id;
        let reloaded = Quotas::load(db).await.unwrap();
        reloaded.configure(&store.settings().providers);
        let usage = reloaded.usage(provider_id);
        assert_eq!(usage.used(), 100_000_000_000);
        assert!(usage.exhausted());

        std::fs::remove_dir_all(work).unwrap();
    }

    #[test]
    fn staged_altmount_guard_removes_snapshot_on_drop_and_explicit_remove() {
        let dir = std::env::temp_dir().join(format!("infinidysk-pg-guard-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let staged = dir.join(infinidysk_import::altmount::postgres::STAGED);
        let tmp = dir.join("altmount-postgres-import.sqlite.tmp");

        // Simulates an error, panic, or cancellation after staging: Drop deletes the snapshot.
        {
            let _guard = StagedAltmountGuard::new(&dir);
            std::fs::write(&staged, b"secret-snapshot").unwrap();
            std::fs::write(&tmp, b"partial").unwrap();
        }
        assert!(!staged.exists());
        assert!(!tmp.exists());

        // Normal completion calls remove() explicitly before writing "done".
        let guard = StagedAltmountGuard::new(&dir);
        std::fs::write(&staged, b"secret-snapshot").unwrap();
        guard.remove().unwrap();
        assert!(!staged.exists());

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn altmount_postgres_failed_import_removes_staged_snapshot() {
        let Ok(base) = std::env::var("INFINIDYSK_TEST_POSTGRES_URL") else {
            eprintln!("skipped: INFINIDYSK_TEST_POSTGRES_URL is not set");
            return;
        };
        let name = format!("altmount_pg_fail_{}", Uuid::new_v4().simple());
        let dsn = crate::database::test_postgres_url(&base, &name);
        let admin = sqlx::PgPool::connect(&base).await.unwrap();
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!("CREATE DATABASE \"{name}\"")))
            .execute(&admin)
            .await
            .unwrap();
        let expected_db = name.clone();
        let outcome = tokio::spawn(async move {
            let pg = sqlx::PgPool::connect(&dsn).await.unwrap();
            let current: String = sqlx::query_scalar("SELECT current_database()")
                .fetch_one(&pg)
                .await
                .unwrap();
            assert_eq!(current, expected_db);
            sqlx::raw_sql(
                "CREATE TABLE goose_db_version (id SERIAL PRIMARY KEY, version_id BIGINT NOT NULL, is_applied BOOLEAN NOT NULL);
                 INSERT INTO goose_db_version (version_id, is_applied) VALUES (66, TRUE);
                 CREATE TABLE users (id BIGSERIAL PRIMARY KEY, user_id TEXT NOT NULL, is_admin BOOLEAN NOT NULL DEFAULT FALSE, api_key TEXT);
                 INSERT INTO users (user_id, is_admin, api_key) VALUES ('admin', TRUE, 'secret-key');
                 CREATE TABLE system_state (key TEXT PRIMARY KEY, value TEXT NOT NULL);
                 CREATE TABLE system_stats (key TEXT PRIMARY KEY, value BIGINT NOT NULL);
                 CREATE TABLE import_history (id BIGSERIAL PRIMARY KEY, download_id TEXT, nzb_name TEXT NOT NULL, file_size BIGINT, virtual_path TEXT NOT NULL, category TEXT, completed_at TIMESTAMPTZ);
                 CREATE TABLE file_health (id BIGSERIAL PRIMARY KEY, file_path TEXT NOT NULL, status TEXT NOT NULL, last_checked TIMESTAMPTZ, scheduled_check_at TIMESTAMPTZ);
                 CREATE TABLE import_queue (id BIGSERIAL PRIMARY KEY, download_id TEXT, nzb_path TEXT NOT NULL, status TEXT NOT NULL, category TEXT, priority BIGINT NOT NULL DEFAULT 2, file_size BIGINT, created_at TIMESTAMPTZ);",
            )
            .execute(&pg)
            .await
            .unwrap();
            pg.close().await;

            let work = std::env::temp_dir().join(format!("infinidysk-am-pg-fail-{}", Uuid::new_v4()));
            let src = work.join("altmount");
            let config_dir = work.join("config");
            std::fs::create_dir_all(src.join("metadata")).unwrap();
            std::fs::create_dir_all(&config_dir).unwrap();
            let yaml_dsn = dsn.replace('\'', "''");
            std::fs::write(
                src.join("config.yaml"),
                format!(
                    "database:\n  type: postgres\n  dsn: '{yaml_dsn}'\n\
                     metadata:\n  root_path: '/config/metadata'\n\
                     import:\n  import_strategy: 'NONE'\n"
                ),
            )
            .unwrap();

            let db = Db::connect(&format!(
                "sqlite:{}",
                config_dir.join("infinidysk.sqlite").display()
            ))
            .await
            .unwrap();
            let cache = work.join("cache").to_string_lossy().into_owned();
            let err = import_altmount_with_progress(
                &db,
                &config_dir,
                &src,
                Path::new("/config"),
                &[],
                &cache,
                |_| {},
            )
            .await
            .unwrap_err();
            assert!(err.to_string().contains("NONE is not supported"), "{err}");
            assert!(
                !config_dir
                    .join(infinidysk_import::altmount::postgres::STAGED)
                    .exists(),
                "staged PostgreSQL snapshot must be deleted when import fails after copying"
            );
            std::fs::remove_dir_all(work).unwrap();
        })
        .await;
        let dropped = sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "DROP DATABASE IF EXISTS \"{name}\" WITH (FORCE)"
        )))
        .execute(&admin)
        .await;
        admin.close().await;
        if let Err(error) = outcome {
            std::panic::resume_unwind(error.into_panic());
        }
        dropped.expect("drop the test database");
    }

    #[test]
    fn npgsql_connection_string_preserves_supported_settings_and_rejects_unsupported_ssl() {
        let no_env = |_: &str| None;
        // Omitting sslmode omits SSL Mode so 1.x uses its default (Prefer), not Disable.
        assert_eq!(
            npgsql_connection_string_with(
                "postgres://alice:s%3Becret%3D1@db.example:5433/postgres?application_name=upgrade/test&dbname=postgres",
                "tmp_db",
                no_env,
            )
            .unwrap(),
            "Host=db.example;Port=5433;Database=tmp_db;Username=alice;Password=\"s;ecret=1\""
        );
        // A decoded control character is quoted: the 1.x parser rejects it unquoted.
        assert_eq!(
            npgsql_connection_string_with(
                "postgres://alice:p%0Aq@db.example/postgres",
                "tmp_db",
                no_env
            )
            .unwrap(),
            "Host=db.example;Port=5432;Database=tmp_db;Username=alice;Password=\"p\nq\""
        );

        // postgresql:// scheme, IPv6 host, default port, optional password, and explicit sslmode.
        assert_eq!(
            npgsql_connection_string_with(
                "postgresql://alice@[::1]/postgres?sslmode=require",
                "tmp_db",
                no_env,
            )
            .unwrap(),
            "Host=::1;Port=5432;Database=tmp_db;Username=alice;SSL Mode=Require"
        );
        assert_eq!(
            npgsql_connection_string_with(
                "postgres://alice:pw@localhost?ssl-mode=disable",
                "tmp_db",
                no_env,
            )
            .unwrap(),
            "Host=localhost;Port=5432;Database=tmp_db;Username=alice;Password=pw;SSL Mode=Disable"
        );

        // PGPORT and PGSSLMODE apply when absent from the URL, while URL values take precedence.
        assert_eq!(
            npgsql_connection_string_with("postgres://alice@localhost/postgres", "tmp_db", |key| {
                match key {
                    "PGPORT" => Some("5439".to_owned()),
                    "PGSSLMODE" => Some("require".to_owned()),
                    _ => None,
                }
            })
            .unwrap(),
            "Host=localhost;Port=5439;Database=tmp_db;Username=alice;SSL Mode=Require"
        );
        assert_eq!(
            npgsql_connection_string_with(
                "postgres://alice@localhost:5434/postgres?sslmode=disable",
                "tmp_db",
                |key| match key {
                    "PGPORT" => Some("5439".to_owned()),
                    "PGSSLMODE" => Some("verify-full".to_owned()),
                    _ => None,
                },
            )
            .unwrap(),
            "Host=localhost;Port=5434;Database=tmp_db;Username=alice;SSL Mode=Disable"
        );

        // Unsupported certificate/SSL modes and overrides fail explicitly without leaking credentials.
        let secret_user = "secret_pg_user_99";
        let secret_pass = "secret_pg_pass_99";
        for (bad, want) in [
            (
                format!(
                    "postgres://{secret_user}:{secret_pass}@h:5432/postgres?sslmode=verify-full"
                ),
                "verify-ca or verify-full",
            ),
            (
                format!("postgres://{secret_user}:{secret_pass}@h:5432/postgres?sslmode=verify-ca"),
                "verify-ca or verify-full",
            ),
            (
                format!(
                    "postgres://{secret_user}:{secret_pass}@h:5432/postgres?sslmode=require&sslrootcert=/etc/ssl/ca.pem"
                ),
                "`sslrootcert`",
            ),
            (
                format!(
                    "postgres://{secret_user}:{secret_pass}@h:5432/postgres?sslcert=/etc/ssl/client.crt"
                ),
                "`sslcert`",
            ),
            (
                format!(
                    "postgres://{secret_user}:{secret_pass}@%2Fvar%2Frun%2Fpostgresql/postgres"
                ),
                "Unix socket",
            ),
            (
                format!(
                    "postgres://{secret_user}:{secret_pass}@h:5432/postgres?host=/var/run/postgresql"
                ),
                "`host`",
            ),
        ] {
            let err = npgsql_connection_string_with(&bad, "tmp_db", no_env).unwrap_err();
            assert!(err.contains(want), "expected `{want}` in `{err}`");
            assert!(
                !err.contains(secret_user) && !err.contains(secret_pass),
                "diagnostic leaked credentials: {err}"
            );
        }

        let base_url = format!("postgres://{secret_user}:{secret_pass}@h/postgres");
        for (var, val, want) in [
            ("PGPORT", "not-a-port", "`PGPORT`"),
            ("PGPORT", " 5439 ", "`PGPORT`"),
            ("PGSSLMODE", "verify-full", "verify-ca or verify-full"),
            ("PGSSLMODE", " require ", "`PGSSLMODE`"),
            ("PGSSLROOTCERT", "/etc/ssl/ca.pem", "`PGSSLROOTCERT`"),
            ("PGSSLCERT", "/etc/ssl/client.crt", "`PGSSLCERT`"),
            ("PGSSLKEY", "/etc/ssl/client.key", "`PGSSLKEY`"),
            ("PGHOSTADDR", "127.0.0.1", "`PGHOSTADDR`"),
            ("PGOPTIONS", "-c search_path=alt", "`PGOPTIONS`"),
        ] {
            let err = npgsql_connection_string_with(&base_url, "tmp_db", |key| {
                (key == var).then(|| val.to_owned())
            })
            .unwrap_err();
            assert!(err.contains(want), "expected `{want}` in `{err}`");
            assert!(
                !err.contains(secret_user) && !err.contains(secret_pass),
                "diagnostic leaked credentials: {err}"
            );
        }
    }
}
