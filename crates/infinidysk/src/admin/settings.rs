//! Settings, revealed keys, the provider catalog and performance tuning.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::header;
use axum::response::IntoResponse;
use infinidysk_nntp::catalog;
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;
use tokio::time::{Instant, timeout_at};
use utoipa::{IntoParams, ToSchema};
use uuid::Uuid;

use super::{Admin, ApiError, Fail};
use crate::config::{self, ConfigStore, ImportStrategy, Settings};
use crate::healthcheck::{ProbeError, bounded};

#[derive(Serialize, ToSchema)]
pub(super) struct SettingsView {
    /// Secrets are masked; send the mask back to keep them.
    settings: Settings,
    /// Factory values for individual resets, before environment overrides.
    advanced_defaults: AdvancedDefaults,
    /// Dotted paths fixed by environment variables.
    locked: Vec<String>,
    /// Saved changes that apply only after a restart (mount directory, built-in FUSE
    /// mount on or off, file manager deletes, read-ahead memory, FUSE tuning, PAR2 repair,
    /// experiments, remote rclone mount).
    restart_required: bool,
    /// What `settings.experiments` may name.
    experiments: &'static [config::Experiment],
    /// Experiments `INFINIDYSK_EXPERIMENTS` switches on whatever the settings say.
    env_experiments: Vec<String>,
    /// Changes on every save and restart; send it with `PATCH` to write only these settings.
    revision: Uuid,
}

/// Only the fields shown under Advanced settings. Never send a second settings
/// document with credentials or generated keys.
#[derive(Serialize, ToSchema)]
#[expect(clippy::struct_excessive_bools, reason = "independent switch defaults")]
struct AdvancedDefaults {
    client_delete: bool,
    history_retention_days: u32,
    nzb_retention_days: u32,
    nzb_user_agent: config::NzbUserAgent,
    verify_article_offsets: bool,
    import_check_percent: u8,
    check_percent: u8,
    par2_repair: bool,
    epoch_times: bool,
    scopes: String,
    username_claim: String,
}

impl Default for AdvancedDefaults {
    fn default() -> Self {
        let queue = config::Queue::default();
        let health = config::Health::default();
        let oidc = config::Oidc::default();
        Self {
            client_delete: config::WebDav::default().client_delete,
            history_retention_days: config::Queue::HISTORY_DAYS,
            nzb_retention_days: queue.nzb_retention_days,
            nzb_user_agent: queue.nzb_user_agent,
            verify_article_offsets: queue.verify_article_offsets,
            import_check_percent: health.import_check_percent,
            check_percent: health.check_percent,
            par2_repair: health.par2_repair,
            epoch_times: config::Mount::default().epoch_times,
            scopes: oidc.scopes,
            username_claim: oidc.username_claim,
        }
    }
}

fn view(admin: &Admin, store: &ConfigStore) -> SettingsView {
    SettingsView {
        revision: store.revision(),
        settings: store.settings().masked(),
        advanced_defaults: AdvancedDefaults::default(),
        locked: store.locked().collect(),
        restart_required: admin.live.restart_required(store.settings()),
        experiments: &config::EXPERIMENTS,
        env_experiments: infinidysk_core::env_experiments()
            .into_iter()
            .filter(|name| !config::promoted_experiment(name))
            .collect(),
    }
}

/// Every setting with secrets masked, which ones the environment locks, and whether saved
/// changes wait for a restart.
#[utoipa::path(get, path = "/api/v1/settings", tag = "settings",
    responses((status = 200, body = SettingsView)))]
pub(super) async fn get_settings(State(admin): State<Arc<Admin>>) -> Json<SettingsView> {
    let store = admin.config.read().await;
    Json(view(&admin, &store))
}

