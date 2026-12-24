//! Release notes from the `CHANGELOG.md` release-please writes, built into the binary so
//! they always match the running version.

use std::fmt::Write as _;
use std::sync::{Arc, LazyLock};

use axum::extract::State;
use axum::http::StatusCode;
use axum::{Extension, Json};
use infinidysk_db::Db;
use semver::Version;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use utoipa::ToSchema;

use crate::admin::{Admin, Fail};
use crate::auth::Viewer;

const CHANGELOG: &str = include_str!("../../../CHANGELOG.md");

/// The newest version that started on this database. A downgrade leaves it as is, so the
/// older build shows nothing and the next upgrade still shows every unseen release.
pub const VERSION_KEY: &str = "whats_new.version";
/// Lower bound for viewers without a personal `whats_new.seen.*` entry.
pub const SINCE_KEY: &str = "whats_new.since";
const SEEN_PREFIX: &str = "whats_new.seen.";

static RELEASES: LazyLock<Vec<Release>> = LazyLock::new(|| parse(CHANGELOG));
/// Serializes the compare and write of a viewer's seen version.
static MARK_SEEN: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[derive(Clone, Debug, PartialEq, Eq, Serialize, ToSchema)]
pub struct Release {
    pub version: String,
    /// `YYYY-MM-DD`.
    pub date: Option<String>,
    /// The changes since the previous release on GitHub.
    pub url: Option<String>,
    pub sections: Vec<ReleaseSection>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum SectionKind {
    Breaking,
    Features,
    Fixes,
    Performance,
    Other,
}

impl SectionKind {
    fn from_title(title: &str) -> Self {
        if title.eq_ignore_ascii_case("breaking changes") {
            Self::Breaking
        } else if title.eq_ignore_ascii_case("features") {
            Self::Features
        } else if title.eq_ignore_ascii_case("bug fixes") {
            Self::Fixes
        } else if title.eq_ignore_ascii_case("performance improvements") {
            Self::Performance
        } else {
            Self::Other
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, ToSchema)]
pub struct ReleaseSection {
    /// Such as "Features" or "Bug Fixes".
    pub title: String,
    pub kind: SectionKind,
    /// Changes that need action when upgrading.
    pub breaking: bool,
    pub changes: Vec<ReleaseChange>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, ToSchema)]
pub struct ReleaseChange {
    /// The part of infinidysk it touches, such as `queue`.
    pub scope: Option<String>,
    pub text: String,
    /// The issue, then the commit.
    pub links: Vec<ReleaseLink>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, ToSchema)]
pub struct ReleaseLink {
    pub label: String,
    pub url: String,
}

#[derive(Debug, PartialEq, Eq, Serialize, ToSchema)]
pub struct WhatsNew {
    pub version: String,
    /// The newest version this viewer had already seen, if any.
    pub since: Option<String>,
    /// Unseen releases up to `version` that have features or breaking changes, newest first.
    pub releases: Vec<Release>,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct MarkSeen {
    pub version: String,
}

/// Release notes of this version and every one before it, newest first.
#[utoipa::path(get, path = "/api/v1/release-notes", tag = "status",
    responses((status = 200, body = Vec<Release>)))]
pub async fn get_release_notes() -> Json<Vec<Release>> {
    Json(RELEASES.clone())
}

/// Releases with new features or breaking changes since the viewer last dismissed the notice.
#[utoipa::path(get, path = "/api/v1/whats-new", tag = "status",
    responses((status = 200, body = WhatsNew)))]
pub async fn get_whats_new(
    State(admin): State<Arc<Admin>>,
    Extension(viewer): Extension<Viewer>,
) -> Result<Json<WhatsNew>, Fail> {
    let running = crate::update::running();
    let config = admin.queue.db().config().await?;
    let key = viewer_key(&viewer);
    let since = config_string(&config, &key).or_else(|| config_string(&config, SINCE_KEY));
    let releases = if crate::update::BUILD.is_some() || downgraded(&config, running) {
        Vec::new()
    } else {
        releases_since(&RELEASES, running, since.as_deref())
    };
    Ok(Json(WhatsNew {
        version: running.to_owned(),
        since: since.filter(|s| !s.is_empty()),
        releases,
    }))
}

/// Marks release notes up through `version` as seen for the current viewer.
#[utoipa::path(post, path = "/api/v1/whats-new/seen", tag = "status",
    request_body = MarkSeen,
    responses((status = 204), (status = 400)))]
