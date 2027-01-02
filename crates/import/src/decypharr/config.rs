//! The subset of Decypharr's `config.json` the importer reads.
//!
//! Credential-bearing structs intentionally omit `Debug` so provider passwords, Arr API
//! keys, debrid keys, and STRM secrets are never logged.

use std::path::Path;

use infinidysk_nntp::catalog;
use serde::Deserialize;
use uuid::Uuid;

use crate::model::{ArrInstance, ArrKind, Provider, ProviderKind};

/// Decypharr's defaults applied by `internal/config/usenet.go:updateUsenetProvider`.
const DEFAULT_NNTP_PORT: i64 = 119;
const DEFAULT_MAX_CONNECTIONS: i64 = 20;

/// Names at the root of our own mount. A folder of Decypharr's with one of them cannot be
/// told apart from ours.
pub const OWN_NAMES: [&str; 4] = ["content", "completed-symlinks", ".ids", "README"];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FolderNaming {
    #[default]
    Filename,
    Original,
    FilenameNoExt,
    OriginalNoExt,
    InfoHash,
}

impl FolderNaming {
    #[must_use]
    pub fn parse(raw: &str) -> Self {
        match raw.trim() {
            "original" => Self::Original,
            "filename_no_ext" => Self::FilenameNoExt,
            "original_no_ext" => Self::OriginalNoExt,
            "infohash" => Self::InfoHash,
            _ => Self::Filename,
        }
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Filename => "filename",
            Self::Original => "original",
            Self::FilenameNoExt => "filename_no_ext",
            Self::OriginalNoExt => "original_no_ext",
            Self::InfoHash => "infohash",
        }
    }

    /// Computes Decypharr's folder name (`pkg/storage/types.go:GetTorrentFolder`).
    #[must_use]
    pub fn folder_for(self, name: &str, original_filename: &str, info_hash: &str) -> String {
        match self {
            Self::Filename => clean_folder(name),
            Self::Original => clean_folder(original_filename),
            Self::FilenameNoExt => clean_folder(remove_extension(name)),
            Self::OriginalNoExt => clean_folder(remove_extension(original_filename)),
            Self::InfoHash => info_hash.to_owned(),
        }
    }
}

/// Decypharr's `internal/utils/regex.go:videoExtensions`.
const VIDEO_EXTENSIONS: &[&str] = &[
    "webm", "m4v", "3gp", "nsv", "ty", "rm", "rmvb", "ifo", "mov", "qt", "divx", "xvid", "bivx",
    "nrg", "pva", "wmv", "asf", "asx", "ogm", "ogv", "m2v", "avi", "bin", "dat", "dvr-ms", "mpg",
    "mpeg", "mp4", "avc", "vp3", "svq3", "nuv", "viv", "dv", "fli", "flv", "wpl", "vob", "mkv",
    "mk3d", "ts", "wtv", "m2ts",
];

/// The rest of the media extensions that its `RemoveExtension` strips.
const OTHER_MEDIA_EXTENSIONS: &[&str] = &[
    "strm", "m3u", "mp2", "mp3", "m4a", "m4b", "m4p", "ogg", "oga", "opus", "wma", "wav", "wv",
    "flac", "ape", "aif", "aiff", "aifc",
];

/// Mirrors Decypharr's `utils.RemoveExtension`: strips the final `.ext` only when `ext`
/// is a recognized media extension and the remaining stem is non-empty and not `"."`.
fn remove_extension(value: &str) -> &str {
    let base_start = value.rfind('/').map_or(0, |i| i + 1);
    let tail = &value[base_start..];
    let Some(dot) = tail.rfind('.') else {
        return value;
    };
    let ext = &tail[dot + 1..];
    if VIDEO_EXTENSIONS
        .iter()
        .chain(OTHER_MEDIA_EXTENSIONS)
        .any(|known| ext.eq_ignore_ascii_case(known))
    {
        let stripped = &value[..base_start + dot];
        if !stripped.is_empty() && stripped != "." {
            return stripped;
        }
    }
    value
}