/// Replaces settings. Older documents that omit `notification_destinations`,
/// `webdav.client_delete`, `queue.history_retention_days`, `queue.nzb_user_agent`,
/// `debrid.accounts` or `torrents.clients` keep the saved values. Send `[]` to clear a list or
/// `null` for indefinite completed download history. A new debrid token is checked with its
/// service first, and an account of a user infinidysk knew before gets its earlier `id`.
#[utoipa::path(put, path = "/api/v1/settings", tag = "settings", request_body = Settings,
    responses(
        (status = 200, body = SettingsView),
        (status = 400, body = ApiError, description = "Invalid or locked by the environment"),
        (status = 409, body = ApiError, description = "Settings changed during the write"),
    ))]
pub(super) async fn put_settings(
    State(admin): State<Arc<Admin>>,
    body: Result<Json<serde_json::Value>, axum::extract::rejection::JsonRejection>,
) -> Result<Json<SettingsView>, Fail> {
    let Ok(Json(serde_json::Value::Object(tree))) = body else {
        return Err(Fail::Bad("Expected a valid settings object".into()));
    };
    let keep_destinations = !tree.contains_key("notification_destinations");
    let omits = |section: &str, key: &str| {
        tree.get(section)
            .is_none_or(|section| section.get(key).is_none())
    };
    let keep_client_delete = omits("webdav", "client_delete");
    let keep_history = omits("queue", "history_retention_days");
    let keep_user_agent = omits("queue", "nzb_user_agent");
    let keep_accounts = omits("debrid", "accounts");
    let keep_clients = omits("torrents", "clients");
    let mut settings = config::decode_settings(serde_json::Value::Object(tree))?;
    let mut expected = None;
    if keep_destinations
        || keep_history
        || keep_user_agent
        || keep_client_delete
        || keep_accounts
        || keep_clients
    {
        let store = admin.config.read().await;
        // Masked secrets are restored on save for entries that keep their IDs.
        if keep_destinations {
            settings.notification_destinations =
                store.settings().masked().notification_destinations;
        }
        if keep_history {
            settings.queue.history_retention_days = store.settings().queue.history_retention_days;
        }
        if keep_user_agent {
            settings.queue.nzb_user_agent = store.settings().queue.nzb_user_agent;
        }
        if keep_client_delete {
            settings.webdav.client_delete = store.settings().webdav.client_delete;
        }
        if keep_accounts {
            // A token in full would count as entered again.
            settings.debrid = store.settings().masked().debrid;
        }
        if keep_clients {
            settings.torrents.clone_from(&store.settings().torrents);
        }
        // A concurrent save may have changed an omitted value.
        expected = Some(store.revision());
    }
    write_settings(admin, settings, expected).await
}

const STALE: &str = "the settings changed after this revision was read; read them again";

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct SettingsPatch {
    /// The `revision` of the settings the changes were made against.
    revision: Uuid,
    /// Settings to change, shaped like `settings`. Objects merge; values and lists
    /// replace. A list entry that keeps its `id` keeps a secret it leaves out.
    #[schema(value_type = HashMap<String, serde_json::Value>)]
    changes: serde_json::Map<String, serde_json::Value>,
}

/// Changes only the given settings, if none changed since `revision` was read. A new debrid
/// token is checked with its service first, and an account of a user infinidysk knew before
/// gets its earlier `id`.
#[utoipa::path(patch, path = "/api/v1/settings", tag = "settings", request_body = SettingsPatch,
    responses(
        (status = 200, body = SettingsView),
        (status = 400, body = ApiError, description = "Invalid or locked by the environment"),
        (status = 409, body = ApiError, description = "The settings changed after `revision`"),
    ))]
pub(super) async fn patch_settings(
    State(admin): State<Arc<Admin>>,
    body: Result<Json<SettingsPatch>, axum::extract::rejection::JsonRejection>,
) -> Result<Json<SettingsView>, Fail> {
    let Ok(Json(mut patch)) = body else {
        return Err(Fail::Bad(
            "expected a JSON object with a UUID revision and an object of changes".to_owned(),
        ));
    };
    let mut snapshot = {
        let store = admin.config.read().await;
        if store.revision() != patch.revision {
            return Err(Fail::Conflict(STALE.to_owned()));
        }
        keep_list_secrets(&mut patch.changes, store.settings())?;
        serde_json::to_value(store.settings().masked()).map_err(|_| Fail::Internal)?
    };
    let changes = serde_json::Value::Object(patch.changes);
    config::check_lists(&changes)?;
    config::merge(&mut snapshot, changes.clone());
    let candidate = config::decode_settings(snapshot)?;
    let decoded = serde_json::to_value(&candidate).map_err(|_| Fail::Internal)?;
    config::check_input("", &changes, &decoded)?;
    write_settings(admin, candidate, Some(patch.revision)).await
}

