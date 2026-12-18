//! Tells whether the public image registry has a release newer than this build, and how
//! this install gets it.

pub mod api;
#[cfg(debug_assertions)]
pub mod hooks;
pub mod install;
pub mod stage;
pub mod swap;

use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use reqwest::header::{HeaderMap, LINK};
use semver::Version;
use serde::{Deserialize, Serialize};
use tokio::sync::Notify;
use tokio::time::MissedTickBehavior;
use tokio_util::sync::CancellationToken;
use utoipa::ToSchema;

pub const VERSION: &str = include_str!("../../../version.txt").trim_ascii();
/// The full commit this binary was built from, when the build passed one.
pub const COMMIT: Option<&str> = match option_env!("INFINIDYSK_COMMIT") {
    Some(commit) if !commit.is_empty() => Some(commit),
    _ => None,
};
/// The name of an unreleased build, `edge-<YYYYMMDD>.<HHMM>` or `nightly-<YYYYMMDD>.<HHMM>`;
/// `None` for a release. `build.rs` checks the form.
pub const BUILD: Option<&str> = match option_env!("INFINIDYSK_BUILD") {
    Some(build) if !build.is_empty() => Some(build),
    _ => None,
};
const CHECK_EVERY: Duration = Duration::from_hours(1);
const REGISTRY: &str = "https://ghcr.io";
const IMAGE: &str = "infinidysk/infinidysk-next";
/// Bounds a registry that keeps answering with a next page; 1000 tags each.
const MAX_PAGES: usize = 100;
/// The release workflow publishes this page before it pushes the image tag.
const RELEASE_URL: &str = "https://github.com/infinidysk/infinidysk/releases/tag/";

#[derive(Clone, Serialize, ToSchema)]
pub struct Update {
    /// Image tag of the newer release.
    pub version: String,
    /// The GitHub release notes of that release.
    pub url: String,
}

/// Why an update did not happen. The log line and the API carry the same word.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
#[schema(as = UpdateFailure)]
pub enum Failure {
    /// The download host could not be reached, or the download stopped.
    NoNetwork,
    /// The release has no archive or signature for this system.
    NotPublished,
    RateLimited,
    TooLarge,
    /// The signature does not match the archive.
    BadSignature,
    /// The release is signed with a key this binary does not trust.
    UnknownKey,
    /// The signature belongs to another release or another archive.
    WrongRelease,
    BadArchive,
    /// The new binary did not run on this system.
    DoesNotRun,
    NotWritable,
    NoSpace,
    /// The new version did not start after it changed the database; nothing goes back by
    /// itself.
    NoWayBack,
    /// A stop signal or a power loss ended the update before the files changed.
    Interrupted,
    /// A file could not be kept, put in place or put back.
    SwapFailed,
    /// The new version did not start; the old one is back.
    StartFailed,
    /// The new version was not ready in time; the old one is back.
    StartTimeout,
}

impl Failure {
    /// The word as the API writes it, for the `reason` field of a log line.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NoNetwork => "no_network",
            Self::NotPublished => "not_published",
            Self::RateLimited => "rate_limited",
            Self::TooLarge => "too_large",
            Self::BadSignature => "bad_signature",
            Self::UnknownKey => "unknown_key",
            Self::WrongRelease => "wrong_release",
            Self::BadArchive => "bad_archive",
            Self::DoesNotRun => "does_not_run",
            Self::NotWritable => "not_writable",
            Self::NoSpace => "no_space",
            Self::NoWayBack => "no_way_back",
            Self::Interrupted => "interrupted",
            Self::SwapFailed => "swap_failed",
            Self::StartFailed => "start_failed",
            Self::StartTimeout => "start_timeout",
        }
    }
}

/// The version this process runs as: [`VERSION`], always, in a release build.
pub fn running() -> &'static str {
    #[cfg(debug_assertions)]
    if let Some(version) = hooks::version() {
        return version;
    }
    VERSION
}

/// The newer release on offer, kept current by [`Updates::run`].
pub struct Updates {
    offer: Mutex<Offer>,
    /// Wakes the check when the setting changes.
    changed: Notify,
}

struct Offer {
    /// The `update.check` setting.
    check: bool,
    update: Option<Update>,
}

impl Updates {
    pub fn new(check: bool) -> Self {
        Self {
            offer: Mutex::new(Offer {
                check,
                update: None,
            }),
            changed: Notify::new(),
        }
    }

    fn offer(&self) -> MutexGuard<'_, Offer> {
        self.offer.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn get(&self) -> Option<Update> {
        self.offer().update.clone()
    }

