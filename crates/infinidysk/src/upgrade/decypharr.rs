//! One-time startup import from a stopped Decypharr snapshot.

use std::fmt::Write as _;
use std::path::Path;
use std::sync::Arc;

use infinidysk_db::Db;
use infinidysk_import::{DebridService, Progress, decypharr::Install};
use infinidysk_nntp::{Bandwidth, Client, catalog};
use uuid::Uuid;

use super::{
    AltmountPaths, DECYPHARR_PATHS_KEY, DECYPHARR_SOURCE_KEY, DECYPHARR_STATE_KEY, REPORT_KEY,
};
use crate::config::{self, ConfigStore, Secret, Settings, UnownedAction};
use crate::quota::Quotas;

fn settings(install: &Install, notes: &mut Vec<String>) -> Settings {
    let config = install.config();
    let mut settings = Settings::default();
    settings.health.unowned_action = UnownedAction::ActionNeeded;
    if install.survey.has_mount() && !install.survey.needs_source() {
        config
            .mount_dir()
            .trim_end_matches('/')
            .clone_into(&mut settings.mount.dir);
    }
    if !config.categories.is_empty() {
        settings.sab.categories.clear();
        for category in &config.categories {
            let name = category.trim();
            if !name.is_empty() && !settings.sab.categories().any(|c| c == name) {
                settings.sab.categories.push(name.to_owned());
            }
        }
    }
    let mut models = config.model_providers();
    // Decypharr carries explicit backbones, not C# storage group names.
    let backbones: Vec<_> = models
        .iter_mut()
        .enumerate()
        .map(|(index, p)| {
            p.provider_id = super::imported_provider_id(index, p);
            let name = std::mem::take(&mut p.storage_group);
            catalog::BACKBONES
                .iter()
                .find(|b| b.id.eq_ignore_ascii_case(&name) || b.name.eq_ignore_ascii_case(&name))
                .map(|b| b.id.to_owned())
        })
        .collect();
    settings.providers = super::providers(models, &mut Vec::new(), notes);
    for (provider, backbone) in settings.providers.iter_mut().zip(backbones) {
        if provider.profile.is_none() && provider.backbone.is_none() {
            provider.backbone = backbone;
        }
    }
    settings.arr_instances = super::arr_instances(config.infer_arrs().0, notes);
    debrid_settings(install, &mut settings, notes);
    settings
}

/// The debrid accounts, under the ids that imported files name, and a login for each Arr
/// that used the old qBittorrent interface. No login may download before someone decides
/// it, so moving starts nothing at a service.
fn debrid_settings(install: &Install, settings: &mut Settings, notes: &mut Vec<String>) {
    settings.debrid.accounts = install
        .debrid_accounts()
        .iter()
        .map(|account| config::DebridAccount {
            id: account.id,
            name: label(&account.name),
            service: match account.service {
                DebridService::TorBox => config::DebridService::TorBox,
                DebridService::RealDebrid => config::DebridService::RealDebrid,
            },
            token: Secret(account.token.clone()),
            enabled: true,
        })
        .collect();
    let mut without_login = 0;
    for client in install.torrent_clients() {
        let name = label(&client.name);
        let clients = &mut settings.torrents.clients;
        if clients
            .iter()
            .any(|c| c.username.to_lowercase() == name.to_lowercase())
        {
            continue;
        }
        if clients.len() == config::MAX_TORRENT_CLIENTS {
            without_login += 1;
            continue;
        }
        clients.push(config::TorrentClient {
            id: Uuid::now_v7(),
            username: name.clone(),
            name,
            password: Secret(Uuid::new_v4().simple().to_string()),
            account: client.account,
            downloads: None,
        });
    }
    if !settings.torrents.clients.is_empty() {
        let names = settings.torrents.clients.iter().map(|c| c.name.as_str());
        notes.push(format!(
            "New torrent client logins: {}. Enter each in its Arr as a qBittorrent client, instead of Decypharr. A login refuses every torrent until you check its account and choose whether it may download",
            names.collect::<Vec<_>>().join(", ")
        ));
    }
    if without_login > 0 {
        notes.push(format!(
            "{without_login} more categories got no torrent client login, because the settings take no more. Add one for each that an Arr still uses"
        ));
    }

    let debrid = &install.survey.debrid;
    let known = install.debrid_accounts().len();
    let left = install.config().debrids.len().saturating_sub(known);
    if left > 0 {
        notes.push(format!(
            "{left} debrid accounts were not carried over: their service is not supported, they have no usable token in config.json, or they repeat the token or name of another account"
        ));
    }
    let proxied = |d: &infinidysk_import::decypharr::Debrid| !d.proxy.trim().is_empty();
    if install.config().debrids.iter().any(proxied) {
        notes.push("Proxies of debrid accounts are not carried over".to_owned());
    }
    if debrid.importable().files > 0 {
        notes.push(format!(
            "{} files at debrid services are unchecked until infinidysk has looked at the accounts. Nothing was added, selected or deleted there",
            debrid.importable().files
        ));
    }
}