/// A replaced list keeps the secret of every entry that stays and takes none for a new one.
fn keep_list_secrets(
    changes: &mut serde_json::Map<String, serde_json::Value>,
    current: &Settings,
) -> Result<(), Fail> {
    use serde_json::Value;
    let bad = |path: String, reason: &str| Fail::Setting(path, reason.to_owned());
    // A notification has several secrets. Supply only the masked fields from the
    // same service and id. ConfigStore checks the destination before restoring them.
    if let Some(Value::Array(entries)) = changes.get_mut("notification_destinations") {
        for entry in entries {
            let Some(id) = entry
                .get("id")
                .and_then(Value::as_str)
                .and_then(|s| Uuid::parse_str(s).ok())
            else {
                continue;
            };
            let Some(old) = current
                .notification_destinations
                .iter()
                .find(|d| d.id == id)
            else {
                continue;
            };
            let mut old = old.clone();
            old.mask();
            let Value::Object(fields) =
                serde_json::to_value(old.service).map_err(|_| Fail::Internal)?
            else {
                continue;
            };
            let Some(Value::Object(service)) = entry.get_mut("service") else {
                continue;
            };
            if service.get("kind") == fields.get("kind") {
                for (field, value) in fields {
                    if value == config::MASK {
                        service.entry(field).or_insert(value);
                    }
                }
            }
        }
    }
    let ids = |ids: &mut dyn Iterator<Item = Uuid>| ids.collect::<Vec<Uuid>>();
    for (list, secret, saved) in [
        (
            "providers",
            "password",
            ids(&mut current.providers.iter().map(|p| p.id)),
        ),
        (
            "arr_instances",
            "api_key",
            ids(&mut current.arr_instances.iter().map(|a| a.id)),
        ),
        (
            "debrid.accounts",
            "token",
            ids(&mut current.debrid.accounts.iter().map(|a| a.id)),
        ),
        (
            "torrents.clients",
            "password",
            ids(&mut current.torrents.clients.iter().map(|c| c.id)),
        ),
    ] {
        let at = match list.split_once('.') {
            Some((section, key)) => changes.get_mut(section).and_then(|s| s.get_mut(key)),
            None => changes.get_mut(list),
        };
        let Some(Value::Array(entries)) = at else {
            continue;
        };
        for (index, entry) in entries.iter_mut().enumerate() {
            let Value::Object(entry) = entry else {
                continue;
            };
            let id = entry
                .get("id")
                .and_then(Value::as_str)
                .and_then(|id| Uuid::parse_str(id).ok())
                .ok_or_else(|| bad(format!("{list}[{index}].id"), "expected a UUID"))?;
            let stays = saved.contains(&id);
            match entry.get(secret) {
                None if stays => {
                    entry.insert(secret.to_owned(), Value::String(config::MASK.to_owned()));
                }
                Some(Value::String(text)) if text == config::MASK && !stays => {
                    return Err(bad(
                        format!("{list}[{index}].{secret}"),
                        "enter the secret for a new entry",
                    ));
                }
                _ => {}
            }
        }
    }
    Ok(())
}