/// Mirrors Go's `path.Clean` for folder names stored in `Entry.Name`.
fn clean_folder(value: &str) -> String {
    let trimmed = value.trim_matches('/');
    if trimmed.is_empty() {
        return ".".to_owned();
    }
    let mut parts = Vec::new();
    for seg in trimmed.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    if parts.is_empty() {
        ".".to_owned()
    } else {
        parts.join("/")
    }
}

/// No `Debug`: contains credential-bearing nested structs.
#[derive(Default, Deserialize)]
#[serde(default)]
pub struct Config {
    pub url_base: String,
    pub app_url: String,
    pub folder_naming: String,
    pub default_download_action: String,
    pub download_folder: String,
    pub categories: Vec<String>,
    pub debrids: Vec<Debrid>,
    pub arrs: Vec<Arr>,
    pub usenet: Usenet,
    pub mount: Mount,
    /// Deprecated top-level rclone block kept for older configs.
    pub rclone: Rclone,
    pub strm: Strm,
    /// Filtered views, each a folder at the top of the mount.
    pub virtual_folders: Vec<VirtualFolder>,
    /// Their form in older settings, by name.
    pub custom_folders: serde_json::Map<String, serde_json::Value>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct VirtualFolder {
    pub name: String,
}

/// No `Debug`: holds the account's token.
#[derive(Default, Deserialize)]
#[serde(default)]
pub struct Debrid {
    /// The service; Decypharr falls back to `name`.
    pub provider: String,
    /// What entries call the account.
    pub name: String,
    pub(super) api_key: String,
    /// More tokens, only for delivery links. Decypharr adds `api_key` itself.
    pub(super) download_api_keys: Vec<String>,
    pub proxy: String,
    /// Deprecated `<mount>/<name>/__all__`, the mount path of older settings.
    pub folder: String,
    /// Deprecated per-debrid folder naming fallback.
    pub folder_naming: String,
}

/// No `Debug`: holds the Arr API token.
#[derive(Default, Deserialize)]
#[serde(default)]
pub struct Arr {
    pub name: String,
    pub host: String,
    pub token: String,
    pub source: String,
    /// Debrid only: the account its torrents went to.
    pub selected_debrid: String,
    /// Debrid only: whether that account could download for it.
    pub download_uncached: Option<bool>,
}

/// No `Debug`: holds provider passwords.
#[derive(Default, Deserialize)]
#[serde(default)]
pub struct Usenet {
    pub providers: Vec<UsenetProvider>,
}

/// No `Debug`: holds the provider password.
#[derive(Default, Deserialize)]
#[serde(default)]
pub struct UsenetProvider {
    pub host: String,
    pub port: i64,
    pub username: String,
    pub password: String,
    pub backbone: String,
    pub max_connections: i64,
    pub ssl: bool,
    pub priority: i64,
    pub backup: bool,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Mount {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(rename = "mount_path")]
    pub path: String,
    pub rclone: Rclone,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Rclone {
    pub enabled: bool,
    pub mount_path: String,
}

/// No `Debug`: contains the source signing secret.
#[derive(Default, Deserialize)]
#[serde(default)]
pub struct Strm {
    pub(super) secret: String,
    pub enabled: bool,
    pub path: String,
    pub delivery_mode: String,
    pub keep_media_extension: bool,
}

/// Summary of configured NNTP providers matched against infinidysk's managed catalog.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProviderCatalogSummary {
    pub total: u64,
    pub primaries: u64,
    pub backups: u64,
    pub catalog_matched: u64,
    pub custom_with_catalog_backbone: u64,
    pub custom_without_backbone: u64,
    pub unmatched_backbones: u64,
    pub incomplete_credentials: u64,
}

/// Summary of offline Arr profile inference from `config.json`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ArrSummary {
    pub matched: u64,
    pub prowlarr_skipped: u64,
    pub readarr_skipped: u64,
    pub unknown_profile: u64,
    pub incomplete: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum InferredArr {
    Supported(ArrKind),
    Prowlarr,
    Readarr,
    Unknown,
}

fn infer_arr_type(host: &str, name: &str) -> InferredArr {
    const PATTERNS: [(&str, InferredArr); 8] = [
        ("prowlarr", InferredArr::Prowlarr),
        ("readarr", InferredArr::Readarr),
        ("sonarr", InferredArr::Supported(ArrKind::Sonarr)),
        ("radarr", InferredArr::Supported(ArrKind::Radarr)),
        ("lidarr", InferredArr::Supported(ArrKind::Lidarr)),
        ("whisparr", InferredArr::Supported(ArrKind::Whisparr)),
        ("sportarr", InferredArr::Supported(ArrKind::Sportarr)),
        ("chaptarr", InferredArr::Supported(ArrKind::Chaptarr)),
    ];
    let name_lower = name.to_ascii_lowercase();
    let host_lower = host.to_ascii_lowercase();
    let mut matched: Option<InferredArr> = None;
    for (needle, kind) in PATTERNS {
        if name_lower.contains(needle) || host_lower.contains(needle) {
            match matched {
                None => matched = Some(kind),
                Some(prev) if prev == kind => {}
                Some(_) => return InferredArr::Unknown,
            }
        }
    }
    matched.unwrap_or(InferredArr::Unknown)
}

impl Config {
    /// Parses `config.json`. Never quotes `serde_json` excerpts because `config.json`
    /// contains provider passwords, Arr API keys, and debrid tokens.
    pub fn parse(json: &str) -> Result<Self, super::Error> {
        serde_json::from_str(json).map_err(|_| super::Error::Config)
    }