/// `text` as the settings take a name: one line of at most 100 characters.
fn label(text: &str) -> String {
    let line: String = text.chars().filter(|c| !c.is_control()).take(100).collect();
    let line = line.trim();
    if line.is_empty() { "imported" } else { line }.to_owned()
}

// Pick a mount that remains safe when the runtime override is removed. The last
// fallback sits at the root, so it stays clear of a config folder and an old mount
// that together cover both /mnt and /media.
async fn mixed_mount(old: &str, cache: &str, default: &str) -> anyhow::Result<String> {
    let config_dir = Path::new(cache)
        .parent()
        .ok_or_else(|| anyhow::anyhow!("missing config directory"))?;
    for candidate in [
        default,
        "/mnt/infinidysk-usenet",
        "/media/infinidysk-usenet",
        "/infinidysk-usenet",
    ] {
        let path = Path::new(candidate);
        // Skip a candidate that cannot be resolved, such as a dangling link.
        // A config folder or old mount that cannot be resolved stays fatal.
        if config::resolved_mount(path).await.is_err() {
            continue;
        }
        if !config::mounts_overlap(config_dir, path).await?
            && !config::mounts_overlap(Path::new(old), path).await?
        {
            return Ok(candidate.to_owned());
        }
    }
    anyhow::bail!(
        "Mixed Decypharr libraries require separate mount paths outside the config directory"
    )
}