/// Saves `settings` and applies them; with `expected`, only if the revision is still that.
/// Refuses settings whose enabled providers startup could not build. Saving them would
/// pass validation, fail to apply, and then stop the next start before the admin API.
fn check_candidate_endpoints(settings: &Settings) -> Result<(), Fail> {
    let mut providers = settings.providers.clone();
    for (i, p) in providers.iter_mut().enumerate() {
        // An entry that does not resolve fails validation when it is saved.
        if p.resolve(&config::Provider::label(i)).is_err() {
            return Ok(());
        }
    }
    match crate::app::check_endpoints(&providers) {
        Ok(()) => Ok(()),
        Err(crate::app::EndpointCheck::Host(error)) => Err(error.into()),
        Err(crate::app::EndpointCheck::Other(error)) => {
            tracing::warn!(
                target: "infinidysk::admin",
                reason = %error,
                "could not configure Usenet providers",
            );
            Err(Fail::Failed(
                "could not configure Usenet providers".to_owned(),
            ))
        }
    }
}

async fn write_settings(
    admin: Arc<Admin>,
    mut settings: Settings,
    mut expected: Option<Uuid>,
) -> Result<Json<SettingsView>, Fail> {
    // The probe can hang on a dead share, so it runs before the settings lock.
    let wanted = |current: &config::Imports, next: &config::Imports| {
        let dir = next.strm_dir.trim();
        (next.strategy == ImportStrategy::Strm
            && dir.starts_with('/')
            && (current.strategy != next.strategy || current.strm_dir != dir))
            .then(|| dir.to_owned())
    };
    check_candidate_endpoints(&settings)?;
    let (probed, saved, revision) = {
        let store = admin.config.read().await;
        (
            wanted(&store.settings().imports, &settings.imports),
            store.settings().clone(),
            store.revision(),
        )
    };
    // A save that will be refused probes nothing and asks no service.
    if expected.is_some_and(|expected| expected != revision) {
        return Err(Fail::Conflict(STALE.to_owned()));
    }
    let saved_bucket = saved.par2_bucket.clone();
    if let Some(dir) = &probed
        && let Err(reason) = admin.live.probe_strm_dir(dir).await
    {
        return Err(Fail::Setting(
            "imports.strm_dir".to_owned(),
            format!("Cannot write STRM files in {dir:?}: {reason}"),
        ));
    }
    // A new debrid token is taken only for the user its service names. That asks the
    // service here, before any lock, and holds only for the settings just read.
    let confirmed = admin.debrid.confirm(&saved, &mut settings).await?;
    if !confirmed.is_empty() {
        expected = Some(revision);
    }
    // A bucket change does its network I/O here, before any lock, and then commits only
    // if no other save came between.
    let bucket = admin.repairs.bucket();
    let planned = bucket
        .prepare(&saved_bucket, &settings.par2_bucket, revision)
        .await?;
    let save = async move {
        let bucket = admin.repairs.bucket();
        let transition = match &planned {
            Some(_) => Some(bucket.lock().await),
            None => None,
        };
        let mut store = admin.config.write().await;
        if store.settings().par2_bucket != saved_bucket
            || expected.is_some_and(|revision| revision != store.revision())
            || planned
                .as_ref()
                .is_some_and(|planned| planned.revision() != store.revision())
        {
            return Err(Fail::Conflict(STALE.to_owned()));
        }
        if let Some(dir) = wanted(&store.settings().imports, &settings.imports)
            && probed.as_ref() != Some(&dir)
        {
            return Err(Fail::Setting(
                "imports.strm_dir".to_owned(),
                "Settings changed while the STRM folder was checked; save again".to_owned(),
            ));
        }
        let dir = admin.live.default_cache_dir();
        let pins = admin
            .pins
            .check_settings(
                &crate::app::effective_tuning(&store.settings().performance, dir),
                &crate::app::effective_tuning(&settings.performance, dir),
                admin.live.cache(),
            )
            .await?;
        store.save(settings).await?;
        let saved_bucket = store.settings().par2_bucket.clone();
        // The save is committed: apply it even if a missing key cannot be generated, so
        // running services (notification workers among them) match what is stored.
        let generated = store.generate_missing_secrets().await;
        admin.debrid.apply(store.settings(), confirmed).await;
        let applied = admin.live.apply(store.settings()).await;
        drop(pins);
        let view = view(&admin, &store);
        drop(store);
        // Outside the settings lock: the commit waits for staging.
        if let Some(planned) = planned {
            bucket.commit(planned, &saved_bucket).await?;
        }
        drop(transition);
        if let Err(error) = applied {
            return Err(Fail::Bad(format!("saved, but could not apply: {error:#}")));
        }
        generated?;
        Ok(Json(view))
    };
    // After the first durable write a disconnected caller must not leave the old bucket or a
    // revoked account running with settings that have already changed.
    tokio::spawn(save).await.map_err(|_| Fail::Internal)?
}