    /// Applies the `update.check` setting. Off drops what is on offer; on checks at once.
    pub fn set_check(&self, check: bool) {
        let mut offer = self.offer();
        if offer.check == check {
            return;
        }
        offer.check = check;
        if !check {
            offer.update = None;
        }
        drop(offer);
        self.changed.notify_one();
    }

    /// Keeps `update` when the check is still on.
    fn set(&self, update: Option<Update>) {
        let mut offer = self.offer();
        if offer.check {
            offer.update = update;
        }
    }

    /// Checks at once and then hourly until `cancel`, while the `update.check` setting is
    /// on; does nothing for a build without a commit or for an unreleased build, which may
    /// share its commit with a published release.
    pub async fn run(&self, cancel: CancellationToken) {
        #[cfg(debug_assertions)]
        if let Some(hook) = hooks::update() {
            self.set(Some(Update {
                version: hook.offered.clone(),
                url: format!("{RELEASE_URL}{}", hook.offered),
            }));
            return;
        }
        let (Some(commit), None) = (COMMIT, BUILD) else {
            return;
        };
        let current = match Version::parse(VERSION) {
            Ok(current) => current,
            Err(error) => {
                tracing::warn!(reason = %error, version = VERSION, "cannot check for a newer build");
                return;
            }
        };
        let http = match reqwest::Client::builder()
            // The S3 client turns on reqwest's HTTP/2; this one stays on HTTP/1.1.
            .http1_only()
            .user_agent(format!("infinidysk/{VERSION}"))
            .timeout(Duration::from_secs(10))
            .build()
        {
            Ok(http) => http,
            Err(error) => {
                tracing::warn!(reason = %error, "cannot check for a newer build");
                return;
            }
        };
        let mut tick = tokio::time::interval(CHECK_EVERY);
        tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                () = cancel.cancelled() => return,
                _ = tick.tick() => {}
                () = self.changed.notified() => {}
            }
            if !self.offer().check {
                continue;
            }
            match check(&http, commit, &current).await {
                Ok(update) => self.set(update),
                Err(error) => tracing::warn!(reason = %error, "could not check for a newer build"),
            }
        }
    }
}

#[derive(Deserialize)]
struct Token {
    token: String,
}

#[derive(Deserialize)]
struct Tags {
    tags: Option<Vec<String>>,
}

async fn check(
    http: &reqwest::Client,
    commit: &str,
    current: &Version,
) -> reqwest::Result<Option<Update>> {
    // The package is public, so an anonymous pull token lists its tags.
    let Token { token } = http
        .get(format!("{REGISTRY}/token"))
        .query(&[("scope", format!("repository:{IMAGE}:pull"))])
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let mut tags = Vec::new();
    let mut next = Some(format!("{REGISTRY}/v2/{IMAGE}/tags/list?n=1000"));
    for _ in 0..MAX_PAGES {
        let Some(url) = next.take() else { break };
        let response = http
            .get(url)
            .bearer_auth(&token)
            .send()
            .await?
            .error_for_status()?;
        next = next_page(response.headers());
        tags.extend(response.json::<Tags>().await?.tags.unwrap_or_default());
    }
    Ok(update(commit, current, &tags))
}