pub(super) async fn import(
    db: &Db,
    dir: &Path,
    vars: &[(String, String)],
    default_cache_dir: &str,
    progress: impl Fn(Progress) + Sync,
) -> anyhow::Result<()> {
    let install = infinidysk_import::decypharr::prepare(dir, &progress).await?;
    let cfg = db.config().await?;
    let resume = cfg
        .iter()
        .any(|(k, v)| k == DECYPHARR_STATE_KEY && v == "\"started\"");
    let identity = serde_json::to_string(&install.source_id)?;
    if resume {
        anyhow::ensure!(
            cfg.iter()
                .any(|(k, v)| k == DECYPHARR_SOURCE_KEY && v == &identity),
            "Decypharr source changed. Restore the original snapshot to resume or start with a fresh /config"
        );
    }
    let survey = &install.survey;
    let streams = install.config().strm_active();
    if let Some(problem) = survey.direct_mount_problem() {
        anyhow::bail!(problem);
    }
    let old = survey.mount_dir.trim_end_matches('/');
    anyhow::ensure!(
        survey.mount_dir.is_empty()
            || (Path::new(old).is_absolute()
                && !Path::new(old)
                    .components()
                    .any(|c| c == std::path::Component::ParentDir)),
        "Decypharr mount_path must be an absolute directory"
    );
    let mut notes = Vec::new();
    let mut saved = settings(&install, &mut notes);
    if survey.needs_source_mount() {
        let mount = mixed_mount(old, default_cache_dir, &saved.mount.dir).await?;
        if mount != saved.mount.dir {
            notes.push(format!(
                "Saved mount set to {mount} to keep it separate from config and Decypharr"
            ));
            saved.mount.dir = mount;
        }
    }
    // An old mount over the new config folder falls back before overrides apply.
    super::keep_valid(&mut saved, &mut notes, default_cache_dir);
    saved.validate_in(default_cache_dir)?;
    let overrides = config::parse_overrides(vars.iter().cloned())?;
    let effective = config::check_saved_with(&saved, &overrides, default_cache_dir)?;
    if survey.needs_source_mount() {
        config::check_mixed_mount(old, &effective.mount.dir).await?;
    } else if old.is_empty() && !survey.is_export_only() {
        notes.push("Missing Decypharr mount path. Old nzbs links cannot be identified and symlink rollback is unavailable.".into());
    }
    anyhow::ensure!(
        survey.needs_probe == 0 || effective.providers.iter().any(|p| p.enabled),
        "configure an enabled provider for Decypharr article probes and retry"
    );
    // Files name the imported accounts, and other ids would leave them without one.
    let accounts = &effective.debrid.accounts;
    anyhow::ensure!(
        saved
            .debrid
            .accounts
            .iter()
            .all(|a| accounts.iter().any(|e| e.id == a.id)),
        "INFINIDYSK__DEBRID__ACCOUNTS replaces the imported debrid accounts. Remove it and retry"
    );
    if !resume {
        db.write_config(
            &[
                (DECYPHARR_STATE_KEY, "\"started\""),
                (DECYPHARR_SOURCE_KEY, &identity),
            ],
            &[],
        )
        .await?;
    }
    let quotas = Quotas::load(db.clone()).await?;
    quotas.configure(&effective.providers);
    let proxy = crate::app::provider_proxy(&effective.network.provider_proxy)?;
    let client = Client::new(crate::app::providers(
        &effective.providers,
        &proxy,
        &quotas,
        &Arc::new(Bandwidth::new(crate::app::download_limit(&effective))),
    )?);
    let imported = install.apply(db, &client, progress).await;
    drop(client);
    quotas.flush().await;
    let imported = imported?;
    anyhow::ensure!(
        imported.retryable_failures == 0,
        "Decypharr import paused because a provider was unavailable. Check provider settings and download quotas, then retry to resume after {} files",
        imported.files
    );
    let signed = install.install_streams(db).await?;
    if streams {
        notes.push(format!("{signed} signed STRM identities imported. Keep the old URL reachable and configure a public URL. Mount the original export read-only at strm.path and add only a separate writable copy to library folders."));
    }
    let logins = if saved.torrents.clients.is_empty() {
        ""
    } else {
        " and, for torrents, the new torrent client login"
    };
    ConfigStore::save_import(db.clone(), saved, default_cache_dir).await?;
    let mut report = survey.to_string();
    for note in notes {
        let _ = writeln!(report, "  - {note}");
    }
    let _ = writeln!(report, "{imported}");
    let _ = writeln!(
        report,
        "Create a new admin account and check the new WebDAV credentials. Set the new SAB key{logins} in each Arr and configure the library folders before resuming automation. The pending queue is not migrated."
    );
    let running = serde_json::to_string(crate::update::running())?;
    let mut set = vec![
        (DECYPHARR_STATE_KEY, "\"done\"".to_owned()),
        (REPORT_KEY, serde_json::to_string(&report)?),
        (crate::release_notes::VERSION_KEY, running.clone()),
        (crate::release_notes::SINCE_KEY, running),
    ];
    if signed > 0 {
        set.push((
            super::DECYPHARR_STRM_KEY,
            serde_json::to_string(&super::AltmountStrm {
                version: super::ALTMOUNT_STRM_VERSION,
                origin: install
                    .config()
                    .stream_prefix()
                    .ok_or(infinidysk_import::decypharr::Error::Streams)?,
                decypharr_export: Some(super::DecypharrExport {
                    path: install.config().strm.path.clone(),
                    route: install
                        .config()
                        .stream_route()
                        .ok_or(infinidysk_import::decypharr::Error::Streams)?,
                }),
                ..super::AltmountStrm::default()
            })?,
        ));
    }
    if survey.needs_source_mount() {
        set.push((config::DECYPHARR_MIXED_MOUNT, serde_json::to_string(old)?));
    }
    // Without a path an export of signed links left no symlinks to find or to report.
    let no_links = old.is_empty() && survey.is_export_only();
    if !no_links && db.has_legacy_paths().await? {
        set.push((
            DECYPHARR_PATHS_KEY,
            serde_json::to_string(&AltmountPaths {
                mount_dir: old.to_owned(),
                groups: install.config().mount_groups(),
                ..AltmountPaths::default()
            })?,
        ));
    }
    if imported.skipped_count > 0 {
        set.push((crate::maintenance::DEAD_LINKS_REVIEW_KEY, "true".to_owned()));
    }
    let set: Vec<_> = set
        .iter()
        .map(|(key, value)| (*key, value.as_str()))
        .collect();
    db.write_config(&set, &[DECYPHARR_SOURCE_KEY]).await?;
    tracing::info!(
        files = imported.files,
        skipped = imported.skipped_count,
        "imported the Decypharr library"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::upgrade::{IMPORT_FROM_VAR, ImportPlan, import_plan, import_with_progress};
    use infinidysk_db::HealthState;
    use infinidysk_testkit::{LoopbackServer, post};
    use std::collections::HashMap;

    fn fixtures() -> std::path::PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../import/tests/fixtures/decypharr")
    }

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

    #[tokio::test]
    async fn decypharr_mount_over_the_new_config_falls_back_with_a_note() {
        let fixture =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../import/tests/fixtures/decypharr/v25");
        let install = infinidysk_import::decypharr::prepare(&fixture, |_| {})
            .await
            .unwrap();
        let mut notes = Vec::new();
        let mut saved = settings(&install, &mut notes);
        // Nothing stays with Decypharr, so its mount is carried over.
        assert_eq!(saved.mount.dir, install.survey.mount_dir);
        // Another program can mount the path, unless an export of signed links explains why
        // there is no mount.
        let mut unmounted = install;
        unmounted.survey.mount_type = "none".to_owned();
        let taken = settings(&unmounted, &mut Vec::new()).mount.dir;
        assert_eq!(taken, unmounted.survey.mount_dir);
        unmounted.survey.strm_ready = true;
        let default = Settings::default().mount.dir;
        assert_eq!(settings(&unmounted, &mut Vec::new()).mount.dir, default);
        let cache = "/mnt/decypharr/new-config/cache";
        super::super::keep_valid(&mut saved, &mut notes, cache);
        saved.validate_in(cache).unwrap();
        assert_eq!(saved.mount.dir, Settings::default().mount.dir);
        assert!(
            notes
                .iter()
                .any(|n| n.starts_with("mount directory not carried over"))
        );
    }

    #[tokio::test]
    async fn decypharr_saves_the_imported_mount_when_the_default_covers_config() {
        let db = Db::connect("sqlite::memory:").await.unwrap();
        let cache = "/mnt/infinidysk/config/cache";
        assert!(matches!(
            Settings::default().validate_in(cache),
            Err(config::Error::Invalid { path, .. }) if path == "mount.dir"
        ));
        let mut saved = Settings::default();
        saved.mount.dir = "/mnt/decypharr".into();
        saved.validate_in(cache).unwrap();
        let vars = [("INFINIDYSK__MOUNT__DIR".to_owned(), "/mnt/new".to_owned())];
        let overrides = config::parse_overrides(vars).unwrap();
        let effective = config::check_saved_with(&saved, &overrides, cache).unwrap();
        assert_eq!(effective.mount.dir, "/mnt/new");

        ConfigStore::save_import(db.clone(), saved, cache)
            .await
            .unwrap();
        let store = ConfigStore::load_in(db, std::iter::empty(), cache.into())
            .await
            .unwrap();
        assert_eq!(store.settings().mount.dir, "/mnt/decypharr");
    }

    #[tokio::test]
    async fn mixed_mount_keeps_a_safe_default_and_skips_a_reserved_fallback() {
        let default = Settings::default().mount.dir;
        let saved = mixed_mount("/mnt/decypharr", "/config/cache", &default)
            .await
            .unwrap();
        assert_eq!(saved, default);

        let saved = mixed_mount(
            "/mnt/infinidysk-usenet",
            "/mnt/infinidysk/config/cache",
            &default,
        )
        .await
        .unwrap();
        assert_eq!(saved, "/media/infinidysk-usenet");

        // Config under /mnt and the old mount at /media rule out both folders.
        let saved = mixed_mount("/media", "/mnt/cache", &default).await.unwrap();
        assert_eq!(saved, "/infinidysk-usenet");
    }

    #[tokio::test]
    async fn mixed_mount_skips_a_default_that_is_a_dangling_link() {
        let dir = std::env::temp_dir().join(Uuid::new_v4().to_string());
        std::fs::create_dir_all(&dir).unwrap();
        let dangling = dir.join("mount");
        std::os::unix::fs::symlink(dir.join("missing"), &dangling).unwrap();
        let saved = mixed_mount(
            "/mnt/decypharr",
            "/config/cache",
            &dangling.display().to_string(),
        )
        .await
        .unwrap();
        assert_eq!(saved, "/mnt/infinidysk-usenet");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn decypharr_startup_activates_signed_streams_only_for_imported_files() {
        let db = Db::connect("sqlite::memory:").await.unwrap();
        let dir = std::env::temp_dir().join(Uuid::new_v4().to_string());
        let source = dir.join("source");
        let config = dir.join("config");
        let fixture =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../import/tests/fixtures/decypharr/v272");
        for folder in [&config, &source.join("db"), &source.join("usenet/meta")] {
            std::fs::create_dir_all(folder).unwrap();
        }
        for file in ["db/entries.db", "db/items.db", "usenet/meta/nzo-2.meta"] {
            std::fs::copy(fixture.join(file), source.join(file)).unwrap();
        }
        let mut input: serde_json::Value =
            serde_json::from_slice(&std::fs::read(fixture.join("config.json")).unwrap()).unwrap();
        input["app_url"] = "https://old/media".into();
        input["url_base"] = "/dp+usenet/".into();
        input["strm"] =
            serde_json::json!({"enabled":true, "path":"/export", "secret":"sample-key"});
        std::fs::write(
            source.join("config.json"),
            serde_json::to_vec(&input).unwrap(),
        )
        .unwrap();
        let vars = [(
            IMPORT_FROM_VAR.to_owned(),
            format!("decypharr:{}", source.display()),
        )];
        import_with_progress(&db, &config, &vars, "/config/cache", |_| {})
            .await
            .unwrap();
        let cfg: HashMap<_, _> = db.config().await.unwrap().into_iter().collect();
        assert!(cfg.contains_key(super::super::DECYPHARR_STRM_KEY));
        let rows = db.decypharr_streams().await.unwrap();
        assert_eq!(rows.len(), 1);
        let (access, saver) = super::super::altmount_strm(&db).await.unwrap();
        let signing = infinidysk_import::decypharr::rollback_config(&source).unwrap();
        let sig = signing.stream_signature(&rows[0].0).unwrap();
        assert!(
            !cfg.values()
                .any(|value| value.contains("sample-key") || value.contains(&sig))
        );
        let url = format!("http://old/dp+usenet/stream/{}/1?s={sig}", rows[0].0);
        let streams = access.decypharr.unwrap();
        assert_eq!(streams.match_url(&url), Some(rows[0].2));
        assert_eq!(
            streams.match_url(&url.replace("old/", "old/media/")),
            Some(rows[0].2)
        );
        saver.finish(std::time::Duration::from_secs(2)).await;
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn a_debrid_library_starts_once_and_leaves_what_it_cannot_take_on_the_old_mount() {
        for (version, files) in [("debrid-v25", 10), ("debrid-v272", 12)] {
            let db = Db::connect("sqlite::memory:").await.unwrap();
            let config = std::env::temp_dir().join(Uuid::new_v4().to_string());
            std::fs::create_dir_all(&config).unwrap();
            let source = fixtures().join(version).display().to_string();
            let vars = [(IMPORT_FROM_VAR.to_owned(), format!("decypharr:{source}"))];
            let accounts = r#"[{"name": "a", "service": "torbox", "token": "placeholder"}]"#;
            let hidden = [
                vars[0].clone(),
                (
                    "INFINIDYSK__DEBRID__ACCOUNTS".to_owned(),
                    accounts.to_owned(),
                ),
            ];
            let error = import_with_progress(&db, &config, &hidden, "/config/cache", |_| {}).await;
            let error = error.unwrap_err().to_string();
            assert!(
                error.contains("replaces the imported debrid accounts"),
                "{error}"
            );
            assert!(db.is_fresh().await.unwrap());
            // The only Usenet file needs no provider, so the import is all offline.
            let import = import_with_progress(&db, &config, &vars, "/config/cache", |_| {}).await;
            // Decypharr had no file ids before 2.6, so nothing is signed there.
            import.unwrap();

            let cfg: HashMap<_, _> = db.config().await.unwrap().into_iter().collect();
            assert_eq!(cfg[DECYPHARR_STATE_KEY], "\"done\"");
            assert_eq!(
                cfg.contains_key(super::super::DECYPHARR_STRM_KEY),
                files == 12
            );
            let paths: AltmountPaths = serde_json::from_str(&cfg[DECYPHARR_PATHS_KEY]).unwrap();
            assert_eq!(paths.mount_dir, "/mnt/decypharr");
            // Decypharr still serves the files of the other service, so its mount stays.
            assert!(cfg.contains_key(config::DECYPHARR_MIXED_MOUNT), "{version}");
            assert_eq!(cfg[crate::maintenance::DEAD_LINKS_REVIEW_KEY], "true");
            let store =
                ConfigStore::load_in(db.clone(), std::iter::empty(), "/config/cache".into())
                    .await
                    .unwrap();
            let settings = store.settings();
            assert_ne!(settings.mount.dir, "/mnt/decypharr");
            let names = settings.debrid.accounts.iter().map(|a| a.name.as_str());
            assert_eq!(names.collect::<Vec<_>>(), ["realdebrid", "tb-main"]);
            assert_eq!(
                settings.debrid.accounts[1].token.0,
                "placeholder-torbox-key"
            );
            let clients = &settings.torrents.clients;
            let names = clients.iter().map(|c| c.username.as_str());
            assert_eq!(names.collect::<Vec<_>>(), ["tv-1", "movies-1"]);
            // The old settings allowed downloads for the second one.
            assert!(clients.iter().all(|c| c.downloads.is_none()));
            assert_eq!(clients[1].account, Some(settings.debrid.accounts[0].id));

            let report: String = serde_json::from_str(&cfg[REPORT_KEY]).unwrap();
            for text in [
                "debrid service is not supported",
                "debrid jobs that are marked bad are imported too",
                "New torrent client logins: tv-1, movies-1.",
                "the new torrent client login in each Arr",
            ] {
                assert!(report.contains(text), "{text}: {report}");
            }
            assert_eq!(report.matches("1 marked bad").count(), 1, "{report}");
            for secret in [
                "realdebrid-key",
                "torbox-key",
                "strm-secret",
                "link-",
                "passkey",
            ] {
                assert!(
                    !report.contains(&format!("placeholder-{secret}")),
                    "{secret}"
                );
            }
            // One file has a second name.
            let entries = db.legacy_path_entries().await.unwrap();
            assert_eq!(entries.len(), files + 1, "{version}");
            assert_eq!(
                import_plan(&db, &config, &vars).await.unwrap(),
                ImportPlan::None
            );
            import_with_progress(&db, &config, &vars, "/config/cache", |_| {})
                .await
                .unwrap();
            assert_eq!(db.legacy_path_entries().await.unwrap(), entries);
            std::fs::remove_dir_all(config).unwrap();
        }
    }

    #[tokio::test]
    async fn an_install_without_a_mount_imports_and_older_settings_still_name_one() {
        let fixture = fixtures().join("debrid-v25");
        let config = std::fs::read(fixture.join("config.json")).unwrap();
        let config: serde_json::Value = serde_json::from_slice(&config).unwrap();
        let default = Settings::default().mount.dir;
        // Some files stay with Decypharr in each case. It saves the path `.` when it has none.
        for (mount, folder, known, stays) in [
            (serde_json::json!({"mount_path": "."}), "", "", false),
            (
                serde_json::json!({"type": "none", "mount_path": "/mnt/old"}),
                "",
                "/mnt/old",
                false,
            ),
            (serde_json::json!({}), "/mnt/old/__all__/", "/mnt/old", true),
        ] {
            let dir = std::env::temp_dir().join(Uuid::new_v4().to_string());
            let source = dir.join("source");
            copy_dir(&fixture, &source);
            std::fs::create_dir(dir.join("config")).unwrap();
            let mut config = config.clone();
            config["mount"] = mount;
            config["debrids"][0]["folder"] = folder.into();
            std::fs::write(source.join("config.json"), config.to_string()).unwrap();

            let db = Db::connect("sqlite::memory:").await.unwrap();
            let from = format!("decypharr:{}", source.display());
            let vars = [(IMPORT_FROM_VAR.to_owned(), from)];
            import_with_progress(&db, &dir.join("config"), &vars, "/config/cache", |_| {})
                .await
                .unwrap();
            let cfg: HashMap<_, _> = db.config().await.unwrap().into_iter().collect();
            assert_eq!(
                cfg.contains_key(config::DECYPHARR_MIXED_MOUNT),
                stays,
                "{known}"
            );
            let report: String = serde_json::from_str(&cfg[REPORT_KEY]).unwrap();
            for advice in [
                "Missing Decypharr mount path",
                "set an absolute Decypharr mount path",
            ] {
                assert!(!report.contains(advice), "{report}");
            }
            // Its export of signed links explains why there is no path.
            assert_eq!(cfg.contains_key(DECYPHARR_PATHS_KEY), !known.is_empty());
            if let Some(paths) = cfg.get(DECYPHARR_PATHS_KEY) {
                let paths: AltmountPaths = serde_json::from_str(paths).unwrap();
                assert_eq!(paths.mount_dir, known);
                assert_eq!(
                    paths.groups,
                    ["__bad__", "alldebrid", "realdebrid", "tb-main", "torrents"]
                );
            }
            let store = ConfigStore::load_in(db, std::iter::empty(), "/config/cache".into())
                .await
                .unwrap();
            assert_eq!(store.settings().mount.dir, default);
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[tokio::test]
    async fn migration_retries_a_miss_after_the_other_provider_regains_quota() {
        let db = Db::connect("sqlite::memory:").await.unwrap();
        let fixture =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../import/tests/fixtures/decypharr/v272");
        let empty = LoopbackServer::start([]).await.unwrap();
        let full = LoopbackServer::start(post("plain", "1.bin", &vec![5; 20440], 4096))
            .await
            .unwrap();
        let id = Uuid::now_v7();
        let providers = serde_json::json!([
            {"id":Uuid::now_v7(),"name":"primary","hostname":"127.0.0.1",
             "port":empty.addr().port(),"tls":false,"priority":0},
            {"id":id,"name":"backup","hostname":"127.0.0.1",
             "port":full.addr().port(),"tls":false,"priority":1,
             "quota":{"gb":1,"period":"block"}}
        ]);
        let vars = [("INFINIDYSK__PROVIDERS".to_owned(), providers.to_string())];
        let quotas = Quotas::load(db.clone()).await.unwrap();
        quotas.configure(&serde_json::from_value::<Vec<config::Provider>>(providers).unwrap());
        quotas.seed(&[(id, 1_000_000_000)]).await;
        // Tokio's task instrumentation pushes this future over Clippy's size limit.
        let run = || Box::pin(import(&db, &fixture, &vars, "/config/cache", |_| {}));
        let error = run().await.unwrap_err();
        assert!(
            error.to_string().contains("provider was unavailable"),
            "{error}"
        );
        assert!(empty.body_commands() > 0);
        assert_eq!(full.body_commands(), 0);
        let state = || async {
            db.config()
                .await
                .unwrap()
                .into_iter()
                .collect::<HashMap<_, _>>()
        };
        assert_eq!(state().await[DECYPHARR_STATE_KEY], "\"started\"");
        let path = "__all__/100/1.mkv";
        assert!(db.legacy_path(path).await.unwrap().is_none());

        Quotas::load(db.clone())
            .await
            .unwrap()
            .seed(&[(id, 0)])
            .await;
        run().await.unwrap();
        assert!(full.body_commands() > 0);
        assert!(db.legacy_path(path).await.unwrap().is_some());
        assert_eq!(state().await[DECYPHARR_STATE_KEY], "\"done\"");
    }

    #[tokio::test]
    async fn decypharr_startup_resumes_only_the_same_source_and_keeps_mixed_mounts_separate() {
        let db = Db::connect("sqlite::memory:").await.unwrap();
        let config = std::env::temp_dir().join(Uuid::new_v4().to_string());
        std::fs::create_dir_all(&config).unwrap();
        // The default saved mount would hide config. The runtime override is temporary.
        let cache = "/mnt/infinidysk/config/cache".to_owned();
        // An account that only Decypharr supports makes the library a mixed one.
        for version in ["v25", "v272"] {
            let copy = config.join(version);
            copy_dir(&fixtures().join(version), &copy);
            let file = copy.join("config.json");
            let mut settings: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
            let other = serde_json::json!({"name": "alldebrid", "api_key": "placeholder-other"});
            settings["debrids"].as_array_mut().unwrap().push(other);
            std::fs::write(file, settings.to_string()).unwrap();
        }
        let source = |version: &str| format!("decypharr:{}", config.join(version).display());
        let server = LoopbackServer::start(post("plain", "1.bin", &vec![5; 20440], 4096))
            .await
            .unwrap();
        let providers = serde_json::json!([{
            "id":Uuid::now_v7(),"name":"test","hostname":"127.0.0.1","port":server.addr().port(),
            "tls":false,"username":"test","password":"test","max_connections":2,"pipeline_depth":1,"priority":0,"enabled":true
        }]).to_string();
        let mut vars = vec![
            (IMPORT_FROM_VAR.to_owned(), source("v272")),
            ("INFINIDYSK__PROVIDERS".to_owned(), providers),
            (
                "INFINIDYSK__MOUNT__DIR".to_owned(),
                "/mnt/decypharr".to_owned(),
            ),
        ];
        let err = import_with_progress(&db, &config, &vars, &cache, |_| {})
            .await
            .unwrap_err();
        assert!(err.to_string().contains("separate mount paths"), "{err}");
        assert!(db.is_fresh().await.unwrap());
        vars[2].1 = "/mnt/new".to_owned();
        server.refuse_logins(Some("481 unavailable"));
        let err = import_with_progress(&db, &config, &vars, &cache, |_| {})
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("provider was unavailable"),
            "{err}"
        );
        assert!(matches!(
            import_plan(&db, &config, &[]).await.unwrap(),
            ImportPlan::ResumeBlocked(_)
        ));
        vars[0].1 = source("v25");
        let err = import_with_progress(&db, &config, &vars, &cache, |_| {})
            .await
            .unwrap_err();
        assert!(err.to_string().contains("source changed"), "{err}");
        vars[0].1 = source("v272");
        let archive = db
            .legacy_path("__all__/101/sub\\2.mkv")
            .await
            .unwrap()
            .unwrap();
        server.refuse_logins(None);
        import_with_progress(&db, &config, &vars, &cache, |_| {})
            .await
            .unwrap();
        assert_eq!(
            import_plan(&db, &config, &vars).await.unwrap(),
            ImportPlan::None
        );
        let cfg: HashMap<_, _> = db.config().await.unwrap().into_iter().collect();
        assert_eq!(cfg[DECYPHARR_STATE_KEY], "\"done\"");
        assert!(!cfg.contains_key(DECYPHARR_SOURCE_KEY));
        assert!(cfg.contains_key(DECYPHARR_PATHS_KEY));
        assert_eq!(cfg[crate::maintenance::DEAD_LINKS_REVIEW_KEY], "true");
        assert!(!cfg[REPORT_KEY].contains("placeholder-"));
        let overlap = [(
            "INFINIDYSK__MOUNT__DIR".to_owned(),
            "/mnt/decypharr/nested".to_owned(),
        )];
        assert!(matches!(
            ConfigStore::load_in(db.clone(), overlap, cache.clone()).await,
            Err(config::Error::Invalid { path, .. }) if path == "mount.dir"
        ));
        let mut store = ConfigStore::load_in(db.clone(), std::iter::empty(), cache)
            .await
            .unwrap();
        let saved = store.settings();
        assert_eq!(saved.mount.dir, "/mnt/infinidysk-usenet");
        assert_eq!(saved.arr_instances.len(), 1);
        assert_eq!(saved.providers.len(), 2);
        assert_eq!(saved.providers[0].priority, 0);
        assert_eq!(saved.providers[1].priority, 1);
        assert_eq!(saved.health.unowned_action, UnownedAction::ActionNeeded);
        assert!(!saved.sab.api_key.0.is_empty() && !saved.webdav.password.0.is_empty());
        assert!(
            db.legacy_path("__all__/105/shared.mkv")
                .await
                .unwrap()
                .is_none()
        );
        let id = db.legacy_path("__all__/100/1.mkv").await.unwrap().unwrap();
        let (item, status) = db.health(id).await.unwrap().unwrap();
        assert_eq!(status.state, HealthState::Unchecked);
        assert!(item.nzb_blob.is_none() && item.meta_blob.is_some());
        assert_eq!(item.size, Some(20440));
        assert_eq!(
            db.legacy_path("__all__/101/sub\\2.mkv").await.unwrap(),
            Some(archive)
        );
        let mut changed = saved.clone();
        changed.mount.dir = "/mnt".into();
        assert!(matches!(
            store.save(changed).await,
            Err(config::Error::Invalid { path, .. }) if path == "mount.dir"
        ));
        std::fs::remove_dir_all(config).unwrap();
    }
}