#[derive(Serialize, ToSchema)]
pub(super) struct RevealedKey {
    value: String,
}

/// A stored key in plain text, so it can be copied. The passwords of torrent clients are
/// logins to infinidysk and can be copied too; no other password is revealed.
#[utoipa::path(get, path = "/api/v1/settings/keys/{name}", tag = "settings",
    params(("name" = String, Path, description = "`sab.api_key`, `sab.unread_api_key`, `auth.api_key`, `webdav.download_key`, `imports.strm_key` or `torrents.clients.{id}.password`")),
    responses((status = 200, body = RevealedKey), (status = 404, body = ApiError)))]
pub(super) async fn get_key(
    State(admin): State<Arc<Admin>>,
    Path(name): Path<String>,
) -> Result<impl IntoResponse, Fail> {
    let settings = admin.config.read().await.settings().clone();
    let key = match name.as_str() {
        "sab.api_key" => settings.sab.api_key,
        "sab.unread_api_key" => settings.sab.unread_api_key,
        "auth.api_key" => settings.auth.api_key,
        "webdav.download_key" => settings.webdav.download_key,
        "imports.strm_key" => settings.imports.strm_key,
        _ => client_password(&settings.torrents, &name).ok_or(Fail::NotFound)?,
    };
    Ok((
        [(header::CACHE_CONTROL, "no-store")],
        Json(RevealedKey { value: key.0 }),
    ))
}

/// The password that `torrents.clients.{id}.password` names.
fn client_password(torrents: &config::Torrents, name: &str) -> Option<config::Secret> {
    let id = name
        .strip_prefix("torrents.clients.")?
        .strip_suffix(".password")?;
    let client = torrents.clients.iter().find(|c| c.id.to_string() == id)?;
    Some(client.password.clone())
}

#[derive(Serialize, ToSchema)]
pub(super) struct Catalog {
    backbones: Vec<CatalogBackbone>,
    profiles: Vec<CatalogProfile>,
}

#[derive(Serialize, ToSchema)]
pub(super) struct CatalogBackbone {
    id: &'static str,
    name: &'static str,
}

#[derive(Serialize, ToSchema)]
pub(super) struct CatalogProfile {
    id: &'static str,
    name: &'static str,
    website: &'static str,
    /// The first is the default.
    servers: Vec<CatalogServer>,
}

#[derive(Serialize, ToSchema)]
pub(super) struct CatalogServer {
    hostname: &'static str,
    /// ISO 3166 alpha-2; absent for geo-balanced hostnames.
    region: Option<&'static str>,
    port: u16,
    backbone: &'static str,
}

/// Known providers to pick from.
#[utoipa::path(get, path = "/api/v1/catalog", tag = "settings",
    responses((status = 200, body = Catalog)))]
pub(super) async fn get_catalog() -> Json<Catalog> {
    Json(Catalog {
        backbones: catalog::BACKBONES
            .iter()
            .map(|b| CatalogBackbone {
                id: b.id,
                name: b.name,
            })
            .collect(),
        profiles: catalog::PROFILES
            .iter()
            .map(|p| CatalogProfile {
                id: p.id,
                name: p.name,
                website: p.website,
                servers: p
                    .servers
                    .iter()
                    .map(|s| CatalogServer {
                        hostname: s.hostname,
                        region: s.region,
                        port: s.port,
                        backbone: s.backbone,
                    })
                    .collect(),
            })
            .collect(),
    })
}