    /// The mount path Decypharr served: `mount.mount_path`, else as in older settings the
    /// folder above the first account's `folder`, else `mount.rclone.mount_path` and the
    /// deprecated top-level `rclone.mount_path`.
    #[must_use]
    pub fn mount_dir(&self) -> &str {
        // Decypharr saves `.` when it has accounts but neither a mount nor such a folder.
        let set = |path| non_empty(path).filter(|path| *path != ".");
        let above = || {
            let folder = Path::new(non_empty(&self.debrids.first()?.folder)?);
            folder.parent().filter(|dir| dir.is_absolute())?.to_str()
        };
        set(&self.mount.path)
            .or_else(above)
            .or_else(|| set(&self.mount.rclone.mount_path))
            .or_else(|| set(&self.rclone.mount_path))
            .unwrap_or("")
    }

    /// The folders at the top of Decypharr's mount that showed entries again, by the same
    /// names as `__all__`, without those that have one of [`OWN_NAMES`]. `nzbs` is not among
    /// them either: it is a folder of our own. None while Decypharr keeps its downloads below
    /// the same path: there a folder of that name can be a category with local copies.
    #[must_use]
    pub fn mount_groups(&self) -> Vec<String> {
        let mount = self.mount_dir();
        if !mount.is_empty() && Path::new(&self.download_folder).starts_with(mount) {
            return Vec::new();
        }
        let mut groups: Vec<String> = ["torrents", "__bad__"]
            .into_iter()
            .chain(self.named_groups())
            .filter(|name| super::is_safe_component(name) && !matches!(*name, "__all__" | "nzbs"))
            .filter(|name| !OWN_NAMES.contains(name))
            .map(str::to_owned)
            .collect();
        groups.sort();
        groups.dedup();
        groups
    }

    /// Whether an account or a filtered view has one of [`OWN_NAMES`].
    #[must_use]
    pub fn has_own_names(&self) -> bool {
        self.named_groups().any(|name| OWN_NAMES.contains(&name))
    }

    /// The accounts and filtered views, whose names a person chose.
    fn named_groups(&self) -> impl Iterator<Item = &str> {
        let accounts = self.debrids.iter().map(|d| d.name.as_str());
        let views = self.virtual_folders.iter().map(|f| f.name.trim());
        let old_views = self.custom_folders.keys().map(|name| name.trim());
        accounts.chain(views).chain(old_views)
    }

    /// Effective `folder_naming`, honoring Decypharr's fallback to `debrids[0].folder_naming`.
    #[must_use]
    pub fn folder_naming(&self) -> FolderNaming {
        let raw = non_empty(&self.folder_naming)
            .or_else(|| {
                self.debrids
                    .first()
                    .and_then(|d| non_empty(&d.folder_naming))
            })
            .unwrap_or("filename");
        FolderNaming::parse(raw)
    }