/// The `rel="next"` page of a registry `Link` header; only ever on the registry, which gets the token.
fn next_page(headers: &HeaderMap) -> Option<String> {
    let target = headers
        .get(LINK)?
        .to_str()
        .ok()?
        .split(',')
        .find_map(|link| {
            let (target, params) = link.split_once(';')?;
            params.contains(r#"rel="next""#).then_some(target)
        })?;
    let target = target.trim().strip_prefix('<')?.strip_suffix('>')?;
    let path = target.trim_prefix(REGISTRY);
    path.starts_with('/').then(|| format!("{REGISTRY}{path}"))
}

/// The newest release tag past `current`, only for a build the registry published as `sha-<commit>`.
/// A stable build is not offered prereleases. Comparing versions is enough because the release
/// workflow only pushes a `sha-<commit>` tag together with a new version tag. Nightly and edge
/// builds never check: `Updates::run` skips any build with a `BUILD` name, since one built from
/// a release commit would otherwise find that release's `sha-<commit>` tag.
fn update(commit: &str, current: &Version, tags: &[String]) -> Option<Update> {
    let own = format!("sha-{}", commit.get(..12)?);
    if !tags.contains(&own) {
        tracing::debug!("this build is not a published image");
        return None;
    }
    tags.iter()
        .filter_map(|tag| Some((Version::parse(tag.strip_prefix('v')?).ok()?, tag)))
        .filter(|(version, _)| {
            version > current && (version.pre.is_empty() || !current.pre.is_empty())
        })
        .max_by(|(a, _), (b, _)| a.cmp(b))
        .map(|(_, tag)| Update {
            version: tag.clone(),
            url: format!("{RELEASE_URL}{tag}"),
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    const COMMIT: &str = "cbc5d44f01df0000000000000000000000000000";

    fn newest(current: &str, tags: &[&str]) -> Option<String> {
        let tags: Vec<String> = tags.iter().map(|&tag| tag.to_owned()).collect();
        update(COMMIT, &Version::parse(current).unwrap(), &tags).map(|u| u.version)
    }

    #[test]
    fn turning_the_check_off_drops_the_offer_and_keeps_a_late_answer_out() {
        let found = || {
            Some(Update {
                version: "v2.1.0".to_owned(),
                url: String::new(),
            })
        };
        let offered = |updates: &Updates| updates.get().map(|update| update.version);
        let updates = Updates::new(true);
        updates.set(found());
        assert_eq!(offered(&updates).as_deref(), Some("v2.1.0"));

        updates.set_check(false);
        assert_eq!(offered(&updates), None);
        // A check that was on its way when the setting changed.
        updates.set(found());
        assert_eq!(offered(&updates), None);

        updates.set_check(true);
        updates.set(found());
        assert_eq!(offered(&updates).as_deref(), Some("v2.1.0"));
    }

    #[test]
    fn offers_the_newest_release_past_this_build() {
        let tags = [
            "edge",
            "sha-cbc5d44f01df",
            "v2.0.0-alpha.9",
            "v2.0.0-alpha.10",
            "v2.0.0-alpha.12",
            "v2.0.0-alpha.11",
        ];
        assert_eq!(
            newest("2.0.0-alpha.10", &tags).as_deref(),
            Some("v2.0.0-alpha.12")
        );
        assert_eq!(newest("2.0.0-alpha.12", &tags), None);
    }

    #[test]
    fn a_stable_build_is_not_offered_prereleases() {
        let tags = ["sha-cbc5d44f01df", "v2.0.0", "v2.1.0-alpha.1"];
        assert_eq!(newest("2.0.0", &tags), None);
        assert_eq!(
            newest("2.0.0-alpha.3", &tags).as_deref(),
            Some("v2.1.0-alpha.1")
        );
    }

    #[test]
    fn a_beta_is_offered_the_stable_release_past_its_moving_tags() {
        let tags = [
            "edge",
            "latest",
            "2",
            "sha-cbc5d44f01df",
            "v2.0.0-beta.12",
            "v2.0.0",
        ];
        assert_eq!(newest("2.0.0-beta.12", &tags).as_deref(), Some("v2.0.0"));
        assert_eq!(newest("2.0.0", &tags), None);
        let tags = [&tags[..], &["v2.0.1"][..]].concat();
        assert_eq!(newest("2.0.0", &tags).as_deref(), Some("v2.0.1"));
    }

    #[test]
    fn links_the_release_notes_of_the_newer_tag() {
        let tags = ["sha-cbc5d44f01df".to_owned(), "v2.0.0-beta.6".to_owned()];
        let found = update(COMMIT, &Version::parse("2.0.0-beta.5").unwrap(), &tags).unwrap();
        assert_eq!(
            found.url,
            "https://github.com/infinidysk/infinidysk/releases/tag/v2.0.0-beta.6"
        );
    }

    #[test]
    fn follows_only_next_pages_on_the_registry() {
        let link = |value: &str| {
            let mut headers = HeaderMap::new();
            headers.insert(LINK, value.parse().unwrap());
            next_page(&headers)
        };
        assert_eq!(
            link(r#"</v2/a/tags/list?last=sha-7cf518baecd9&n=2>; rel="next""#).as_deref(),
            Some("https://ghcr.io/v2/a/tags/list?last=sha-7cf518baecd9&n=2")
        );
        assert_eq!(
            link(r#"<https://ghcr.io/v2/a/tags/list?last=x>; rel="next""#).as_deref(),
            Some("https://ghcr.io/v2/a/tags/list?last=x")
        );
        assert_eq!(link(r#"<https://elsewhere.example/v2>; rel="next""#), None);
        assert_eq!(link(r#"</v2/a/tags/list?last=x>; rel="prev""#), None);
        assert_eq!(
            link(r#"</v2/a?last=p>; rel="prev", </v2/a?last=n>; rel="next""#).as_deref(),
            Some("https://ghcr.io/v2/a?last=n")
        );
        assert_eq!(next_page(&HeaderMap::new()), None);
    }

    #[test]
    fn an_unpublished_build_is_never_out_of_date() {
        assert_eq!(
            newest("2.0.0-alpha.1", &["sha-000000000000", "v2.0.0"]),
            None
        );
    }
}