#[derive(Serialize, ToSchema)]
pub(super) struct PerformanceView {
    /// Every preset's values, to show what picking one changes.
    presets: Vec<PresetView>,
    /// Saved settings with overrides applied.
    effective: config::Tuning,
    cache: CacheView,
    /// Requests that skipped a provider because it recently lacked the article.
    missing_hits: u64,
    /// Free bytes on the volume of `dir` (default: the effective disk cache directory).
    free_bytes: Option<u64>,
}

#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub(super) struct PerformanceQuery {
    /// Directory to report free space for, before it is saved.
    pub(super) dir: Option<String>,
}

#[derive(Serialize, ToSchema)]
pub(super) struct PresetView {
    preset: config::Preset,
    tuning: config::Tuning,
}

/// Counters since start; sizes are bytes.
#[derive(Serialize, ToSchema)]
pub(super) struct CacheView {
    memory_enabled: bool,
    memory_bytes: u64,
    memory_capacity: u64,
    memory_items: u64,
    memory_hits: u64,
    /// Whether the disk tier is running (enabled and its directory writable).
    disk_enabled: bool,
    disk_bytes: u64,
    disk_capacity: u64,
    disk_items: u64,
    disk_hits: u64,
    /// Segments taken from a fetch another reader already had in flight.
    joined: u64,
    /// Segments fetched from providers.
    misses: u64,
    /// Bytes served without a provider request of their own.
    bytes_served: u64,
}

/// Overlapping edits wait their turn. If a request goes away, only the worker
/// keeps its slot, so a stuck filesystem cannot collect more blocked threads.
#[derive(Default)]
pub(crate) struct SpacePreview {
    serial: Mutex<()>,
    asking: Arc<AtomicBool>,
}

impl SpacePreview {
    async fn probe(
        &self,
        deadline: Instant,
        call: impl FnOnce() -> Option<u64> + Send + 'static,
    ) -> Option<u64> {
        let turn = timeout_at(deadline, self.serial.lock()).await.ok()?;
        // Tokio can return a ready lock or reply even after the deadline.
        if Instant::now() >= deadline {
            return None;
        }
        let result = bounded(&self.asking, "free-space", deadline, call).await;
        drop(turn);
        let reason = match result {
            Ok(bytes) if Instant::now() < deadline => return bytes,
            Err(ProbeError::Busy) => return None,
            Ok(_) | Err(ProbeError::TimedOut) => "the check timed out".to_owned(),
            Err(ProbeError::Spawn(error)) => format!("could not start the check: {error}"),
            Err(ProbeError::Panicked) => "the check panicked".to_owned(),
        };
        tracing::warn!(%reason, "could not preview free disk space");
        None
    }
}

/// Presets, effective tuning and live cache counters.
#[utoipa::path(get, path = "/api/v1/performance", tag = "settings", params(PerformanceQuery),
    responses((status = 200, body = PerformanceView)))]