    /// Effective default download action (`symlink` when empty, matching `downloader.go`).
    #[must_use]
    pub fn default_download_action(&self) -> &str {
        non_empty(&self.default_download_action).unwrap_or("symlink")
    }

    /// Non-empty custom `url_base` trimmed of leading/trailing `/`.
    #[must_use]
    pub fn custom_url_base(&self) -> Option<&str> {
        custom_url_base_of(&self.url_base)
    }

    /// Whether Decypharr's `.strm` export is active (`strm.enabled && strm.path != ""`).
    #[must_use]
    pub fn strm_active(&self) -> bool {
        self.strm.enabled && non_empty(&self.strm.path).is_some()
    }

    /// Whether that export names a file. It takes every video with an id, also from an entry
    /// that was downloaded to the local disk.
    pub(super) fn exports(&self, name: &str, file_id: &str) -> bool {
        let video = |ext: &str| VIDEO_EXTENSIONS.iter().any(|v| ext.eq_ignore_ascii_case(v));
        let named = name.rsplit_once('.').is_some_and(|(_, ext)| video(ext));
        named && !file_id.is_empty() && self.strm_active()
    }

    /// Maps configured Usenet providers into the neutral [`Provider`] model, applying
    /// Decypharr's `updateUsenetProvider` defaults (`port`, `max_connections`, `priority`,
    /// and auto-TLS on ports `443` and `563`).
    #[must_use]
    pub fn model_providers(&self) -> Vec<Provider> {
        self.usenet
            .providers
            .iter()
            .enumerate()
            .map(|(index, p)| {
                let port = if p.port <= 0 {
                    DEFAULT_NNTP_PORT
                } else {
                    p.port
                };
                let max_connections = if p.max_connections <= 0 {
                    DEFAULT_MAX_CONNECTIONS
                } else {
                    p.max_connections
                };
                let priority = if p.priority == 0 {
                    i64::try_from(index + 1).unwrap_or(i64::MAX)
                } else {
                    p.priority
                };
                let use_ssl = p.ssl || port == 563 || port == 443;
                let kind = if p.backup {
                    ProviderKind::Backup
                } else {
                    ProviderKind::Pooled
                };
                Provider {
                    provider_id: Uuid::nil(),
                    kind,
                    host: p.host.trim().to_owned(),
                    port,
                    use_ssl,
                    skip_tls_verification: false,
                    user: p.username.clone(),
                    pass: p.password.clone(),
                    max_connections,
                    priority,
                    pipelining_depth: None,
                    nickname: None,
                    storage_group: p.backbone.trim().to_owned(),
                    byte_limit: None,
                    quota_used: 0,
                    quota_period_hours: None,
                    proxy_url: None,
                    retention_days: None,
                }
            })
            .collect()
    }

    /// Classifies configured NNTP providers against `infinidysk-nntp`'s managed catalog.
    #[must_use]
    pub fn provider_catalog_summary(&self) -> ProviderCatalogSummary {
        let mut summary = ProviderCatalogSummary::default();
        for p in self.model_providers() {
            summary.total += 1;
            if p.kind == ProviderKind::Backup {
                summary.backups += 1;
            } else {
                summary.primaries += 1;
            }
            if p.host.is_empty() || p.user.is_empty() || p.pass.is_empty() {
                summary.incomplete_credentials += 1;
            }
            let port_u16 = u16::try_from(p.port).ok();
            let catalog_hit = catalog::PROFILES
                .iter()
                .find_map(|profile| profile.server(&p.host));
            match catalog_hit {
                Some(server) if Some(server.port) == port_u16 => {
                    summary.catalog_matched += 1;
                }
                Some(_) => {
                    summary.custom_with_catalog_backbone += 1;
                }
                None => {
                    let bb = p.storage_group.trim();
                    if bb.is_empty() {
                        summary.custom_without_backbone += 1;
                    } else if catalog::BACKBONES
                        .iter()
                        .any(|b| b.id.eq_ignore_ascii_case(bb) || b.name.eq_ignore_ascii_case(bb))
                    {
                        summary.custom_with_catalog_backbone += 1;
                    } else {
                        summary.unmatched_backbones += 1;
                    }
                }
            }
        }
        summary
    }