pub async fn post_whats_new_seen(
    State(admin): State<Arc<Admin>>,
    Extension(viewer): Extension<Viewer>,
    Json(body): Json<MarkSeen>,
) -> Result<StatusCode, Fail> {
    mark_seen_with(
        admin.queue.db(),
        &viewer,
        &body.version,
        crate::update::running(),
        &RELEASES,
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn mark_seen_with(
    db: &Db,
    viewer: &Viewer,
    version: &str,
    running: &str,
    releases: &[Release],
) -> Result<(), Fail> {
    let target = Version::parse(version).map_err(|_| Fail::Bad("unknown version".to_owned()))?;
    let running_ver =
        Version::parse(running).map_err(|_| Fail::Bad("invalid running version".to_owned()))?;
    if target > running_ver || !releases.iter().any(|r| r.version == version) {
        return Err(Fail::Bad("unknown version".to_owned()));
    }
    let key = viewer_key(viewer);
    // `write_config` makes only the write atomic, so a concurrent older target could
    // otherwise read the same value and overwrite a newer one.
    let _guard = MARK_SEEN.lock().await;
    let config = db.config().await?;
    // Compare with the boundary `get_whats_new` uses, so an older target never writes a
    // personal row below the shared `since` value and brings back hidden releases.
    let boundary = config_string(&config, &key).or_else(|| config_string(&config, SINCE_KEY));
    if let Some(existing) = boundary.and_then(|s| Version::parse(&s).ok())
        && existing >= target
    {
        return Ok(());
    }
    let encoded = serde_json::to_string(version).map_err(|_| Fail::Internal)?;
    db.write_config(&[(&key, &encoded)], &[]).await?;
    Ok(())
}

/// Records the running version on startup before secrets are written, so fresh installs
/// show nothing and upgrades set `whats_new.since` to the previous version, unless it
/// already holds an older one. A downgrade changes nothing.
pub async fn record_version(db: &Db) -> Result<(), infinidysk_db::Error> {
    record_version_with(db, crate::update::running(), &RELEASES).await
}

async fn record_version_with(
    db: &Db,
    running: &str,
    releases: &[Release],
) -> Result<(), infinidysk_db::Error> {
    let Ok(running_ver) = Version::parse(running) else {
        return Ok(());
    };
    let config = db.config().await?;
    let stored = config_string(&config, VERSION_KEY);
    let stored_ver = stored.as_deref().and_then(|s| Version::parse(s).ok());
    let next_since = match (stored.as_deref(), stored_ver) {
        // A downgrade keeps the baseline, so releases it hides show after the next upgrade.
        (Some(_), Some(s)) if s >= running_ver => return Ok(()),
        // Keep an older baseline, so releases from an earlier upgrade stay unseen until
        // the viewer dismisses the notice.
        (Some(raw), Some(s)) => config_string(&config, SINCE_KEY)
            .filter(|since| Version::parse(since).is_ok_and(|v| v < s))
            .unwrap_or_else(|| raw.to_owned()),
        _ => {
            if db.is_fresh().await? {
                running.to_owned()
            } else {
                // Without an earlier release there is nothing to compare with.
                previous_release(releases, &running_ver).unwrap_or_else(|| running.to_owned())
            }
        }
    };
    let version_json = serde_json::to_string(running).unwrap_or_else(|_| format!("\"{running}\""));
    let since_json =
        serde_json::to_string(&next_since).unwrap_or_else(|_| format!("\"{next_since}\""));
    db.write_config(
        &[(VERSION_KEY, &version_json), (SINCE_KEY, &since_json)],
        &[],
    )
    .await
}

/// The newest release before `running`. For a stable `running`, its own prereleases do
/// not count: the stable entry lists only the changes since its last prerelease, so a
/// stable user must also see what the prereleases added.
fn previous_release(releases: &[Release], running: &Version) -> Option<String> {
    let core = |v: &Version| (v.major, v.minor, v.patch);
    releases
        .iter()
        .filter_map(|r| Version::parse(&r.version).ok().map(|v| (v, &r.version)))
        .filter(|(v, _)| v < running)
        .filter(|(v, _)| !(running.pre.is_empty() && core(v) == core(running)))
        .max_by(|(a, _), (b, _)| a.cmp(b))
        .map(|(_, s)| s.clone())
}

fn releases_since(releases: &[Release], running: &str, since: Option<&str>) -> Vec<Release> {
    let Ok(running_ver) = Version::parse(running) else {
        return Vec::new();
    };
    let Some(since_raw) = since else {
        return Vec::new();
    };
    let Ok(since_ver) = Version::parse(since_raw) else {
        return Vec::new();
    };
    releases
        .iter()
        .filter(|r| {
            let Ok(v) = Version::parse(&r.version) else {
                return false;
            };
            v <= running_ver
                && v > since_ver
                && r.sections.iter().any(|s| {
                    matches!(s.kind, SectionKind::Breaking | SectionKind::Features)
                        && !s.changes.is_empty()
                })
        })
        .cloned()
        .collect()
}

/// Whether `running` is older than the newest version that started on this database. A
/// downgraded build shows nothing, also to viewers whose seen version is older.
fn downgraded(config: &[(String, String)], running: &str) -> bool {
    let newest = config_string(config, VERSION_KEY).and_then(|s| Version::parse(&s).ok());
    newest
        .zip(Version::parse(running).ok())
        .is_some_and(|(newest, running)| newest > running)
}

pub(crate) fn viewer_key(viewer: &Viewer) -> String {
    match viewer {
        Viewer::Default => format!("{SEEN_PREFIX}default"),
        Viewer::Sso(user) => {
            // ponytail: no pruning of old SSO seen rows; the ceiling is the number of
            // distinct SSO usernames, which is small for a single-admin app; the upgrade
            // path is to delete `whats_new.seen.*` rows older than `since` at startup.
            let digest = Sha256::digest(user.as_bytes());
            let mut key = String::with_capacity(SEEN_PREFIX.len() + 4 + 32);
            key.push_str(SEEN_PREFIX);
            key.push_str("sso.");
            for byte in &digest[..16] {
                let _ = write!(key, "{byte:02x}");
            }
            key
        }
    }
}

fn config_string(config: &[(String, String)], key: &str) -> Option<String> {
    config
        .iter()
        .find(|(k, _)| k == key)
        .and_then(|(_, v)| serde_json::from_str::<String>(v).ok())
}

fn parse(changelog: &str) -> Vec<Release> {
    let mut releases = Vec::<Release>::new();
    let mut change: Option<String> = None;
    for line in changelog.lines().map(str::trim) {
        let heading = line
            .strip_prefix("## ")
            .or_else(|| line.strip_prefix("### "));
        let bullet = line.strip_prefix("* ").or_else(|| line.strip_prefix("- "));
        if heading.is_some() || bullet.is_some() || line.is_empty() {
            push(&mut releases, change.take());
        }
        if let Some(heading) = heading {
            if let Some(release) = release(heading) {
                releases.push(release);
            } else if let Some(release) = releases.last_mut() {
                let title = heading.trim_start_matches('⚠').trim();
                let kind = SectionKind::from_title(title);
                release.sections.push(ReleaseSection {
                    title: title.to_owned(),
                    kind,
                    breaking: kind == SectionKind::Breaking,
                    changes: Vec::new(),
                });
            }
        } else if let Some(bullet) = bullet {
            change = Some(bullet.to_owned());
        } else if let Some(change) = &mut change
            && !line.is_empty()
        {
            change.push(' ');
            change.push_str(line);
        }
    }
    push(&mut releases, change);
    releases
}

/// `[1.2.0](compare-url) (2026-11-01)` or `1.2.0 (2026-11-01)`; other headings are sections.
fn release(heading: &str) -> Option<Release> {
    let (version, url, rest) = if let Some(linked) = heading.strip_prefix('[') {
        let (version, rest) = linked.split_once("](")?;
        let (url, rest) = rest.split_once(')')?;
        (version, https(url), rest)
    } else {
        let (version, rest) = heading.split_once(' ').unwrap_or((heading, ""));
        (version, None, rest)
    };
    if !version.starts_with(|c: char| c.is_ascii_digit()) {
        return None;
    }
    let date = rest
        .trim()
        .strip_prefix('(')
        .and_then(|d| d.strip_suffix(')'))
        .map(str::to_owned);
    Some(Release {
        version: version.to_owned(),
        date,
        url,
        sections: Vec::new(),
    })
}

fn push(releases: &mut [Release], change: Option<String>) {
    if let Some(change) = change
        && let Some(section) = releases.last_mut().and_then(|r| r.sections.last_mut())
    {
        section.changes.push(parse_change(&change));
    }
}

/// `**scope:** text ([#41](url)) ([@author](url)) ([abc1234](url)), closes [#40](url)`.
fn parse_change(line: &str) -> ReleaseChange {
    let (scope, rest) = match line.strip_prefix("**").and_then(|l| l.split_once(":**")) {
        Some((scope, rest)) => (Some(scope.to_owned()), rest),
        None => (None, line),
    };
    let (mut rest, references) = split_references(rest);
    let mut links = Vec::new();
    // Each group is ` ([label](url))`; an app author is ` ([@name](url)[bot])`.
    while let Some(group) = rest.strip_suffix(')')
        && let Some((head, link)) = group.rsplit_once(" ([")
        && let Some((label, url)) = link.split_once("](")
        && let Some((url, suffix)) = url.rsplit_once(')')
        && (suffix.is_empty() || suffix == "[bot]")
        && let Some(url) = https(url)
    {
        links.push(ReleaseLink {
            label: format!("{label}{suffix}"),
            url,
        });
        rest = head;
    }
    links.reverse();
    links.extend(references);
    ReleaseChange {
        scope,
        text: unlink(rest.trim()),
        links,
    }
}

/// Splits release-please's reference tail off a change: `, closes [#40](url) [#39](url)` or
/// `, refs [#40](url)`, named by the keyword of the commit's footer. The tail stays in the
/// text when any part of it is not an `https` link.
fn split_references(line: &str) -> (&str, Vec<ReleaseLink>) {
    line.rmatch_indices(", ")
        .find_map(|(at, sep)| {
            let (action, tail) = line[at + sep.len()..].split_once(' ')?;
            if action.is_empty() || !action.bytes().all(|b| b.is_ascii_lowercase()) {
                return None;
            }
            Some((&line[..at], closes_links(tail)?))
        })
        .unwrap_or((line, Vec::new()))
}

/// Keeps only the label of an `https` link in a commit subject: `since [#40](url)` reads
/// `since #40`. Other links stay as written.
fn unlink(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find('[') {
        out.push_str(&rest[..start]);
        let link = &rest[start + 1..];
        if let Some((label, after)) = link.split_once("](")
            && !label.contains(['[', ']'])
            && let Some((url, after)) = after.split_once(')')
            && https(url).is_some()
            && !url.contains(char::is_whitespace)
        {
            out.push_str(label);
            rest = after;
        } else {
            out.push('[');
            rest = link;
        }
    }
    out.push_str(rest);
    out
}

/// `[#40](url) [#39](url)`; `None` when anything else is in the list.
fn closes_links(mut tail: &str) -> Option<Vec<ReleaseLink>> {
    let mut links = Vec::new();
    tail = tail.trim();
    while !tail.is_empty() {
        // The label ends at the first `]`, and `(` must follow it at once: `[plain text] [#40](…)`
        // is text, not one link labelled `plain text] [#40`.
        let (label, after) = tail.strip_prefix('[')?.split_once(']')?;
        let (url, after) = after.strip_prefix('(')?.split_once(')')?;
        links.push(ReleaseLink {
            label: label.to_owned(),
            url: https(url)?,
        });
        tail = after.trim_start_matches([' ', ',']);
    }
    (!links.is_empty()).then_some(links)
}

/// Only web links reach the UI's `href`s.
fn https(url: &str) -> Option<String> {
    url.starts_with("https://").then(|| url.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_closes_tail_with_plain_text_stays_in_the_text() {
        let line = "fix it, closes [plain text] [#40](https://example.com/issues/40)";
        let (text, links) = split_references(line);
        assert_eq!(text, line);
        assert_eq!(links, Vec::new());
        let (text, links) = split_references("fix it, closes [#40](https://example.com/issues/40)");
        assert_eq!(text, "fix it");
        assert_eq!(links.len(), 1);
        let (text, links) = split_references("fix it, refs [#40](https://example.com/issues/40)");
        assert_eq!(text, "fix it");
        assert_eq!(links.len(), 1);
    }

    #[test]
    fn reads_author_links_and_links_in_the_subject() {
        let change = parse_change(
            "**deps:** since [#7](https://example.com/issues/7) ([#9](https://example.com/issues/9)) \
             ([@bot](https://example.com/bot)[bot]) ([0123abc](https://example.com/commit/0123abc))",
        );
        assert_eq!(change.text, "since #7");
        let labels: Vec<_> = change.links.iter().map(|l| l.label.as_str()).collect();
        assert_eq!(labels, ["#9", "@bot[bot]", "0123abc"]);
        assert_eq!(
            unlink("[x](javascript:alert(1)) [y] (z)"),
            "[x](javascript:alert(1)) [y] (z)"
        );
    }

    #[test]
    fn parses_release_please_output() {
        let changelog = "# Changelog

## [2.0.0](https://example.com/compare/v1.0.0...v2.0.0) (2026-11-01)


### ⚠ BREAKING CHANGES

* **db:** old databases no longer open. Back up the config
directory first.

### Bug Fixes

* **queue:** keep paused jobs paused ([#41](https://example.com/issues/41)) ([abc1234](https://example.com/commit/abc1234))
* unscoped fix ([def5678](https://example.com/commit/def5678))
* not a link ([x](javascript:alert(1)))
* **mount:** retry busy unmounts ([#43](https://example.com/issues/43)) ([0123abc](https://example.com/commit/0123abc)), closes [#40](https://example.com/issues/40) [#39](https://example.com/issues/39)
* keeps a plain closes, closes the gap

## 1.0.0 (2026-10-01)

### Features

* first release
";
        let link = |label: &str, url: &str| ReleaseLink {
            label: label.to_owned(),
            url: url.to_owned(),
        };
        assert_eq!(
            parse(changelog),
            [
                Release {
                    version: "2.0.0".to_owned(),
                    date: Some("2026-11-01".to_owned()),
                    url: Some("https://example.com/compare/v1.0.0...v2.0.0".to_owned()),
                    sections: vec![
                        ReleaseSection {
                            title: "BREAKING CHANGES".to_owned(),
                            kind: SectionKind::Breaking,
                            breaking: true,
                            changes: vec![ReleaseChange {
                                scope: Some("db".to_owned()),
                                text: "old databases no longer open. Back up the config directory first."
                                    .to_owned(),
                                links: vec![],
                            }],
                        },
                        ReleaseSection {
                            title: "Bug Fixes".to_owned(),
                            kind: SectionKind::Fixes,
                            breaking: false,
                            changes: vec![
                                ReleaseChange {
                                    scope: Some("queue".to_owned()),
                                    text: "keep paused jobs paused".to_owned(),
                                    links: vec![
                                        link("#41", "https://example.com/issues/41"),
                                        link("abc1234", "https://example.com/commit/abc1234"),
                                    ],
                                },
                                ReleaseChange {
                                    scope: None,
                                    text: "unscoped fix".to_owned(),
                                    links: vec![link(
                                        "def5678",
                                        "https://example.com/commit/def5678"
                                    )],
                                },
                                ReleaseChange {
                                    scope: None,
                                    text: "not a link ([x](javascript:alert(1)))".to_owned(),
                                    links: vec![],
                                },
                                ReleaseChange {
                                    scope: Some("mount".to_owned()),
                                    text: "retry busy unmounts".to_owned(),
                                    links: vec![
                                        link("#43", "https://example.com/issues/43"),
                                        link("0123abc", "https://example.com/commit/0123abc"),
                                        link("#40", "https://example.com/issues/40"),
                                        link("#39", "https://example.com/issues/39"),
                                    ],
                                },
                                ReleaseChange {
                                    scope: None,
                                    text: "keeps a plain closes, closes the gap".to_owned(),
                                    links: vec![],
                                },
                            ],
                        },
                    ],
                },
                Release {
                    version: "1.0.0".to_owned(),
                    date: Some("2026-10-01".to_owned()),
                    url: None,
                    sections: vec![ReleaseSection {
                        title: "Features".to_owned(),
                        kind: SectionKind::Features,
                        breaking: false,
                        changes: vec![ReleaseChange {
                            scope: None,
                            text: "first release".to_owned(),
                            links: vec![],
                        }],
                    }],
                },
            ]
        );
    }

    #[test]
    fn reads_every_change_of_the_shipped_changelog() {
        let releases = parse(CHANGELOG);
        assert_eq!(
            releases.first().map(|r| r.version.as_str()),
            Some(crate::update::VERSION)
        );
        let bullets = CHANGELOG.lines().filter(|l| l.starts_with("* ")).count();
        let changes: Vec<_> = releases
            .iter()
            .flat_map(|r| &r.sections)
            .flat_map(|s| &s.changes)
            .collect();
        assert_eq!(changes.len(), bullets);
        assert!(changes.iter().all(|c| !c.text.is_empty()));
        assert!(
            changes.iter().all(|c| !c.text.contains("](")),
            "a change text keeps a Markdown link"
        );
        assert!(
            releases
                .iter()
                .all(|r| r.date.is_some() && !r.sections.is_empty())
        );
    }

    fn sample_releases() -> Vec<Release> {
        parse(
            "# Changelog

## 2.3.0 (2026-12-01)

### ⚠ BREAKING CHANGES

* **db:** schema changed

## 2.2.0 (2026-11-15)

### Bug Fixes

* **queue:** fix a crash

## 2.1.0 (2026-11-01)

### Features

* **ui:** new dashboard

### Performance Improvements

* faster reads

## 2.1.0-beta.1 (2026-10-20)

### Features

* **ui:** beta dashboard

## 2.0.0 (2026-10-01)

### Features

* first release
",
        )
    }

    #[test]
    fn section_kind_covers_release_please_sections() {
        assert_eq!(
            SectionKind::from_title("BREAKING CHANGES"),
            SectionKind::Breaking
        );
        assert_eq!(SectionKind::from_title("Features"), SectionKind::Features);
        assert_eq!(SectionKind::from_title("Bug Fixes"), SectionKind::Fixes);
        assert_eq!(
            SectionKind::from_title("Performance Improvements"),
            SectionKind::Performance
        );
        assert_eq!(SectionKind::from_title("Refactors"), SectionKind::Other);
        assert_eq!(SectionKind::from_title("Reverts"), SectionKind::Other);
        assert_eq!(SectionKind::from_title("Build System"), SectionKind::Other);
    }

    #[test]
    fn releases_since_filters_and_orders() {
        let releases = sample_releases();
        let versions = |running: &str, since: Option<&str>| -> Vec<String> {
            releases_since(&releases, running, since)
                .into_iter()
                .map(|r| r.version)
                .collect()
        };

        // Fresh install: since == running -> nothing.
        assert_eq!(versions("2.3.0", Some("2.3.0")), Vec::<String>::new());
        // Missing since -> nothing.
        assert_eq!(versions("2.3.0", None), Vec::<String>::new());
        // Upgrade from 2.0.0 -> 2.1.0 includes 2.1.0-beta.1 whose features are new to 2.0.0 users.
        assert_eq!(versions("2.1.0", Some("2.0.0")), ["2.1.0", "2.1.0-beta.1"]);
        // Fix-only release (2.2.0) shows nothing.
        assert_eq!(versions("2.2.0", Some("2.1.0")), Vec::<String>::new());
        // Skipped versions: 2.3.0 (breaking-only) and 2.1.0 (features), skipping fix-only 2.2.0.
        assert_eq!(
            versions("2.3.0", Some("2.0.0")),
            ["2.3.0", "2.1.0", "2.1.0-beta.1"]
        );
        // Prerelease ordering: beta.1 -> 2.1.0 shows 2.1.0.
        assert_eq!(versions("2.1.0", Some("2.1.0-beta.1")), ["2.1.0"]);
        // Downgrade or seen newer than running -> nothing.
        assert_eq!(versions("2.1.0", Some("2.3.0")), Vec::<String>::new());
        // Empty or unparsable since -> nothing, never the whole history.
        assert_eq!(versions("2.0.0", Some("")), Vec::<String>::new());
    }

    #[tokio::test]
    async fn a_downgrade_hides_notes_until_the_next_upgrade_shows_them() {
        let releases = sample_releases();
        let path = std::env::temp_dir().join(format!(
            "infinidysk-whats-new-downgrade-{}.sqlite",
            infinidysk_core::ItemId::new()
        ));
        let db = Db::connect(&format!("sqlite:{}", path.display()))
            .await
            .unwrap();
        // What a viewer without a seen version gets.
        let shown = |cfg: &[(String, String)], running: &str| -> Vec<String> {
            if downgraded(cfg, running) {
                return Vec::new();
            }
            releases_since(&releases, running, config_string(cfg, SINCE_KEY).as_deref())
                .into_iter()
                .map(|r| r.version)
                .collect()
        };

        record_version_with(&db, "2.0.0", &releases).await.unwrap();
        record_version_with(&db, "2.3.0", &releases).await.unwrap();
        let cfg = db.config().await.unwrap();
        assert_eq!(shown(&cfg, "2.3.0"), ["2.3.0", "2.1.0", "2.1.0-beta.1"]);

        // Downgrade to 2.1.0, twice: nothing shows and the baseline stays.
        for _ in 0..2 {
            record_version_with(&db, "2.1.0", &releases).await.unwrap();
            let cfg = db.config().await.unwrap();
            assert!(downgraded(&cfg, "2.1.0"));
            assert_eq!(shown(&cfg, "2.1.0"), Vec::<String>::new());
            assert_eq!(config_string(&cfg, VERSION_KEY).as_deref(), Some("2.3.0"));
            assert_eq!(config_string(&cfg, SINCE_KEY).as_deref(), Some("2.0.0"));
        }

        // Upgrading again shows the releases the downgrade hid.
        record_version_with(&db, "2.3.0", &releases).await.unwrap();
        let cfg = db.config().await.unwrap();
        assert_eq!(shown(&cfg, "2.3.0"), ["2.3.0", "2.1.0", "2.1.0-beta.1"]);

        // So does an upgrade past the newest version that started.
        record_version_with(&db, "2.1.0", &releases).await.unwrap();
        record_version_with(&db, "2.4.0", &releases).await.unwrap();
        let cfg = db.config().await.unwrap();
        assert_eq!(config_string(&cfg, VERSION_KEY).as_deref(), Some("2.4.0"));
        assert_eq!(config_string(&cfg, SINCE_KEY).as_deref(), Some("2.0.0"));
    }

    #[tokio::test]
    async fn record_version_handles_lifecycle_and_is_valid_json() {
        let releases = sample_releases();
        let path = std::env::temp_dir().join(format!(
            "infinidysk-whats-new-{}.sqlite",
            infinidysk_core::ItemId::new()
        ));
        let db = Db::connect(&format!("sqlite:{}", path.display()))
            .await
            .unwrap();

        // Fresh DB -> version = R, since = R (shows nothing).
        record_version_with(&db, "2.1.0", &releases).await.unwrap();
        let cfg = db.config().await.unwrap();
        assert_eq!(config_string(&cfg, VERSION_KEY).as_deref(), Some("2.1.0"));
        assert_eq!(config_string(&cfg, SINCE_KEY).as_deref(), Some("2.1.0"));
        // ConfigStore must still load cleanly with these JSON keys.
        crate::config::ConfigStore::load(db.clone(), std::iter::empty::<(String, String)>())
            .await
            .unwrap();

        // Same version -> no-op.
        record_version_with(&db, "2.1.0", &releases).await.unwrap();
        let cfg = db.config().await.unwrap();
        assert_eq!(config_string(&cfg, SINCE_KEY).as_deref(), Some("2.1.0"));

        // Upgrade 2.1.0 -> 2.3.0: since becomes 2.1.0.
        record_version_with(&db, "2.3.0", &releases).await.unwrap();
        let cfg = db.config().await.unwrap();
        assert_eq!(config_string(&cfg, VERSION_KEY).as_deref(), Some("2.3.0"));
        assert_eq!(config_string(&cfg, SINCE_KEY).as_deref(), Some("2.1.0"));

        // Upgrading again keeps the older baseline, so 2.3.0 stays unseen.
        record_version_with(&db, "2.4.0", &releases).await.unwrap();
        let cfg = db.config().await.unwrap();
        assert_eq!(config_string(&cfg, VERSION_KEY).as_deref(), Some("2.4.0"));
        assert_eq!(config_string(&cfg, SINCE_KEY).as_deref(), Some("2.1.0"));

        // Mark seen at 2.3.0 for default viewer, then downgrade to 2.1.0:
        // nothing changes, and the seen entry stays at 2.3.0.
        assert!(
            mark_seen_with(&db, &Viewer::Default, "2.3.0", "2.3.0", &releases)
                .await
                .is_ok()
        );
        record_version_with(&db, "2.1.0", &releases).await.unwrap();
        let cfg = db.config().await.unwrap();
        assert_eq!(config_string(&cfg, VERSION_KEY).as_deref(), Some("2.4.0"));
        assert_eq!(config_string(&cfg, SINCE_KEY).as_deref(), Some("2.1.0"));
        assert!(downgraded(&cfg, "2.1.0"));
        assert_eq!(
            config_string(&cfg, &viewer_key(&Viewer::Default)).as_deref(),
            Some("2.3.0")
        );

        // Used DB without whats_new keys -> since becomes the previous changelog release.
        db.write_config(&[], &[VERSION_KEY, SINCE_KEY])
            .await
            .unwrap();
        record_version_with(&db, "2.3.0", &releases).await.unwrap();
        let cfg = db.config().await.unwrap();
        assert_eq!(config_string(&cfg, VERSION_KEY).as_deref(), Some("2.3.0"));
        assert_eq!(config_string(&cfg, SINCE_KEY).as_deref(), Some("2.2.0"));

        // A stable release skips its own prereleases, so their features still show.
        db.write_config(&[], &[VERSION_KEY, SINCE_KEY])
            .await
            .unwrap();
        record_version_with(&db, "2.1.0", &releases).await.unwrap();
        let cfg = db.config().await.unwrap();
        assert_eq!(config_string(&cfg, SINCE_KEY).as_deref(), Some("2.0.0"));
        assert_eq!(
            releases_since(&releases, "2.1.0", Some("2.0.0"))
                .iter()
                .map(|r| r.version.as_str())
                .collect::<Vec<_>>(),
            ["2.1.0", "2.1.0-beta.1"]
        );

        // A prerelease keeps the nearest earlier entry.
        db.write_config(&[], &[VERSION_KEY, SINCE_KEY])
            .await
            .unwrap();
        record_version_with(&db, "2.1.0-beta.1", &releases)
            .await
            .unwrap();
        let cfg = db.config().await.unwrap();
        assert_eq!(config_string(&cfg, SINCE_KEY).as_deref(), Some("2.0.0"));

        // No earlier release -> since = running, so nothing shows.
        db.write_config(&[], &[VERSION_KEY, SINCE_KEY])
            .await
            .unwrap();
        record_version_with(&db, "2.0.0", &releases).await.unwrap();
        let cfg = db.config().await.unwrap();
        assert_eq!(config_string(&cfg, SINCE_KEY).as_deref(), Some("2.0.0"));
    }

    #[tokio::test]
    async fn mark_seen_is_per_viewer_and_never_lowers() {
        let releases = sample_releases();
        let path = std::env::temp_dir().join(format!(
            "infinidysk-whats-new-seen-{}.sqlite",
            infinidysk_core::ItemId::new()
        ));
        let db = Db::connect(&format!("sqlite:{}", path.display()))
            .await
            .unwrap();

        let alice = Viewer::Sso("alice@example.com".to_owned());
        let bob = Viewer::Sso("bob@example.com".to_owned());

        // Rejects unknown or future version.
        assert!(
            mark_seen_with(&db, &alice, "9.9.9", "2.3.0", &releases)
                .await
                .is_err()
        );
        assert!(
            mark_seen_with(&db, &alice, "2.3.0", "2.1.0", &releases)
                .await
                .is_err()
        );

        // Mark alice at 2.3.0; attempting to lower to 2.1.0 keeps 2.3.0.
        assert!(
            mark_seen_with(&db, &alice, "2.3.0", "2.3.0", &releases)
                .await
                .is_ok()
        );
        assert!(
            mark_seen_with(&db, &alice, "2.1.0", "2.3.0", &releases)
                .await
                .is_ok()
        );
        assert!(
            mark_seen_with(&db, &bob, "2.1.0", "2.3.0", &releases)
                .await
                .is_ok()
        );

        let cfg = db.config().await.unwrap();
        assert_eq!(
            config_string(&cfg, &viewer_key(&alice)).as_deref(),
            Some("2.3.0")
        );
        assert_eq!(
            config_string(&cfg, &viewer_key(&bob)).as_deref(),
            Some("2.1.0")
        );
        assert_eq!(config_string(&cfg, &viewer_key(&Viewer::Default)), None);

        // Without a personal row, a target at or below the shared `since` is a no-op,
        // and a newer target advances it.
        let carol = Viewer::Sso("carol@example.com".to_owned());
        db.write_config(&[(SINCE_KEY, "\"2.2.0\"")], &[])
            .await
            .unwrap();
        assert!(
            mark_seen_with(&db, &carol, "2.1.0", "2.3.0", &releases)
                .await
                .is_ok()
        );
        let cfg = db.config().await.unwrap();
        assert_eq!(config_string(&cfg, &viewer_key(&carol)), None);
        assert!(
            mark_seen_with(&db, &carol, "2.3.0", "2.3.0", &releases)
                .await
                .is_ok()
        );
        let cfg = db.config().await.unwrap();
        assert_eq!(
            config_string(&cfg, &viewer_key(&carol)).as_deref(),
            Some("2.3.0")
        );
        // Raw SSO username / email must never appear in any config key.
        assert!(
            cfg.iter()
                .all(|(k, _)| !k.contains("alice") && !k.contains("bob") && !k.contains("carol"))
        );
    }
}