pub(super) async fn get_performance(
    State(admin): State<Arc<Admin>>,
    Query(query): Query<PerformanceQuery>,
) -> Json<PerformanceView> {
    let default_cache_dir = admin.live.default_cache_dir();
    let effective = crate::app::effective_tuning(
        &admin.config.read().await.settings().performance,
        default_cache_dir,
    );
    let dir = query
        .dir
        .unwrap_or_else(|| effective.disk_cache_dir.clone());
    let s = admin.live.cache().stats();
    let missing_hits = admin.client.missing_hits();
    let mount = admin.live.mount_dir();
    let path = std::path::Path::new(&dir);
    let free_bytes = if !path.is_absolute() || (!mount.is_empty() && path.starts_with(mount)) {
        None
    } else {
        // Even a path outside the mount can resolve through FUSE. The same runtime
        // serves the mount, so every lookup, including parent fallback, runs off it.
        let deadline = Instant::now() + Duration::from_secs(3);
        admin
            .space_preview
            .probe(deadline, move || {
                infinidysk_stream::free_space(dir.as_ref())
            })
            .await
    };
    let disk = s.disk.as_ref();
    Json(PerformanceView {
        presets: config::Preset::ALL
            .into_iter()
            .map(|preset| PresetView {
                preset,
                tuning: config::Tuning {
                    disk_cache_dir: default_cache_dir.to_owned(),
                    ..preset.tuning()
                },
            })
            .collect(),
        effective,
        cache: CacheView {
            memory_enabled: s.memory_enabled,
            memory_bytes: s.memory_bytes,
            memory_capacity: s.memory_capacity,
            memory_items: s.memory_items,
            memory_hits: s.memory_hits,
            disk_enabled: disk.is_some(),
            disk_bytes: disk.map_or(0, |d| d.bytes),
            disk_capacity: disk.map_or(0, |d| d.capacity),
            disk_items: disk.map_or(0, |d| d.items),
            disk_hits: s.disk_hits,
            joined: s.joined,
            misses: s.misses,
            bytes_served: s.bytes_served,
        },
        missing_hits,
        free_bytes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn previews_queue_until_the_caller_leaves_but_never_stack_workers() {
        use futures_util::FutureExt as _;

        let preview = SpacePreview::default();
        let by = Instant::now() + Duration::from_secs(5);
        // An already expired request can acquire a free mutex on the first poll.
        let (started, called) = tokio::sync::oneshot::channel();
        let expired = preview.probe(Instant::now(), move || {
            let _ = started.send(());
            Some(0)
        });
        assert_eq!(expired.await, None);
        assert!(timeout_at(by, called).await.unwrap().is_err());

        let (release, held) = std::sync::mpsc::channel();
        let mut first = std::pin::pin!(preview.probe(by, move || {
            held.recv_timeout(Duration::from_secs(5)).ok()
        }));
        assert!(first.as_mut().now_or_never().is_none());
        let mut next = std::pin::pin!(preview.probe(by, || Some(2)));
        assert!(next.as_mut().now_or_never().is_none());
        release.send(1).unwrap();
        assert_eq!(first.await, Some(1));
        assert_eq!(next.await, Some(2));

        let (release, held) = std::sync::mpsc::channel();
        let mut cancelled =
            Box::pin(preview.probe(by, move || held.recv_timeout(Duration::from_secs(5)).ok()));
        assert!(cancelled.as_mut().now_or_never().is_none());
        let mut queued = std::pin::pin!(preview.probe(by, || Some(4)));
        assert!(queued.as_mut().now_or_never().is_none());
        drop(cancelled);
        // The caller released its turn, but the worker is still in the syscall.
        assert_eq!(queued.now_or_never(), Some(None));
        release.send(3).unwrap();
    }

    #[test]
    fn notification_patch_keeps_omitted_credentials_only_for_the_same_endpoint() {
        let id = Uuid::new_v4();
        let saved: Settings = serde_json::from_value(json!({"notification_destinations": [{
            "id": id, "name": "office", "enabled": true, "allow_private": false,
            "events": [], "service": {"kind":"webhook", "url":"https://example.org/notify", "secret":"test-only"}
        }]})).unwrap();
        let mut patch = json!({"notification_destinations": [{
            "id": id, "name": "alerts", "enabled": true, "allow_private": false,
            "events": [], "service": {"kind":"webhook"}
        }]});
        assert!(keep_list_secrets(patch.as_object_mut().unwrap(), &saved).is_ok());
        let service = &mut patch["notification_destinations"][0]["service"];
        assert_eq!(service["secret"], config::MASK);
        assert_eq!(service["url"], config::MASK);
        let mut same: Settings = serde_json::from_value(patch.clone()).unwrap();
        same.notification_destinations[0].restore(&saved).unwrap();
        assert_eq!(
            same.notification_destinations[0].service,
            saved.notification_destinations[0].service
        );
        patch["notification_destinations"][0]["service"]["url"] =
            json!("https://elsewhere.example.org");
        let mut moved: Settings = serde_json::from_value(patch).unwrap();
        assert!(moved.notification_destinations[0].restore(&saved).is_err());
    }
}