    /// Infers supported Arr instances from `config.json` without contacting any Arr.
    #[must_use]
    pub fn infer_arrs(&self) -> (Vec<(ArrKind, ArrInstance)>, ArrSummary) {
        let mut out = Vec::new();
        let mut summary = ArrSummary::default();
        for a in &self.arrs {
            let host = a.host.trim();
            if !has_valid_http_host(host) || a.token.trim().is_empty() {
                summary.incomplete += 1;
                continue;
            }
            match infer_arr_type(host, &a.name) {
                InferredArr::Supported(kind) => {
                    summary.matched += 1;
                    out.push((
                        kind,
                        ArrInstance {
                            name: non_empty(&a.name).map(str::to_owned),
                            host: host.to_owned(),
                            api_key: a.token.clone(),
                            enabled: true,
                        },
                    ));
                }
                InferredArr::Prowlarr => summary.prowlarr_skipped += 1,
                InferredArr::Readarr => summary.readarr_skipped += 1,
                InferredArr::Unknown => summary.unknown_profile += 1,
            }
        }
        (out, summary)
    }
}

pub(super) fn non_empty(s: &str) -> Option<&str> {
    let s = s.trim();
    (!s.is_empty()).then_some(s)
}

pub(super) fn custom_url_base_of(url_base: &str) -> Option<&str> {
    let trimmed = url_base.trim().trim_matches('/');
    (!trimmed.is_empty()).then_some(trimmed)
}

/// Checks that `url` is an `http://` or `https://` URL with a non-empty host component.
fn has_valid_http_host(url: &str) -> bool {
    // URL parsing recovers malformed input like "https:///api" and a trailing colon.
    // Require an explicit authority before letting the parser check the host and port.
    let Some((scheme, rest)) = url.split_once("://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if !(scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https"))
        || authority.is_empty()
        || authority.ends_with(':')
        || authority.contains('\\')
        || authority.bytes().any(|b| b.is_ascii_whitespace())
    {
        return false;
    }
    url::Url::parse(url).is_ok_and(|parsed| parsed.has_host())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_defaults_apply_port_connections_priority_and_auto_tls() {
        let cfg = Config::parse(
            r#"{
                "usenet": {
                    "providers": [
                        {"host": "news.example.com", "port": 563, "username": "u", "password": "p"},
                        {"host": "news2.example.com", "username": "u2", "password": "p2", "backup": true}
                    ]
                }
            }"#,
        )
        .unwrap();
        let providers = cfg.model_providers();
        assert_eq!(providers.len(), 2);
        assert_eq!(providers[0].port, 563);
        assert!(providers[0].use_ssl);
        assert_eq!(providers[0].max_connections, 20);
        assert_eq!(providers[0].priority, 1);
        assert_eq!(providers[0].kind, ProviderKind::Pooled);

        assert_eq!(providers[1].port, 119);
        assert!(!providers[1].use_ssl);
        assert_eq!(providers[1].priority, 2);
        assert_eq!(providers[1].kind, ProviderKind::Backup);
    }

    #[test]
    fn legacy_fallbacks_and_arr_inference_work_offline() {
        let cfg = Config::parse(
            r#"{
                "url_base": "/decypharr/",
                "rclone": {"mount_path": "/mnt/old"},
                "debrids": [{"name": "d1", "folder_naming": "filename_no_ext"}],
                "arrs": [
                    {"name": "tv", "host": "http://sonarr:8989", "token": "k1"},
                    {"name": "Prowlarr", "host": "http://prowlarr:9696", "token": "k2"},
                    {"name": "Books", "host": "http://readarr:8787", "token": "k3"},
                    {"name": "Custom", "host": "http://10.0.0.5:9000", "token": "k4"},
                    {"name": "sonarr-proxy", "host": "http://radarr:7878", "token": "k5"},
                    {"name": "Sonarr", "host": "http://", "token": "k6"},
                    {"name": "Radarr", "host": "https:///api", "token": "k7"},
                    {"name": "Auto", "host": "", "token": "", "source": "auto"}
                ]
            }"#,
        )
        .unwrap();
        assert_eq!(cfg.mount_dir(), "/mnt/old");
        assert_eq!(cfg.mount_groups(), ["__bad__", "d1", "torrents"]);
        assert!(!cfg.has_own_names());
        assert_eq!(cfg.folder_naming(), FolderNaming::FilenameNoExt);
        assert_eq!(cfg.custom_url_base(), Some("decypharr"));
        let (arrs, summary) = cfg.infer_arrs();
        assert_eq!(arrs.len(), 1);
        assert_eq!(arrs[0].0, ArrKind::Sonarr);
        assert_eq!(
            summary,
            ArrSummary {
                matched: 1,
                prowlarr_skipped: 1,
                readarr_skipped: 1,
                unknown_profile: 2,
                incomplete: 3,
            }
        );
    }

    #[test]
    fn older_settings_name_the_mount_and_its_views_elsewhere() {
        let cfg = |mount: &str, folder: &str| {
            Config::parse(&format!(
                r#"{{"mount": {{"mount_path": "{mount}"}}, "rclone": {{"mount_path": "/mnt/unused"}},
                    "debrids": [{{"name": "torbox", "folder": "{folder}"}}],
                    "virtual_folders": [{{"name": " new "}}, {{"name": "a/b"}}, {{"name": "nzbs"}},
                        {{"name": "content"}}],
                    "custom_folders": {{"old": {{"filters": {{"include": "x"}}}}}}}}"#
            ))
            .unwrap()
        };
        let old = "/mnt/remote/torbox/__all__/";
        assert_eq!(cfg("", old).mount_dir(), "/mnt/remote/torbox");
        assert_eq!(cfg("/mnt/new", old).mount_dir(), "/mnt/new");
        assert_eq!(cfg(".", old).mount_dir(), "/mnt/remote/torbox");
        for unusable in ["", "/", "relative/__all__"] {
            assert_eq!(cfg("", unusable).mount_dir(), "/mnt/unused", "{unusable}");
        }
        assert_eq!(
            cfg("", old).mount_groups(),
            ["__bad__", "new", "old", "torbox", "torrents"]
        );
        assert!(cfg("", old).has_own_names());
        let mut local = cfg("/data/", "");
        for (folder, clear) in [("/data", false), ("/data/links", false), ("/mnt", true)] {
            folder.clone_into(&mut local.download_folder);
            assert_eq!(local.mount_groups().is_empty(), !clear, "{folder}");
        }
    }

    #[test]
    fn arr_inference_requires_a_valid_http_authority() {
        let cfg = Config::parse(
            r#"{"arrs":[
                {"name":"Sonarr","host":"http:sonarr/?next=https://other","token":"k"},
                {"name":"Sonarr","host":"http://sonarr:99999","token":"k"},
                {"name":"Sonarr","host":"http://[invalid]:8989","token":"k"},
                {"name":"Sonarr","host":"http://sonarr:","token":"k"},
                {"name":"Sonarr","host":"https://[::1]:8989/base","token":"k"}
            ]}"#,
        )
        .unwrap();
        let (arrs, summary) = cfg.infer_arrs();
        assert_eq!(summary.incomplete, 4);
        assert_eq!(summary.matched, 1);
        assert_eq!(arrs[0].1.host, "https://[::1]:8989/base");
    }

    #[test]
    fn folder_naming_computes_all_decypharr_variants() {
        assert_eq!(
            FolderNaming::Filename.folder_for("101.mkv", "orig.mkv", "hash1"),
            "101.mkv"
        );
        assert_eq!(
            FolderNaming::FilenameNoExt.folder_for("101.mkv", "orig.mkv", "hash1"),
            "101"
        );
        assert_eq!(
            FolderNaming::FilenameNoExt.folder_for("101.2024", "orig.x265", "hash1"),
            "101.2024"
        );
        assert_eq!(
            FolderNaming::OriginalNoExt.folder_for("101.mkv", "orig.MP4", "hash1"),
            "orig"
        );
        assert_eq!(
            FolderNaming::OriginalNoExt.folder_for("101.mkv", "orig.x265", "hash1"),
            "orig.x265"
        );
        assert_eq!(
            FolderNaming::InfoHash.folder_for("101.mkv", "orig.mkv", "hash1"),
            "hash1"
        );
    }
}
